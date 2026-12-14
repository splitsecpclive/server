//! Peering with other servers (`docs/peering.md`): the manager thread that
//! signs each local player in on every peer as a shadow, polls the peers for
//! their players and lobbies, and reports what it finds as events for the
//! lobby server to apply on its tick.
//!
//! The thread never touches the lobby state. Hooks in `matchmaking.rs` send
//! it intents (non-blocking); it sends events back, applied by the secure
//! server's 500 ms tick, so a slow or dead peer cannot freeze a game's call.
//!
//! Idle rule: with no local player present no socket to any peer exists.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::accounts::Accounts;
use crate::peerclient::{Error, PeerClient};
use crate::rmc::{Reader, Writer};
use crate::server::PROTOCOL_FRIENDS;

/// Peers beyond this many are ignored: synthetic PIDs are laid out in a
/// stride per peer.
pub const MAX_PEERS: usize = 8;

/// Synthetic players' PIDs: far above the accounts sequence (which starts at
/// 1000) and the stand-ins' `0x00FF_FFFF`.
pub const PEER_PID_BASE: u32 = 0x2000_0000;
/// How many PIDs one peer may use.
pub const PEER_PID_STRIDE: u32 = 0x0400_0000;
/// Synthetic gatherings' IDs: above anything a local counter reaches.
pub const PEER_GID_BASE: u32 = 0x4000_0000;

pub fn is_peer_pid(pid: u32) -> bool {
    (PEER_PID_BASE..PEER_PID_BASE + PEER_PID_STRIDE * MAX_PEERS as u32).contains(&pid)
}

pub fn is_peer_gid(id: u32) -> bool {
    id >= PEER_GID_BASE
}

/// How often each peer's player list is fetched while anybody is present.
const PRESENCE_EVERY: Duration = Duration::from_secs(2);
/// A peer that answered nothing for this long loses its synthetic players.
const PEER_EXPIRY: Duration = Duration::from_secs(30);
/// Retries after a failed sign-in wait this long, doubling to the maximum.
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(120);
/// The name a peer server knows its friends list as: relationship type 1,
/// not reversed (what the game asks for, `README.md`).
const FRIENDS: [u8; 2] = [1, 0];

#[derive(Debug, Clone)]
pub struct PeerConfig {
    /// `host:port` of each peer's authentication server.
    pub peers: Vec<String>,
    pub password: String,
}

impl PeerConfig {
    /// `SPLITSECPC_PEERS` and `SPLITSECPC_PEER_PASSWORD`; `None` when peering
    /// is off, which is the default.
    pub fn from_env() -> Option<Self> {
        let list = std::env::var("SPLITSECPC_PEERS").ok()?;
        let password =
            std::env::var("SPLITSECPC_PEER_PASSWORD").unwrap_or_else(|_| "password".to_string());
        Self::parse(&list, password)
    }

    pub fn parse(list: &str, password: String) -> Option<Self> {
        let mut peers: Vec<String> = list
            .split(',')
            .map(str::trim)
            .filter(|peer| !peer.is_empty())
            .map(String::from)
            .collect();
        if peers.len() > MAX_PEERS {
            log_warn!("Peering: only the first {MAX_PEERS} peers are used");
            peers.truncate(MAX_PEERS);
        }
        (!peers.is_empty()).then_some(Self { peers, password })
    }
}

/// What the lobby server asks of the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// A local player signed in: shadow them on every peer.
    Present { pid: u32, name: String },
    /// A local player left.
    Gone { pid: u32 },
}

/// A peer's player, as the lobby server will know them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePlayer {
    /// The synthetic PID.
    pub pid: u32,
    pub name: String,
}

/// What the manager found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Everybody on a peer who is not one of our own shadows, as of now.
    Presence {
        peer: usize,
        players: Vec<RemotePlayer>,
    },
}

/// The side of the manager the lobby server holds.
pub struct Handle {
    pub intents: Sender<Intent>,
    pub events: Receiver<Event>,
}

/// Starts the manager thread. It is idle (no sockets) until the first
/// `Present`.
pub fn start(config: PeerConfig, accounts: Option<Arc<dyn Accounts>>) -> Handle {
    let (intents, intents_in) = channel();
    let (events_out, events) = channel();
    let manager = Manager::new(config, accounts, events_out);
    std::thread::Builder::new()
        .name("peering".into())
        .spawn(move || manager.run(intents_in))
        .expect("could not start the peering thread");
    Handle { intents, events }
}

/// A local player's sessions on the peers.
struct Shadow {
    name: String,
    /// One slot per peer.
    sessions: Vec<Session>,
}

#[derive(Default)]
struct Session {
    client: Option<PeerClient>,
    connecting: bool,
    /// When the next sign-in attempt may start.
    retry_at: Option<Instant>,
    failures: u32,
}

type Connected = (u32, usize, Result<PeerClient, Error>);

struct Manager {
    config: PeerConfig,
    accounts: Option<Arc<dyn Accounts>>,
    events: Sender<Event>,
    shadows: BTreeMap<u32, Shadow>,
    /// Per peer, the last list of players sent.
    published: Vec<Vec<RemotePlayer>>,
    /// Per peer, when a poll last got an answer.
    answered: Vec<Option<Instant>>,
    next_poll: Vec<Instant>,
    /// (peer, lowercase name) to synthetic PID, reused for the whole run.
    allocated: HashMap<(usize, String), u32>,
    connected_tx: Sender<Connected>,
    connected_rx: Receiver<Connected>,
}

impl Manager {
    fn new(config: PeerConfig, accounts: Option<Arc<dyn Accounts>>, events: Sender<Event>) -> Self {
        let peers = config.peers.len();
        let (connected_tx, connected_rx) = channel();
        Manager {
            config,
            accounts,
            events,
            shadows: BTreeMap::new(),
            published: vec![Vec::new(); peers],
            answered: vec![None; peers],
            next_poll: vec![Instant::now(); peers],
            allocated: HashMap::new(),
            connected_tx,
            connected_rx,
        }
    }

    fn run(mut self, intents: Receiver<Intent>) {
        loop {
            let wait = if self.shadows.is_empty() {
                Duration::from_millis(500)
            } else {
                Duration::from_millis(20)
            };
            match intents.recv_timeout(wait) {
                Ok(intent) => self.intent(intent),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(intent) = intents.try_recv() {
                self.intent(intent);
            }
            self.tick(Instant::now());
        }
        for shadow in self.shadows.values_mut() {
            shadow.hang_up();
        }
    }

    fn intent(&mut self, intent: Intent) {
        match intent {
            Intent::Present { pid, name } => {
                // A player's `Register` may be repeated: keep their sessions.
                if self.shadows.get(&pid).is_some_and(|s| s.name == name) {
                    return;
                }
                let sessions = (0..self.config.peers.len())
                    .map(|_| Session::default())
                    .collect();
                if let Some(mut old) = self.shadows.insert(pid, Shadow { name, sessions }) {
                    old.hang_up();
                }
            }
            Intent::Gone { pid } => {
                if let Some(mut shadow) = self.shadows.remove(&pid) {
                    shadow.hang_up();
                }
                if self.shadows.is_empty() {
                    self.go_idle();
                }
            }
        }
    }

    /// Nobody is present: nothing stays open and every synthetic player goes.
    fn go_idle(&mut self) {
        for peer in 0..self.config.peers.len() {
            if !self.published[peer].is_empty() {
                self.published[peer].clear();
                let _ = self.events.send(Event::Presence {
                    peer,
                    players: Vec::new(),
                });
            }
            self.answered[peer] = None;
            self.next_poll[peer] = Instant::now();
        }
    }

    fn tick(&mut self, now: Instant) {
        self.collect_sign_ins();
        self.service(now);
        self.connect_missing(now);
        self.poll_presence(now);
    }

    fn collect_sign_ins(&mut self) {
        while let Ok((pid, peer, result)) = self.connected_rx.try_recv() {
            let Some(session) = self
                .shadows
                .get_mut(&pid)
                .and_then(|shadow| shadow.sessions.get_mut(peer))
            else {
                // The player left while the sign-in was under way.
                if let Ok(mut client) = result {
                    client.disconnect();
                }
                continue;
            };
            session.connecting = false;
            match result {
                Ok(client) => {
                    log_info!("Peering: PID {pid} is on peer {peer}");
                    session.failures = 0;
                    session.client = Some(client);
                }
                Err(error) => {
                    session.failures += 1;
                    let delay =
                        (RETRY_MIN * 2u32.saturating_pow(session.failures - 1)).min(RETRY_MAX);
                    session.retry_at = Some(Instant::now() + delay);
                    log_warn!("Peering: signing PID {pid} in on peer {peer} failed: {error}");
                }
            }
        }
    }

    /// Answers acknowledgements and the peer's own calls, and notices a lost
    /// connection.
    fn service(&mut self, now: Instant) {
        for (&pid, shadow) in &mut self.shadows {
            for (peer, session) in shadow.sessions.iter_mut().enumerate() {
                let Some(client) = &mut session.client else {
                    continue;
                };
                let alive = client.pump(Duration::ZERO).is_ok() && !client.is_closed();
                // Notices and probe requests are for later phases.
                client.take_incoming();
                if !alive {
                    log_warn!("Peering: PID {pid} lost its session on peer {peer}");
                    session.client = None;
                    session.retry_at = Some(now + RETRY_MIN);
                }
            }
        }
    }

    fn connect_missing(&mut self, now: Instant) {
        for (&pid, shadow) in &mut self.shadows {
            for (peer, session) in shadow.sessions.iter_mut().enumerate() {
                if session.client.is_some()
                    || session.connecting
                    || session.retry_at.is_some_and(|at| now < at)
                {
                    continue;
                }
                session.connecting = true;
                let address = self.config.peers[peer].clone();
                let password = self.config.password.clone();
                let name = shadow.name.clone();
                let done = self.connected_tx.clone();
                std::thread::spawn(move || {
                    let result = PeerClient::sign_in(&address, &name, &password, &[]);
                    let _ = done.send((pid, peer, result));
                });
            }
        }
    }

    /// The synthetic PID of a peer's player, the same for every login of that
    /// name for as long as this runs (or for good, where the database keeps
    /// them).
    fn synthetic(&mut self, peer: usize, name: &str) -> u32 {
        let key = (peer, name.to_lowercase());
        if let Some(&pid) = self.allocated.get(&key) {
            return pid;
        }
        let stored = self.accounts.as_ref().and_then(|accounts| {
            accounts
                .peer_player(&self.config.peers[peer], name)
                .map_err(|error| log_warn!("Peering: storing a peer player failed: {error}"))
                .ok()
                .flatten()
        });
        let base = PEER_PID_BASE + peer as u32 * PEER_PID_STRIDE;
        let pid = stored
            .filter(|&pid| (base..base + PEER_PID_STRIDE).contains(&pid))
            .unwrap_or_else(|| {
                let used = self
                    .allocated
                    .iter()
                    .filter(|((p, _), _)| *p == peer)
                    .count() as u32;
                base + used
            });
        self.allocated.insert(key, pid);
        pid
    }

    fn poll_presence(&mut self, now: Instant) {
        for peer in 0..self.config.peers.len() {
            if now < self.next_poll[peer] || self.shadows.is_empty() {
                continue;
            }
            self.next_poll[peer] = now + PRESENCE_EVERY;
            let own: HashSet<u32> = self
                .shadows
                .values()
                .filter_map(|shadow| shadow.sessions[peer].client.as_ref().map(|c| c.pid))
                .collect();
            // Any shadow can ask: the first one that is signed in.
            let asked = self.shadows.values_mut().find_map(|shadow| {
                let client = shadow.sessions[peer].client.as_mut()?;
                Some(client.call(
                    PROTOCOL_FRIENDS,
                    10,
                    &Writer::default().u8(FRIENDS[0]).u8(FRIENDS[1]).0,
                ))
            });
            match asked {
                Some(Ok(data)) => {
                    self.answered[peer] = Some(now);
                    let Some(found) = read_friends(&data) else {
                        log_warn!("Peering: peer {peer} sent a friends list that did not parse");
                        continue;
                    };
                    let mut players: Vec<RemotePlayer> = Vec::new();
                    for (remote, name) in found {
                        if own.contains(&remote) || name.is_empty() {
                            continue;
                        }
                        let pid = self.synthetic(peer, &name);
                        if !players.iter().any(|p| p.pid == pid) {
                            players.push(RemotePlayer { pid, name });
                        }
                    }
                    players.sort_by_key(|p| p.pid);
                    if players != self.published[peer] {
                        self.published[peer] = players.clone();
                        let _ = self.events.send(Event::Presence { peer, players });
                    }
                }
                Some(Err(error)) => {
                    log_warn!("Peering: asking peer {peer} for its players failed: {error}");
                }
                None => {}
            }
            let stale = self.answered[peer].is_none_or(|at| now - at > PEER_EXPIRY);
            if stale && !self.published[peer].is_empty() {
                log_warn!("Peering: peer {peer} stopped answering; its players are removed");
                self.published[peer].clear();
                let _ = self.events.send(Event::Presence {
                    peer,
                    players: Vec::new(),
                });
            }
        }
    }
}

impl Shadow {
    fn hang_up(&mut self) {
        for session in &mut self.sessions {
            if let Some(client) = &mut session.client {
                client.disconnect();
            }
            session.client = None;
        }
    }
}

/// A friends list: the count, then for each the PID, name, relationship,
/// details and status. The layout is assumed from other Quazal servers; it is
/// our own server's and unverified against Revised.
pub fn read_friends(data: &[u8]) -> Option<Vec<(u32, String)>> {
    let mut reader = Reader(data);
    let count = reader.u32()?.min(1024);
    let mut found = Vec::new();
    for _ in 0..count {
        let pid = reader.u32()?;
        let name = reader.string()?;
        reader.u8()?;
        reader.u32()?;
        reader.string()?;
        found.push((pid, name));
    }
    Some(found)
}

/// `splitsecpclive peer-spike <address> <name> [password]`: signs in on a
/// peer as an ordinary client and prints what it answers, to check formats
/// by hand (the plan's phase 0). It disconnects again at the end.
pub fn spike(address: &str, name: &str, password: &str) -> Result<(), Error> {
    use crate::hex;
    use crate::server::PROTOCOL_MATCHMAKING;
    let mut client = PeerClient::sign_in(address, name, password, &[])?;
    println!(
        "signed in as PID {}, our station there: {}",
        client.pid, client.public_url
    );
    for relationship in [1u8, 2] {
        let data = client.call(
            PROTOCOL_FRIENDS,
            10,
            &Writer::default()
                .u8(relationship)
                .u8(u8::from(relationship == 2))
                .0,
        );
        match data {
            Ok(data) => println!(
                "friends type {relationship}: {} bytes, parsed {:?}\n  {}",
                data.len(),
                read_friends(&data),
                hex(&data)
            ),
            Err(error) => println!("friends type {relationship}: {error}"),
        }
    }
    for kind in ["ATVGameSession", "ATVPrivateSession", "ATVSession"] {
        let parameters = Writer::default().string(kind).u32(0).u32(20).0;
        match client.call(PROTOCOL_MATCHMAKING, 17, &parameters) {
            Ok(data) => println!("FindByType {kind}: {} bytes\n  {}", data.len(), hex(&data)),
            Err(error) => println!("FindByType {kind}: {error}"),
        }
    }
    let hold = std::env::var("SPLITSECPC_SPIKE_HOLD")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(5);
    let until = Instant::now() + Duration::from_secs(hold);
    let mut last = None;
    let mut asked = Instant::now() - Duration::from_secs(60);
    while Instant::now() < until {
        client.pump(Duration::from_millis(100))?;
        if asked.elapsed() >= Duration::from_secs(3) {
            asked = Instant::now();
            let now = client
                .call(PROTOCOL_FRIENDS, 10, &Writer::default().u8(1).u8(0).0)
                .ok()
                .and_then(|data| read_friends(&data));
            if now != last {
                println!("friends now: {now:?}");
                last = now;
            }
        }
        for call in client.take_incoming() {
            println!(
                "server call: protocol {:#x} method {} {}",
                call.protocol,
                call.method,
                hex(&call.parameters)
            );
        }
    }
    client.disconnect();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_peers_is_read_and_capped() {
        assert!(PeerConfig::parse("", "x".into()).is_none());
        assert!(PeerConfig::parse(" , ", "x".into()).is_none());
        let config = PeerConfig::parse("a:1, b:2 ,", "x".into()).unwrap();
        assert_eq!(config.peers, ["a:1", "b:2"]);
        let many = (0..12)
            .map(|i| format!("h{i}:1"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            PeerConfig::parse(&many, "x".into()).unwrap().peers.len(),
            MAX_PEERS
        );
    }

    #[test]
    fn synthetic_ids_do_not_collide_with_local_ones() {
        assert!(!is_peer_pid(1000));
        assert!(!is_peer_pid(0x00FF_FFFF));
        assert!(is_peer_pid(PEER_PID_BASE));
        assert!(is_peer_pid(PEER_PID_BASE + PEER_PID_STRIDE * 7 + 5));
        assert!(!is_peer_pid(PEER_PID_BASE + PEER_PID_STRIDE * 8));
        assert!(!is_peer_gid(5));
        assert!(is_peer_gid(PEER_GID_BASE));
    }

    fn wait_for<T>(events: &Receiver<Event>, mut found: impl FnMut(&Event) -> Option<T>) -> T {
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            if let Ok(event) = events.recv_timeout(Duration::from_millis(200)) {
                if let Some(value) = found(&event) {
                    return value;
                }
            }
        }
        panic!("the expected event never came");
    }

    #[test]
    fn a_peers_players_appear_and_go_with_ours() {
        use crate::peerclient::testing::{loopback, Anyone};
        let peer = loopback(Arc::new(Anyone::default()));
        // Somebody already on the peer, and registered there.
        let mut remote = PeerClient::sign_in(&peer.auth, "Remote Bob", "password", &[]).unwrap();
        let config = PeerConfig::parse(&peer.auth, "password".into()).unwrap();
        let handle = start(config, None);

        // Nobody is present here, so the manager signs nobody in anywhere.
        std::thread::sleep(Duration::from_millis(1500));
        assert!(handle.events.try_recv().is_err());
        assert!(peer
            .config
            .matchmaking
            .lock()
            .unwrap()
            .stations_of(2001)
            .is_none());

        handle
            .intents
            .send(Intent::Present {
                pid: 1000,
                name: "Local Ann".into(),
            })
            .unwrap();
        let players = wait_for(&handle.events, |event| match event {
            Event::Presence { peer: 0, players } if !players.is_empty() => Some(players.clone()),
            _ => None,
        });
        // Bob only: Ann's own shadow is not shown back to her.
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].name, "Remote Bob");
        assert!(is_peer_pid(players[0].pid));
        // The shadow is a player on the peer.
        assert!(peer
            .config
            .matchmaking
            .lock()
            .unwrap()
            .stations_of(2001)
            .is_some());

        handle.intents.send(Intent::Gone { pid: 1000 }).unwrap();
        wait_for(&handle.events, |event| match event {
            Event::Presence { peer: 0, players } if players.is_empty() => Some(()),
            _ => None,
        });
        // The shadow signed out of the peer again.
        let until = Instant::now() + Duration::from_secs(10);
        while peer
            .config
            .matchmaking
            .lock()
            .unwrap()
            .stations_of(2001)
            .is_some()
        {
            assert!(Instant::now() < until, "the shadow stayed on the peer");
            remote.pump(Duration::from_millis(50)).unwrap();
        }
        remote.disconnect();
    }

    #[test]
    fn a_friends_list_is_parsed() {
        let list = Writer::default()
            .u32(2)
            .u32(7)
            .string("Ann")
            .u8(1)
            .u32(0)
            .string("Online")
            .u32(9)
            .string("Bo")
            .u8(1)
            .u32(0)
            .string("Online")
            .0;
        assert_eq!(
            read_friends(&list),
            Some(vec![(7, "Ann".to_string()), (9, "Bo".to_string())])
        );
        assert_eq!(read_friends(&list[..10]), None);
    }
}
