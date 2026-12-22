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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::accounts::Accounts;
use crate::matchmaking::{read_gatherings, Gathering};
use crate::peerclient::{Error, PeerClient};
use crate::rmc::{Reader, Writer};
use crate::server::{PROTOCOL_FRIENDS, PROTOCOL_MATCHMAKING, STANDIN_PROBE_GAP};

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

/// Which peer a synthetic PID belongs to, by its place in the list.
pub fn peer_of(pid: u32) -> Option<usize> {
    is_peer_pid(pid).then(|| ((pid - PEER_PID_BASE) / PEER_PID_STRIDE) as usize)
}

pub fn is_peer_gid(id: u32) -> bool {
    id >= PEER_GID_BASE
}

/// How often each peer's player list is fetched while anybody is present.
const PRESENCE_EVERY: Duration = Duration::from_secs(2);
/// A poll waits this long for its answer: it blocks the manager, so it is
/// much shorter than a call's usual timeout.
const POLL_TIMEOUT: Duration = Duration::from_millis(1500);
/// The longest a failing peer's polls are put off.
const POLL_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A peer that answered nothing for this long loses its synthetic players.
const PEER_EXPIRY: Duration = Duration::from_secs(30);
/// A watching observer (stand-ins hosted, allowlist set, nobody signed in
/// here) asks a peer's friends list at most this often until an allowlisted
/// player is seen online: one small read-only query a minute.
const WATCH_IDLE_EVERY: Duration = Duration::from_secs(60);
/// While an allowlisted player is signed in on the peer, it checks the public
/// lobby list this often (still two small read-only queries per cycle).
const WATCH_ACTIVE_EVERY: Duration = Duration::from_secs(10);
/// Most `GetParticipantsURLs` calls one watching cycle makes to find an
/// allowlisted guest in a public lobby whose owner and host are not one.
const WATCH_PARTICIPANT_LOOKUPS: usize = 2;
/// Retries after a failed sign-in wait this long, doubling to the maximum.
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(120);
/// The name a peer server knows its friends list as: relationship type 1,
/// not reversed (what the game asks for, `README.md`).
const FRIENDS: [u8; 2] = [1, 0];

/// One peer server. Everything that can differ between kinds of peer (Revised
/// takes any name with a fixed password; Back on Air has real accounts) lives
/// here, so that adding a peer is a line of configuration and a new kind of
/// peer is a new field, not a new code path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSpec {
    /// A stable name for logs, the database key of its players and the
    /// per-peer password variable; not the address, which may change.
    pub label: String,
    /// `host:port` of its authentication server.
    pub address: String,
    /// What shadows and the poller sign in with on this peer.
    pub password: String,
    /// `host:port` of a Back on Air relay (`SPLITSECPC_PEER_RELAY_<LABEL>`):
    /// when set, the observer registers a virtual station there so the peer's
    /// lobby list includes its relay pool (where patched clients play).
    pub relay: Option<String>,
}

/// Account names allowed to trigger peering (`SPLITSECPC_PEER_ALLOWLIST`).
/// Matching is case-insensitive, as account names are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowlist {
    names: std::collections::BTreeSet<String>,
}

impl Allowlist {
    /// Comma-separated account names; empty entries are ignored. `None`
    /// when there is no name at all, which leaves peering unrestricted.
    pub fn parse(list: &str) -> Option<Self> {
        let names: std::collections::BTreeSet<String> = list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_lowercase)
            .collect();
        (!names.is_empty()).then_some(Self { names })
    }

    pub fn allows(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.names.contains(&name)
    }
}

impl std::fmt::Display for Allowlist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names = self.names.iter();
        if let Some(name) = names.next() {
            f.write_str(name)?;
            for name in names {
                write!(f, ", {name}")?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct PeerConfig {
    pub peers: Vec<PeerSpec>,
    /// Only these account names take part in peering; `None` allows every
    /// local account, as before.
    pub allowlist: Option<Allowlist>,
}

/// The label upper-cased, anything but letters and digits turned into `_`.
fn label_variable(name: &str, label: &str) -> String {
    let label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{name}_{label}")
}

/// `SPLITSECPC_PEER_PASSWORD_<LABEL>`.
fn password_variable(label: &str) -> String {
    label_variable("SPLITSECPC_PEER_PASSWORD", label)
}

/// `SPLITSECPC_PEER_RELAY_<LABEL>`: the observer's relay address, if any.
fn relay_variable(label: &str) -> String {
    label_variable("SPLITSECPC_PEER_RELAY", label)
}

impl PeerConfig {
    /// `SPLITSECPC_PEERS`, a comma-separated list of `[label=]host:port`; the
    /// password is `SPLITSECPC_PEER_PASSWORD_<LABEL>`, else
    /// `SPLITSECPC_PEER_PASSWORD`, else Revised's literal `password`. `None`
    /// when peering is off, which is the default.
    pub fn from_env() -> Option<Self> {
        let list = std::env::var("SPLITSECPC_PEERS").ok()?;
        let default =
            std::env::var("SPLITSECPC_PEER_PASSWORD").unwrap_or_else(|_| "password".to_string());
        let mut config = Self::parse(&list, &default, |name| std::env::var(name).ok())?;
        config.allowlist = std::env::var("SPLITSECPC_PEER_ALLOWLIST")
            .ok()
            .and_then(|names| Allowlist::parse(&names));
        Some(config)
    }

    pub fn parse(
        list: &str,
        default_password: &str,
        variable: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut peers: Vec<PeerSpec> = Vec::new();
        for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (label, address) = match entry.split_once('=') {
                Some((label, address)) => (label.trim(), address.trim()),
                None => (entry.split(':').next().unwrap_or(entry), entry),
            };
            if label.is_empty() || address.is_empty() {
                log_warn!("Peering: ignoring the entry {entry:?}");
                continue;
            }
            if peers.iter().any(|p| p.label == label) {
                log_warn!("Peering: the label {label:?} is used twice; the second is ignored");
                continue;
            }
            if peers.len() == MAX_PEERS {
                log_warn!("Peering: only the first {MAX_PEERS} peers are used");
                break;
            }
            let password =
                variable(&password_variable(label)).unwrap_or_else(|| default_password.to_string());
            let relay = variable(&relay_variable(label)).filter(|address| !address.is_empty());
            peers.push(PeerSpec {
                label: label.to_string(),
                address: address.to_string(),
                password,
                relay,
            });
        }
        (!peers.is_empty()).then_some(Self {
            peers,
            allowlist: None,
        })
    }
}

/// A local player a shadow stands in for: a real player, or a stand-in in a
/// lobby that is mirrored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPlayer {
    pub pid: u32,
    pub name: String,
    /// Where the player's game is reached, as registered with us: what the
    /// shadow registers on each peer.
    pub urls: Vec<String>,
    /// A stand-in: no game runs behind it, so its shadow has to do what a
    /// joining game would, asking the lobby's players to probe it.
    pub standin: bool,
}

/// A local public lobby, to be shown on the peers.
#[derive(Debug, Clone)]
pub struct LocalLobby {
    pub gid: u32,
    pub gathering: Gathering,
    /// Everybody in it who is ours (the owner among them); peers' players
    /// are not listed.
    pub participants: Vec<LocalPlayer>,
}

/// Everything about our side the peers should mirror, sent whole whenever
/// it changes: reconciling a snapshot is idempotent, so a lost call is
/// simply retried.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub lobbies: Vec<LocalLobby>,
    /// Local players inside a peer's lobby (a synthetic gathering ID).
    pub joins: Vec<(LocalPlayer, u32)>,
}

impl Snapshot {
    /// A comparable form, to send a snapshot only when it changed.
    pub fn key(&self) -> Vec<u8> {
        let mut w = Writer::default();
        let player = |w: Writer, p: &LocalPlayer| {
            let w = w.u32(p.pid).string(&p.name).u32(p.urls.len() as u32);
            p.urls.iter().fold(w, |w, url| w.string(url))
        };
        for lobby in &self.lobbies {
            w = lobby.gathering.write(w.u32(lobby.gid));
            w = w.u32(lobby.participants.len() as u32);
            w = lobby.participants.iter().fold(w, player);
        }
        w = w.u32(u32::MAX);
        for (p, gid) in &self.joins {
            w = player(w.u32(*gid), p);
        }
        w.0
    }
}

/// What the lobby server asks of the manager.
#[derive(Debug, Clone)]
pub enum Intent {
    /// A local player signed in: shadow them on every peer.
    Present(LocalPlayer),
    /// A local player left.
    Gone { pid: u32 },
    /// The lobbies and joins to mirror.
    Snapshot(Snapshot),
    /// The player's game asked a peer's players to probe it (NAT traversal):
    /// the URLs are those of the peer's stations.
    Probe { pid: u32, targets: Vec<String> },
}

/// A peer's player, as the lobby server will know them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePlayer {
    /// The synthetic PID.
    pub pid: u32,
    pub name: String,
}

/// A peer's player in a lobby, with where their game is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteParticipant {
    pub pid: u32,
    pub urls: Vec<String>,
}

/// Live numbers for one peer, refreshed from the observer's read-only polls.
/// `players` is the remote accounts seen online (friends list and public
/// lobbies, excluding our own shadows), `lobbies` the public lobbies seen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerStats {
    pub label: String,
    pub online: bool,
    pub players: u32,
    pub lobbies: u32,
}

/// A lobby on a peer, in our terms: synthetic IDs throughout.
#[derive(Debug, Clone)]
pub struct RemoteLobby {
    pub gid: u32,
    pub gathering: Gathering,
    pub participants: Vec<RemoteParticipant>,
    /// Holds an allowlisted player (local shadow or peer player), so our
    /// stand-ins may join it even when nobody allowlisted is signed in here.
    pub allowed: bool,
}

/// What the manager found out.
#[derive(Debug, Clone)]
pub enum Event {
    /// Everybody on a peer who is not one of our own shadows, as of now.
    Presence {
        peer: usize,
        players: Vec<RemotePlayer>,
    },
    /// The public lobbies on a peer that are not our own mirrors.
    Lobbies {
        peer: usize,
        lobbies: Vec<RemoteLobby>,
    },
    /// Who from a peer is in one of our mirrored lobbies.
    Guests {
        gid: u32,
        peer: usize,
        guests: Vec<RemoteParticipant>,
    },
    /// The PID a peer knows one of our players or stand-ins by: what they
    /// have to be called toward that peer's games.
    ShadowId {
        local: u32,
        peer: usize,
        remote: u32,
    },
    /// A peer asked us to have local player `pid`'s game probe `url`.
    Probe { pid: u32, url: String },
}

/// The side of the manager the lobby server holds.
pub struct Handle {
    pub intents: Sender<Intent>,
    pub events: Receiver<Event>,
    pub stats: Arc<Mutex<Vec<PeerStats>>>,
}

/// A synthetic lobby ID: a stride per peer, then the peer's own ID.
const GID_STRIDE: u32 = 0x0100_0000;

pub fn synthetic_gid(peer: usize, remote: u32) -> u32 {
    PEER_GID_BASE + peer as u32 * GID_STRIDE + (remote % GID_STRIDE)
}

/// The peer and the peer's own ID behind a synthetic lobby ID.
pub fn split_gid(gid: u32) -> Option<(usize, u32)> {
    let offset = gid.checked_sub(PEER_GID_BASE)?;
    let peer = (offset / GID_STRIDE) as usize;
    (peer < MAX_PEERS).then_some((peer, offset % GID_STRIDE))
}

/// The name the observer signs in under on every peer. It does not register,
/// so it is not a player anywhere.
const OBSERVER: &str = "splitsecpclive";
/// The one kind of lobby the game makes (peers answer every name with
/// all their lobbies, verified on Revised).
const LOBBY_KIND: &str = "ATVGameSession";
/// Most lobbies read from a peer at once.
const MAX_LOBBIES: u32 = 20;
/// Our snapshot is reconciled this often even when unchanged, to retry.
const RECONCILE_EVERY: Duration = Duration::from_secs(1);

/// Starts the manager thread. It is idle (no sockets) until the first
/// `Present`, unless `hosting` is set: a server with stand-in stations of
/// its own keeps its observer online so it can place them in the peers'
/// public lobbies (the stand-ins are players hosted here).
#[cfg(test)]
pub fn start(config: PeerConfig, accounts: Option<Arc<dyn Accounts>>, hosting: bool) -> Handle {
    start_with_stats(config, accounts, hosting, Arc::new(Mutex::new(Vec::new())))
}

/// Starts the manager, filling the given live per-peer stats for the API.
pub fn start_with_stats(
    config: PeerConfig,
    accounts: Option<Arc<dyn Accounts>>,
    hosting: bool,
    stats: Arc<Mutex<Vec<PeerStats>>>,
) -> Handle {
    let (intents, intents_in) = channel();
    let (events_out, events) = channel();
    let manager = Manager::new(config, accounts, hosting, events_out, Arc::clone(&stats));
    std::thread::Builder::new()
        .name("peering".into())
        .spawn(move || manager.run(intents_in))
        .expect("could not start the peering thread");
    Handle {
        intents,
        events,
        stats,
    }
}

/// A local player's sessions on the peers.
struct Shadow {
    player: LocalPlayer,
    /// One slot per peer.
    sessions: Vec<Session>,
    /// Made for a mirrored lobby (a stand-in) rather than a sign-in: it goes
    /// when no lobby needs it.
    for_lobby: bool,
}

#[derive(Default)]
struct Session {
    client: Option<PeerClient>,
    connecting: bool,
    /// When the next sign-in attempt may start.
    retry_at: Option<Instant>,
    failures: u32,
}

/// A sign-in to start: who (`None` for the observer), where, as what, and the
/// stations to register (`None` for the observer, which does not).
type Wanted = (Option<u32>, usize, String, Option<Vec<String>>);

type Connected = (Option<u32>, usize, Result<PeerClient, Error>);

/// One of our lobbies as it stands on a peer.
struct Mirror {
    remote_gid: u32,
    /// The local owner, whose shadow made it.
    owner: u32,
    /// What was last sent, to send changes only.
    sent: Vec<u8>,
}

struct Manager {
    config: PeerConfig,
    accounts: Option<Arc<dyn Accounts>>,
    stats: Arc<Mutex<Vec<PeerStats>>>,
    /// Stand-in stations of ours exist: stay connected to the peers even
    /// with no real player here, to top their public lobbies up.
    hosting: bool,
    events: Sender<Event>,
    shadows: BTreeMap<u32, Shadow>,
    /// Per peer, the session that polls: signed in, never registered.
    observers: Vec<Session>,
    /// Per peer, the last list of players sent.
    published: Vec<Vec<RemotePlayer>>,
    /// Per peer, the names of everyone the last poll listed, by their own PID.
    names: Vec<HashMap<u32, String>>,
    /// Per peer, the last lobby list sent, as bytes.
    published_lobbies: Vec<Vec<u8>>,
    /// Local IDs of peer public lobbies holding an allowlisted player: our
    /// stand-in shadows may join those even with nobody allowlisted here.
    allowed_peer_lobbies: HashSet<u32>,
    /// Per peer, where the bounded guest scan over public lobbies resumes.
    watch_cursor: Vec<usize>,
    /// The last guests sent per (peer, local lobby).
    published_guests: HashMap<(usize, u32), Vec<RemoteParticipant>>,
    /// Per peer, when a poll last got an answer.
    answered: Vec<Option<Instant>>,
    next_poll: Vec<Instant>,
    /// Per peer, polls in a row that got no answer: they back off, so a dead
    /// peer neither costs the others their turn nor is hammered.
    poll_failures: Vec<u32>,
    /// (peer, lowercase name) to synthetic PID, reused for the whole run.
    allocated: HashMap<(usize, String), u32>,
    /// Our lobbies on the peers, by (peer, local lobby).
    mirrors: HashMap<(usize, u32), Mirror>,
    /// Which (peer, player, remote lobby) a shadow has joined.
    joined: HashSet<(usize, u32, u32)>,
    /// Who the last poll listed in each (peer, remote lobby), and where.
    listed: HashMap<(usize, u32), ListedParticipants>,
    /// Which (peer, stand-in, remote lobby, remote player) has been asked to
    /// probe the stand-in.
    probed: HashSet<(usize, u32, u32, u32)>,
    last_standin_probe: Option<Instant>,
    want: Snapshot,
    next_reconcile: Instant,
    connected_tx: Sender<Connected>,
    connected_rx: Receiver<Connected>,
}

impl Manager {
    fn new(
        config: PeerConfig,
        accounts: Option<Arc<dyn Accounts>>,
        hosting: bool,
        events: Sender<Event>,
        stats: Arc<Mutex<Vec<PeerStats>>>,
    ) -> Self {
        let peers = config.peers.len();
        let initial: Vec<PeerStats> = config
            .peers
            .iter()
            .map(|peer| PeerStats {
                label: peer.label.clone(),
                ..PeerStats::default()
            })
            .collect();
        if let Ok(mut stats) = stats.lock() {
            *stats = initial;
        }
        let (connected_tx, connected_rx) = channel();
        Manager {
            config,
            accounts,
            stats,
            hosting,
            events,
            shadows: BTreeMap::new(),
            observers: (0..peers).map(|_| Session::default()).collect(),
            published: vec![Vec::new(); peers],
            names: vec![HashMap::new(); peers],
            published_lobbies: vec![Vec::new(); peers],
            allowed_peer_lobbies: HashSet::new(),
            watch_cursor: vec![0; peers],
            published_guests: HashMap::new(),
            answered: vec![None; peers],
            next_poll: vec![Instant::now(); peers],
            poll_failures: vec![0; peers],
            allocated: HashMap::new(),
            mirrors: HashMap::new(),
            joined: HashSet::new(),
            listed: HashMap::new(),
            probed: HashSet::new(),
            last_standin_probe: None,
            want: Snapshot::default(),
            next_reconcile: Instant::now(),
            connected_tx,
            connected_rx,
        }
    }

    fn peers(&self) -> usize {
        self.config.peers.len()
    }

    /// Whether the peers are kept connected: while a real player is here, or
    /// while this server hosts stand-in stations of its own. With an
    /// allowlist and nobody signed in here, that is only the small read-only
    /// observer watch for a peer public lobby holding an allowlisted player.
    fn active(&self) -> bool {
        !self.shadows.is_empty() || self.hosting
    }

    /// Only watching a peer for an allowlisted player's public lobby: no
    /// local shadow of an allowlisted account, only stand-in hosting.
    fn watching(&self) -> bool {
        self.hosting && self.config.allowlist.is_some() && self.shadows.is_empty()
    }

    /// Publishes one peer's current numbers for the API/website.
    fn set_stats(&self, peer: usize, online: bool, players: usize, lobbies: usize) {
        let mut all = self.stats.lock().expect("peer stats lock");
        let Some(stat) = all.get_mut(peer) else {
            return;
        };
        let next = PeerStats {
            label: stat.label.clone(),
            online,
            players: players.min(u32::MAX as usize) as u32,
            lobbies: lobbies.min(u32::MAX as usize) as u32,
        };
        if *stat != next {
            *stat = next;
        }
    }

    fn allows(&self, name: &str) -> bool {
        self.config
            .allowlist
            .as_ref()
            .is_none_or(|allowlist| allowlist.allows(name))
    }

    fn label(&self, peer: usize) -> &str {
        &self.config.peers[peer].label
    }

    fn run(mut self, intents: Receiver<Intent>) {
        loop {
            let wait = if self.active() {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(500)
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
        self.hang_up_all();
    }

    fn hang_up_all(&mut self) {
        for shadow in self.shadows.values_mut() {
            shadow.hang_up();
        }
        for observer in &mut self.observers {
            if let Some(client) = &mut observer.client {
                client.disconnect();
            }
            observer.client = None;
        }
    }

    fn intent(&mut self, intent: Intent) {
        match intent {
            Intent::Present(player) => {
                if self.allows(&player.name) {
                    self.shadow(player, false);
                }
            }
            Intent::Gone { pid } => {
                // Tell the peers the player quit before the session closes:
                // a dropped connection alone leaves them listed until the
                // peer notices the timeout, not as a leave.
                self.forget_joins(pid);
                if let Some(mut shadow) = self.shadows.remove(&pid) {
                    shadow.hang_up();
                }
                if !self.active() {
                    self.go_idle();
                }
            }
            Intent::Snapshot(sync) => {
                self.want = sync;
                self.next_reconcile = Instant::now();
            }
            Intent::Probe { pid, targets } => self.probe(pid, &targets),
        }
    }

    /// Makes sure `player` has sessions; a changed name or station list is a
    /// new sign-in.
    fn shadow(&mut self, player: LocalPlayer, for_lobby: bool) {
        if let Some(old) = self.shadows.get_mut(&player.pid) {
            if old.player == player {
                // A real sign-in outlives the lobby it was first made for.
                old.for_lobby &= for_lobby;
                return;
            }
        }
        let sessions = (0..self.peers()).map(|_| Session::default()).collect();
        let pid = player.pid;
        // Leave its joined lobby on each peer before replacing the old
        // session (changing the name or stations signs in afresh).
        self.forget_joins(pid);
        if let Some(mut old) = self.shadows.insert(
            pid,
            Shadow {
                player,
                sessions,
                for_lobby,
            },
        ) {
            old.hang_up();
        }
        // A real shadow starts the full poll at once, not after a watching
        // observer's slow interval.
        self.next_poll.fill(Instant::now());
    }

    /// Sends a Leave to every peer lobby `pid`'s shadow joined, while its
    /// session is still up (the peer's client shows a quit from that;
    /// dropping the connection does not).
    fn forget_joins(&mut self, pid: u32) {
        let joins: Vec<(usize, u32)> = self
            .joined
            .iter()
            .filter(|&&(_, p, _)| p == pid)
            .map(|&(peer, _, gid)| (peer, gid))
            .collect();
        for (peer, gid) in joins {
            self.leave(peer, pid, gid);
        }
        self.joined.retain(|&(_, p, _)| p != pid);
    }

    /// Nobody is present: nothing stays open and everything synthetic goes.
    fn go_idle(&mut self) {
        self.want = Snapshot::default();
        self.mirrors.clear();
        self.joined.clear();
        self.listed.clear();
        self.probed.clear();
        for peer in 0..self.peers() {
            if let Some(client) = &mut self.observers[peer].client {
                client.disconnect();
            }
            self.observers[peer] = Session::default();
            let stale = std::mem::take(&mut self.published[peer]);
            if !stale.is_empty() {
                let _ = self.events.send(Event::Presence {
                    peer,
                    players: Vec::new(),
                });
            }
            if !std::mem::take(&mut self.published_lobbies[peer]).is_empty() {
                let _ = self.events.send(Event::Lobbies {
                    peer,
                    lobbies: Vec::new(),
                });
            }
            self.names[peer].clear();
            self.answered[peer] = None;
            self.poll_failures[peer] = 0;
            self.next_poll[peer] = Instant::now();
            self.watch_cursor[peer] = 0;
        }
        self.published_guests.clear();
        self.allowed_peer_lobbies.clear();
        if let Ok(mut stats) = self.stats.lock() {
            for stat in stats.iter_mut() {
                stat.online = false;
                stat.players = 0;
                stat.lobbies = 0;
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        self.collect_sign_ins();
        self.service(now);
        self.connect_missing(now);
        if now >= self.next_reconcile {
            self.next_reconcile = now + RECONCILE_EVERY;
            self.reconcile();
        }
        if self.active() {
            for peer in 0..self.peers() {
                if now >= self.next_poll[peer] {
                    if self.watching() {
                        self.watch_poll(peer, now);
                    } else {
                        self.next_poll[peer] = now + PRESENCE_EVERY;
                        self.poll(peer, now);
                    }
                }
            }
        }
        self.probe_for_standins(now);
    }

    /// Asks the players in a peer's lobby to probe the stand-ins that joined
    /// it. A joining game does this itself, and a host that is never asked
    /// does not fetch the newcomer's address, so the stand-in stays
    /// invisible to it. One stand-in at a time, as for our own games.
    fn probe_for_standins(&mut self, now: Instant) {
        let (joined, listed) = (&self.joined, &self.listed);
        // Whoever left, on either side, is asked again if they come back.
        self.probed.retain(|&(peer, pid, gid, target)| {
            joined.contains(&(peer, pid, gid))
                && listed
                    .get(&(peer, gid))
                    .is_some_and(|players| players.iter().any(|(p, _)| *p == target))
        });
        if self
            .last_standin_probe
            .is_some_and(|last| now.saturating_duration_since(last) < STANDIN_PROBE_GAP)
        {
            return;
        }
        let next = self.joined.iter().find_map(|&(peer, pid, gid)| {
            if !self.shadows.get(&pid).is_some_and(|s| s.player.standin) {
                return None;
            }
            // Our own shadows have no game at their address to ask.
            let own = self.own_remote_pids(peer);
            let targets: Vec<(u32, Vec<String>)> = self
                .listed
                .get(&(peer, gid))?
                .iter()
                .filter(|(target, urls)| {
                    !urls.is_empty()
                        && !own.contains(target)
                        && !self.probed.contains(&(peer, pid, gid, *target))
                })
                .cloned()
                .collect();
            (!targets.is_empty()).then_some((peer, pid, gid, targets))
        });
        let Some((peer, pid, gid, targets)) = next else {
            return;
        };
        let urls: Vec<&String> = targets.iter().flat_map(|(_, urls)| urls).collect();
        let parameters = urls
            .iter()
            .fold(Writer::default().u32(urls.len() as u32), |w, url| {
                w.string(url)
            })
            .0;
        self.last_standin_probe = Some(now);
        let Some(client) = self.client(pid, peer) else {
            return;
        };
        match client.call_within(crate::server::PROTOCOL_NAT, 1, &parameters, POLL_TIMEOUT) {
            Ok(_) => {
                log_info!(
                    "Peering: asked {} player(s) of lobby {gid} on peer {peer} to probe the stand-in PID {pid}",
                    targets.len()
                );
                self.probed
                    .extend(targets.iter().map(|&(target, _)| (peer, pid, gid, target)));
            }
            Err(error) => {
                log_warn!("Peering: PID {pid} could not ask to be probed: {error}")
            }
        }
    }

    fn collect_sign_ins(&mut self) {
        while let Ok((pid, peer, result)) = self.connected_rx.try_recv() {
            let session = match pid {
                None => Some(&mut self.observers[peer]),
                Some(pid) => self
                    .shadows
                    .get_mut(&pid)
                    .and_then(|shadow| shadow.sessions.get_mut(peer)),
            };
            let Some(session) = session else {
                // The player left while the sign-in was under way.
                if let Ok(mut client) = result {
                    client.disconnect();
                }
                continue;
            };
            session.connecting = false;
            let label = self.config.peers[peer].label.clone();
            match result {
                Ok(client) => {
                    log_info!(
                        "Peering: {} is on {label}",
                        pid.map_or("the observer".to_string(), |pid| format!("PID {pid}"))
                    );
                    session.failures = 0;
                    if let Some(local) = pid {
                        let _ = self.events.send(Event::ShadowId {
                            local,
                            peer,
                            remote: client.pid,
                        });
                    }
                    let session = match pid {
                        None => &mut self.observers[peer],
                        Some(pid) => {
                            &mut self.shadows.get_mut(&pid).expect("found above").sessions[peer]
                        }
                    };
                    session.client = Some(client);
                    if pid.is_none() {
                        self.next_poll[peer] = Instant::now();
                    }
                }
                Err(error) => {
                    session.failures += 1;
                    let delay =
                        (RETRY_MIN * 2u32.saturating_pow(session.failures - 1)).min(RETRY_MAX);
                    session.retry_at = Some(Instant::now() + delay);
                    log_warn!("Peering: signing in on {label} failed: {error}");
                }
            }
        }
    }

    /// Answers acknowledgements and the peer's own calls, and notices a lost
    /// connection.
    fn service(&mut self, now: Instant) {
        let mut probes = Vec::new();
        for (&pid, shadow) in &mut self.shadows {
            for (peer, session) in shadow.sessions.iter_mut().enumerate() {
                let Some(client) = &mut session.client else {
                    continue;
                };
                let alive = client.pump(Duration::ZERO).is_ok() && !client.is_closed();
                for call in client.take_incoming() {
                    // NAT traversal: InitiateProbe(url) asks this player's
                    // game to probe the peer's station at `url`.
                    if call.protocol == crate::server::PROTOCOL_NAT && call.method == 2 {
                        if let Some(url) = Reader(&call.parameters).string() {
                            log_debug!(
                                "Peering: peer {peer} asks PID {pid} to probe station {url}"
                            );
                            probes.push(Event::Probe { pid, url });
                        }
                    }
                }
                if !alive {
                    log_warn!("Peering: PID {pid} lost its session on peer {peer}");
                    session.client = None;
                    session.retry_at = Some(now + RETRY_MIN);
                    self.joined.retain(|&(p, q, _)| !(p == peer && q == pid));
                    self.mirrors
                        .retain(|&(p, _), m| !(p == peer && m.owner == pid));
                }
            }
        }
        for event in probes {
            let _ = self.events.send(event);
        }
        for (peer, observer) in self.observers.iter_mut().enumerate() {
            if let Some(client) = &mut observer.client {
                client.take_incoming();
                if client.pump(Duration::ZERO).is_err() || client.is_closed() {
                    log_warn!("Peering: the observer lost its session on peer {peer}");
                    observer.client = None;
                    observer.retry_at = Some(now + RETRY_MIN);
                }
            }
        }
    }

    fn connect_missing(&mut self, now: Instant) {
        let mut wanted: Vec<Wanted> = Vec::new();
        for (&pid, shadow) in &self.shadows {
            for (peer, session) in shadow.sessions.iter().enumerate() {
                if session.client.is_none()
                    && !session.connecting
                    && !session.retry_at.is_some_and(|at| now < at)
                {
                    wanted.push((
                        Some(pid),
                        peer,
                        shadow.player.name.clone(),
                        Some(shadow.player.urls.clone()),
                    ));
                }
            }
        }
        if self.active() {
            for (peer, session) in self.observers.iter().enumerate() {
                if session.client.is_none()
                    && !session.connecting
                    && !session.retry_at.is_some_and(|at| now < at)
                {
                    wanted.push((None, peer, OBSERVER.to_string(), None));
                }
            }
        }
        for (pid, peer, name, urls) in wanted {
            let session = match pid {
                None => &mut self.observers[peer],
                Some(pid) => &mut self.shadows.get_mut(&pid).expect("listed").sessions[peer],
            };
            session.connecting = true;
            let address = self.config.peers[peer].address.clone();
            let password = self.config.peers[peer].password.clone();
            let relay = if pid.is_none() {
                self.config.peers[peer].relay.clone()
            } else {
                None
            };
            let done = self.connected_tx.clone();
            std::thread::spawn(move || {
                let result = match relay.as_deref() {
                    Some(relay) => PeerClient::sign_in_with_relay(
                        &address,
                        &name,
                        &password,
                        urls.as_deref(),
                        Some(relay),
                    ),
                    None => PeerClient::sign_in(&address, &name, &password, urls.as_deref()),
                };
                let _ = done.send((pid, peer, result));
            });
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
                .peer_player(&self.config.peers[peer].label, name)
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

    /// The remote PIDs of our own shadows on a peer.
    fn own_remote_pids(&self, peer: usize) -> HashSet<u32> {
        self.shadows
            .values()
            .filter_map(|shadow| shadow.sessions[peer].client.as_ref().map(|c| c.pid))
            .collect()
    }

    /// The remote PIDs of our own shadows on a peer, with their local names.
    fn own_remote_names(&self, peer: usize) -> HashMap<u32, String> {
        self.shadows
            .values()
            .filter_map(|shadow| {
                shadow.sessions[peer]
                    .client
                    .as_ref()
                    .map(|c| (c.pid, shadow.player.name.clone()))
            })
            .collect()
    }

    /// One observer round for a peer: players, then lobbies and who is in
    /// them. Peers without a usable friends list (Back on Air always answers
    /// it empty) still have players: those named by the lobbies they own,
    /// host or take part in are discovered here, with a placeholder name
    /// when the peer offers none.
    fn poll(&mut self, peer: usize, now: Instant) {
        let own = self.own_remote_pids(peer);
        let own_names = self.own_remote_names(peer);
        let label = self.label(peer).to_string();
        let Some(observer) = self.observers[peer].client.as_mut() else {
            self.expire(peer, now);
            return;
        };
        let friends = observer.call_within(
            PROTOCOL_FRIENDS,
            10,
            &Writer::default().u8(FRIENDS[0]).u8(FRIENDS[1]).0,
            POLL_TIMEOUT,
        );
        let found = match friends {
            Ok(data) => read_friends(&data),
            Err(error) => {
                log_warn!("Peering: asking {label} for its players failed: {error}");
                self.poll_failures[peer] += 1;
                let delay = (PRESENCE_EVERY * 2u32.saturating_pow(self.poll_failures[peer]))
                    .min(POLL_BACKOFF_MAX);
                self.next_poll[peer] = now + delay;
                self.expire(peer, now);
                return;
            }
        };
        self.answered[peer] = Some(now);
        self.poll_failures[peer] = 0;
        let Some(friend_list) = found else {
            log_warn!("Peering: {label} sent a friends list that did not parse");
            return;
        };
        let mut names: HashMap<u32, String> = friend_list.into_iter().collect();
        for (&remote, name) in &own_names {
            names.insert(remote, name.clone());
        }

        // Lobbies first: on a peer whose friends list is empty, the lobby
        // owners, hosts and participants are the only players we can learn.
        let gathered = self.observers[peer]
            .client
            .as_mut()
            .and_then(|observer| {
                observer
                    .call_within(
                        PROTOCOL_MATCHMAKING,
                        17,
                        &Writer::default()
                            .string(LOBBY_KIND)
                            .u32(0)
                            .u32(MAX_LOBBIES)
                            .0,
                        POLL_TIMEOUT,
                    )
                    .ok()
            })
            .and_then(|data| read_gatherings(&data));
        let failed = gathered.is_none();
        let ours: HashMap<u32, u32> = self
            .mirrors
            .iter()
            .filter(|((p, _), _)| *p == peer)
            .map(|((_, gid), m)| (m.remote_gid, *gid))
            .collect();
        let mut scanned: Vec<ScannedLobby> = Vec::new();
        if let Some(gatherings) = gathered {
            for gathering in gatherings {
                let remote_gid = gathering.id;
                let local = ours.get(&remote_gid).copied();
                let mine = local.is_some() || own.contains(&gathering.owner);
                if !mine && gathering.is_public() != Some(true) {
                    continue;
                }
                let Some(observer) = self.observers[peer].client.as_mut() else {
                    return;
                };
                let urls = observer.call_within(
                    PROTOCOL_MATCHMAKING,
                    16,
                    &Writer::default().u32(remote_gid).0,
                    POLL_TIMEOUT,
                );
                let Ok(urls) = urls else { continue };
                let listed = participant_urls(&urls);
                let virtual_lobby = listed
                    .iter()
                    .any(|(_, urls)| urls.iter().any(|url| is_virtual_station_url(url)));
                let host_description = lobby_host_name(&gathering).map(str::to_string);
                for remote in std::iter::once(gathering.owner)
                    .chain(std::iter::once(gathering.host))
                    .chain(listed.iter().map(|(remote, _)| *remote))
                {
                    if let Some(name) = own_names.get(&remote) {
                        names.insert(remote, name.clone());
                    } else if remote == gathering.host && host_description.is_some() {
                        names
                            .entry(remote)
                            .or_insert_with(|| host_description.clone().expect("checked"));
                    } else {
                        names
                            .entry(remote)
                            .or_insert_with(|| placeholder_name(remote));
                    }
                }
                scanned.push(ScannedLobby {
                    gathering,
                    listed,
                    local,
                    mine,
                    virtual_lobby,
                });
            }
        } else {
            // Keep what an earlier lobby scan discovered while the list is
            // unavailable; the next successful poll drops who is gone.
            for (&remote, name) in &self.names[peer] {
                names.entry(remote).or_insert_with(|| name.clone());
            }
        }
        if failed {
            log_warn!("Peering: asking {label} for its lobbies failed");
        }
        self.names[peer] = names.clone();
        if !failed {
            self.listed.retain(|&(p, _), _| p != peer);
            self.listed.extend(
                scanned
                    .iter()
                    .map(|lobby| ((peer, lobby.gathering.id), lobby.listed.clone())),
            );
        }

        let mut players: Vec<RemotePlayer> = Vec::new();
        for (&remote, name) in &names {
            if own.contains(&remote) || name.is_empty() {
                continue;
            }
            let pid = self.synthetic(peer, name);
            if !players.iter().any(|p| p.pid == pid) {
                players.push(RemotePlayer {
                    pid,
                    name: name.clone(),
                });
            }
        }
        players.sort_by_key(|p| p.pid);
        let player_count = players.len();
        if players != self.published[peer] {
            self.published[peer] = players.clone();
            let _ = self.events.send(Event::Presence { peer, players });
        }

        let mut lobbies = Vec::new();
        let mut allowed_here: HashSet<u32> = HashSet::new();
        let mut guests: Vec<(u32, Vec<RemoteParticipant>)> = Vec::new();
        let mut public_count = 0usize;
        for ScannedLobby {
            gathering,
            listed,
            local,
            mine,
            virtual_lobby,
        } in scanned
        {
            let remote_gid = gathering.id;
            if local.is_none() && !mine && gathering.is_public() == Some(true) {
                public_count += 1;
            }
            if virtual_lobby {
                continue;
            }
            let allowed = self.config.allowlist.as_ref().is_none_or(|allowlist| {
                std::iter::once(gathering.owner)
                    .chain(std::iter::once(gathering.host))
                    .chain(listed.iter().map(|(remote, _)| *remote))
                    .filter_map(|remote| names.get(&remote))
                    .any(|name| allowlist.allows(name))
            });
            let participants = self.participants_from(peer, &listed, &own, &names);
            if let Some(local) = local {
                guests.push((local, participants));
                continue;
            }
            if mine {
                continue;
            }
            let (Some(owner), Some(host)) =
                (names.get(&gathering.owner), names.get(&gathering.host))
            else {
                continue;
            };
            let gathering = Gathering {
                id: synthetic_gid(peer, remote_gid),
                owner: self.synthetic(peer, owner),
                host: self.synthetic(peer, host),
                participants: Vec::new(),
                ..gathering
            };
            if allowed {
                allowed_here.insert(gathering.id);
            }
            lobbies.push(RemoteLobby {
                gid: gathering.id,
                gathering,
                participants,
                allowed,
            });
        }
        self.allowed_peer_lobbies
            .retain(|gid| split_gid(*gid).map(|(p, _)| p) != Some(peer));
        self.allowed_peer_lobbies.extend(allowed_here);
        self.set_stats(peer, true, player_count, public_count);
        let key: Vec<u8> = lobbies
            .iter()
            .fold(Writer::default(), |w, lobby| {
                let w = w.u8(u8::from(lobby.allowed));
                let w = lobby.gathering.write(w.u32(lobby.gid));
                lobby.participants.iter().fold(w, |w, p| {
                    p.urls.iter().fold(w.u32(p.pid), |w, url| w.string(url))
                })
            })
            .0;
        if key != self.published_lobbies[peer] {
            self.published_lobbies[peer] = key;
            let _ = self.events.send(Event::Lobbies { peer, lobbies });
        }
        for (gid, now) in guests {
            if self.published_guests.get(&(peer, gid)) != Some(&now) {
                self.published_guests.insert((peer, gid), now.clone());
                let _ = self.events.send(Event::Guests {
                    gid,
                    peer,
                    guests: now,
                });
            }
        }
    }

    /// One read-only update from a watching observer. With an allowlist
    /// and nobody allowlisted signed in here, ask the peers list slowly;
    /// while an allowlisted account is online, scan public lobbies with
    /// small reads and publish only a lobby that holds one. Nothing else
    /// is mirrored, joined or allocated from these polls.
    fn watch_poll(&mut self, peer: usize, now: Instant) {
        let Some(allowlist) = self.config.allowlist.clone() else {
            return;
        };
        if self.observers[peer].client.is_none() {
            self.expire(peer, now);
            self.next_poll[peer] = now + PRESENCE_EVERY;
            return;
        }
        let friends = self.observers[peer]
            .client
            .as_mut()
            .expect("observer")
            .call_within(
                PROTOCOL_FRIENDS,
                10,
                &Writer::default().u8(FRIENDS[0]).u8(FRIENDS[1]).0,
                POLL_TIMEOUT,
            );
        let found = match friends {
            Ok(data) => read_friends(&data),
            Err(error) => {
                log_warn!(
                    "Peering: asking {} for its players failed: {error}",
                    self.label(peer)
                );
                self.poll_failures[peer] += 1;
                let delay = (WATCH_IDLE_EVERY
                    * 2u32.saturating_pow(self.poll_failures[peer].saturating_sub(1)))
                .min(POLL_BACKOFF_MAX);
                self.next_poll[peer] = now + delay;
                self.expire(peer, now);
                return;
            }
        };
        let Some(friend_list) = found else {
            log_warn!(
                "Peering: {} sent a friends list that did not parse",
                self.label(peer)
            );
            self.next_poll[peer] = now + WATCH_IDLE_EVERY;
            return;
        };
        self.answered[peer] = Some(now);
        self.poll_failures[peer] = 0;
        let mut names: HashMap<u32, String> = friend_list.into_iter().collect();
        let allowed_pids: HashSet<u32> = names
            .iter()
            .filter(|(_, name)| allowlist.allows(name))
            .map(|(&pid, _)| pid)
            .collect();
        let observer_pid = self.observers[peer]
            .client
            .as_ref()
            .map(|client| client.pid);
        let own = self.own_remote_pids(peer);
        let mut seen_pids: HashSet<u32> = names
            .keys()
            .copied()
            .filter(|pid| !own.contains(pid) && Some(*pid) != observer_pid)
            .collect();
        // The public lobby list is also the peer's live lobby count; it is
        // one small read-only query in the same once-a-minute watch cycle.
        let gathered = self.observers[peer]
            .client
            .as_mut()
            .and_then(|observer| {
                observer
                    .call_within(
                        PROTOCOL_MATCHMAKING,
                        17,
                        &Writer::default()
                            .string(LOBBY_KIND)
                            .u32(0)
                            .u32(MAX_LOBBIES)
                            .0,
                        POLL_TIMEOUT,
                    )
                    .ok()
            })
            .and_then(|data| read_gatherings(&data));
        let Some(gatherings) = gathered else {
            log_warn!(
                "Peering: asking {} for its lobbies failed",
                self.label(peer)
            );
            self.poll_failures[peer] += 1;
            let base = if allowed_pids.is_empty() {
                WATCH_IDLE_EVERY
            } else {
                WATCH_ACTIVE_EVERY
            };
            let delay = (base * 2u32.saturating_pow(self.poll_failures[peer].saturating_sub(1)))
                .min(POLL_BACKOFF_MAX);
            self.next_poll[peer] = now + delay;
            return;
        };
        let public: Vec<Gathering> = gatherings
            .into_iter()
            .filter(|gathering| gathering.is_public() == Some(true))
            .collect();
        let lobby_count = public.len();
        for gathering in &public {
            for pid in [gathering.owner, gathering.host] {
                if !own.contains(&pid) && Some(pid) != observer_pid {
                    seen_pids.insert(pid);
                }
            }
        }
        let described_allowed = |gathering: &Gathering| {
            lobby_host_name(gathering).is_some_and(|name| allowlist.allows(name))
        };
        let active = !allowed_pids.is_empty() || public.iter().any(described_allowed);
        let observer_virtual = self.observers[peer]
            .client
            .as_ref()
            .is_some_and(|client| is_virtual_station_url(&client.public_url));
        let mut lobbies = Vec::new();
        let mut presence: Vec<RemotePlayer> = Vec::new();
        if active {
            let mut matched: Option<(Gathering, ListedParticipants)> = None;
            // An allowlisted owner or host (by PID from the friends list, or
            // by the host name in the lobby description on Back on Air, whose
            // friends list is always empty) needs no guest scan at all.
            for gathering in &public {
                if described_allowed(gathering)
                    || allowed_pids.contains(&gathering.owner)
                    || allowed_pids.contains(&gathering.host)
                {
                    if let Some(listed) = self.watch_participants(peer, gathering.id) {
                        for (pid, _) in &listed {
                            if !own.contains(pid) && Some(*pid) != observer_pid {
                                seen_pids.insert(*pid);
                            }
                        }
                        matched = Some((gathering.clone(), listed));
                        break;
                    }
                }
            }
            if matched.is_none() && !allowed_pids.is_empty() && !public.is_empty() {
                let total = public.len();
                let start = self.watch_cursor[peer] % total;
                for step in 0..total.min(WATCH_PARTICIPANT_LOOKUPS) {
                    let at = (start + step) % total;
                    let gathering = &public[at];
                    let Some(listed) = self.watch_participants(peer, gathering.id) else {
                        continue;
                    };
                    for (pid, _) in &listed {
                        if !own.contains(pid) && Some(*pid) != observer_pid {
                            seen_pids.insert(*pid);
                        }
                    }
                    if listed.iter().any(|(pid, _)| allowed_pids.contains(pid)) {
                        matched = Some((gathering.clone(), listed));
                        break;
                    }
                }
                self.watch_cursor[peer] = (start + WATCH_PARTICIPANT_LOOKUPS) % total;
            }
            if let Some((gathering, listed)) = matched {
                // A lobby in Back on Air's relay pool cannot be joined by our
                // stand-ins until that relay is bridged; keep its numbers in
                // the live stats, but do not publish or try to top it up.
                let virtual_lobby = observer_virtual
                    || listed
                        .iter()
                        .any(|(_, urls)| urls.iter().any(|url| is_virtual_station_url(url)));
                if !virtual_lobby {
                    let referenced: Vec<u32> = std::iter::once(gathering.owner)
                        .chain(std::iter::once(gathering.host))
                        .chain(listed.iter().map(|(remote, _)| *remote))
                        .collect();
                    if let Some(host_name) = lobby_host_name(&gathering) {
                        names
                            .entry(gathering.host)
                            .or_insert_with(|| host_name.to_string());
                        if gathering.owner == gathering.host {
                            names
                                .entry(gathering.owner)
                                .or_insert_with(|| host_name.to_string());
                        }
                    }
                    for &remote in &referenced {
                        names
                            .entry(remote)
                            .or_insert_with(|| placeholder_name(remote));
                    }
                    let owner_name = names[&gathering.owner].clone();
                    let host_name = names[&gathering.host].clone();
                    let local_gid = synthetic_gid(peer, gathering.id);
                    let owner = self.synthetic(peer, &owner_name);
                    let host = self.synthetic(peer, &host_name);
                    let participants: Vec<RemoteParticipant> = listed
                        .iter()
                        .filter_map(|(remote, urls)| {
                            let name = names.get(remote)?;
                            Some(RemoteParticipant {
                                pid: self.synthetic(peer, name),
                                urls: urls.clone(),
                            })
                        })
                        .collect();
                    for remote in referenced {
                        let name = &names[&remote];
                        let pid = self.synthetic(peer, name);
                        if !presence.iter().any(|p| p.pid == pid) {
                            presence.push(RemotePlayer {
                                pid,
                                name: name.clone(),
                            });
                        }
                    }
                    presence.sort_by_key(|p| p.pid);
                    lobbies.push(RemoteLobby {
                        gid: local_gid,
                        gathering: Gathering {
                            id: local_gid,
                            owner,
                            host,
                            participants: Vec::new(),
                            ..gathering
                        },
                        participants,
                        allowed: true,
                    });
                }
            }
        }
        self.set_stats(peer, true, seen_pids.len(), lobby_count);
        if presence != self.published[peer] {
            self.published[peer] = presence.clone();
            let _ = self.events.send(Event::Presence {
                peer,
                players: presence,
            });
        }
        self.allowed_peer_lobbies
            .retain(|gid| split_gid(*gid).map(|(p, _)| p) != Some(peer));
        for lobby in &lobbies {
            self.allowed_peer_lobbies.insert(lobby.gid);
        }
        let key: Vec<u8> = lobbies
            .iter()
            .fold(Writer::default(), |w, lobby| {
                let w = w.u8(u8::from(lobby.allowed));
                let w = lobby.gathering.write(w.u32(lobby.gid));
                lobby.participants.iter().fold(w, |w, p| {
                    p.urls.iter().fold(w.u32(p.pid), |w, url| w.string(url))
                })
            })
            .0;
        if key != self.published_lobbies[peer] {
            self.published_lobbies[peer] = key;
            let _ = self.events.send(Event::Lobbies { peer, lobbies });
        }
        self.next_poll[peer] = now
            + if active {
                WATCH_ACTIVE_EVERY
            } else {
                WATCH_IDLE_EVERY
            };
    }

    /// One small read-only participant query for a watching observer.
    fn watch_participants(&mut self, peer: usize, remote_gid: u32) -> Option<ListedParticipants> {
        let observer = self.observers[peer].client.as_mut()?;
        let data = observer
            .call_within(
                PROTOCOL_MATCHMAKING,
                16,
                &Writer::default().u32(remote_gid).0,
                POLL_TIMEOUT,
            )
            .ok()?;
        Some(participant_urls(&data))
    }

    /// A peer that stopped answering loses its synthetic players.
    fn expire(&mut self, peer: usize, now: Instant) {
        let stale = self.answered[peer].is_none_or(|at| now - at > PEER_EXPIRY);
        if stale && !self.published[peer].is_empty() {
            log_warn!(
                "Peering: {} stopped answering; its players are removed",
                self.label(peer)
            );
            self.published[peer].clear();
            let _ = self.events.send(Event::Presence {
                peer,
                players: Vec::new(),
            });
            if !std::mem::take(&mut self.published_lobbies[peer]).is_empty() {
                let _ = self.events.send(Event::Lobbies {
                    peer,
                    lobbies: Vec::new(),
                });
            }
            self.allowed_peer_lobbies
                .retain(|gid| split_gid(*gid).map(|(p, _)| p) != Some(peer));
            self.set_stats(peer, false, 0, 0);
        }
    }

    /// The players in a `GetParticipantsURLs` answer, with their URLs: the
    /// URLs say whose they are (`PID=`). Our shadows and the unregistered
    /// caller (an empty URL) are left out.
    fn participants_from(
        &mut self,
        peer: usize,
        listed: &[(u32, Vec<String>)],
        own: &HashSet<u32>,
        names: &HashMap<u32, String>,
    ) -> Vec<RemoteParticipant> {
        let mut found = Vec::new();
        for (remote, urls) in listed {
            if own.contains(remote) {
                continue;
            }
            let Some(name) = names.get(remote) else {
                continue;
            };
            found.push(RemoteParticipant {
                pid: self.synthetic(peer, name),
                urls: urls.clone(),
            });
        }
        found
    }

    /// Drops from `want` what the allowlist excludes: public lobbies without
    /// an allowlisted participant, and joins to peer lobbies without one.
    /// A lobby that does hold an allowlisted player is kept whole, with all
    /// its local participants, so the peered lobby is complete.
    fn restrict_snapshot(&self, want: &mut Snapshot) {
        let Some(allowlist) = &self.config.allowlist else {
            return;
        };
        want.lobbies.retain(|lobby| {
            lobby
                .participants
                .iter()
                .any(|player| allowlist.allows(&player.name))
        });
        let peered: HashSet<u32> = want
            .joins
            .iter()
            .filter(|(player, _)| allowlist.allows(&player.name))
            .map(|(_, gid)| *gid)
            .collect();
        want.joins
            .retain(|(_, gid)| peered.contains(gid) || self.allowed_peer_lobbies.contains(gid));
    }

    /// Brings the peers in line with `want`: our public lobbies shown there,
    /// their players in them, and our players inside theirs.
    fn reconcile(&mut self) {
        if !self.active() {
            return;
        }
        let mut want = self.want.clone();
        self.restrict_snapshot(&mut want);
        // Stand-ins and the like have no sign-in of their own: they are
        // present exactly while a mirrored lobby holds them.
        let mut needed: HashSet<u32> = HashSet::new();
        for lobby in &want.lobbies {
            for player in &lobby.participants {
                needed.insert(player.pid);
                if !self.shadows.contains_key(&player.pid) {
                    self.shadow(player.clone(), true);
                }
            }
        }
        // A player of ours inside a peer's lobby (a stand-in the peer's
        // lobby was topped up with, or a local player who joined one) needs
        // a shadow on that peer before the join can be sent.
        for (player, _gid) in &want.joins {
            needed.insert(player.pid);
            if !self.shadows.contains_key(&player.pid) {
                self.shadow(player.clone(), true);
            }
        }
        let gone: Vec<u32> = self
            .shadows
            .iter()
            .filter(|(pid, s)| s.for_lobby && !needed.contains(pid))
            .map(|(&pid, _)| pid)
            .collect();
        for pid in gone {
            self.forget_joins(pid);
            if let Some(mut shadow) = self.shadows.remove(&pid) {
                shadow.hang_up();
            }
        }
        for peer in 0..self.peers() {
            self.reconcile_peer(peer, &want);
        }
    }

    fn client(&mut self, pid: u32, peer: usize) -> Option<&mut PeerClient> {
        self.shadows
            .get_mut(&pid)?
            .sessions
            .get_mut(peer)?
            .client
            .as_mut()
    }

    fn reconcile_peer(&mut self, peer: usize, want: &Snapshot) {
        let mut live: HashSet<u32> = HashSet::new();
        for lobby in &want.lobbies {
            let owner = lobby.gathering.owner;
            let Some(remote_owner) = self.client(owner, peer).map(|c| c.pid) else {
                continue;
            };
            live.insert(lobby.gid);
            let existing = self.mirrors.get(&(peer, lobby.gid)).map(|m| m.remote_gid);
            let wire = Gathering {
                id: existing.unwrap_or(0),
                owner: remote_owner,
                host: remote_owner,
                participants: Vec::new(),
                ..lobby.gathering.clone()
            };
            let bytes = wire.write(Writer::default()).0;
            match existing {
                None => {
                    let made = self
                        .client(owner, peer)
                        .map(|c| c.call_within(PROTOCOL_MATCHMAKING, 1, &bytes, POLL_TIMEOUT));
                    match made {
                        Some(Ok(data)) => {
                            let Some(remote_gid) = Reader(&data).u32() else {
                                continue;
                            };
                            log_info!(
                                "Peering: lobby {} is lobby {remote_gid} on {}",
                                lobby.gid,
                                self.label(peer)
                            );
                            self.mirrors.insert(
                                (peer, lobby.gid),
                                Mirror {
                                    remote_gid,
                                    owner,
                                    sent: bytes,
                                },
                            );
                        }
                        Some(Err(error)) => {
                            log_warn!("Peering: showing lobby {} failed: {error}", lobby.gid)
                        }
                        None => {}
                    }
                }
                Some(_) => {
                    let changed = self.mirrors[&(peer, lobby.gid)].sent != bytes;
                    if changed {
                        let updated = self
                            .client(owner, peer)
                            .map(|c| c.call_within(PROTOCOL_MATCHMAKING, 4, &bytes, POLL_TIMEOUT));
                        if let Some(Ok(_)) = updated {
                            if let Some(m) = self.mirrors.get_mut(&(peer, lobby.gid)) {
                                m.sent = bytes;
                            }
                        }
                    }
                }
            }
            let Some(remote_gid) = self.mirrors.get(&(peer, lobby.gid)).map(|m| m.remote_gid)
            else {
                continue;
            };
            // The registering game joins its own lobby too (the retail game
            // sends Participate after RegisterGathering); without this the
            // peer's participants list omits the host.
            self.join(peer, owner, remote_gid);
            let here: HashSet<u32> = lobby
                .participants
                .iter()
                .map(|p| p.pid)
                .filter(|&pid| pid != owner)
                .collect();
            for &pid in &here {
                self.join(peer, pid, remote_gid);
            }
            let leaving: Vec<u32> = self
                .joined
                .iter()
                .filter(|&&(p, pid, gid)| {
                    p == peer && gid == remote_gid && pid != owner && !here.contains(&pid)
                })
                .map(|&(_, pid, _)| pid)
                .collect();
            for pid in leaving {
                self.leave(peer, pid, remote_gid);
            }
        }
        // Lobbies that closed.
        let closed: Vec<(u32, u32, u32)> = self
            .mirrors
            .iter()
            .filter(|((p, gid), _)| *p == peer && !live.contains(gid))
            .map(|((_, gid), m)| (*gid, m.remote_gid, m.owner))
            .collect();
        for (gid, remote_gid, owner) in closed {
            if let Some(client) = self.client(owner, peer) {
                let _ = client.call_within(
                    PROTOCOL_MATCHMAKING,
                    2,
                    &Writer::default().u32(remote_gid).0,
                    POLL_TIMEOUT,
                );
            }
            self.mirrors.remove(&(peer, gid));
            self.joined
                .retain(|&(p, _, g)| !(p == peer && g == remote_gid));
            self.published_guests.remove(&(peer, gid));
        }
        // Our players in the peer's lobbies.
        let mirrored: HashSet<u32> = self
            .mirrors
            .iter()
            .filter(|((p, _), _)| *p == peer)
            .map(|(_, m)| m.remote_gid)
            .collect();
        let mut wanted: HashSet<(u32, u32)> = HashSet::new();
        for (player, gid) in &want.joins {
            if let Some((p, remote_gid)) = split_gid(*gid) {
                if p == peer {
                    wanted.insert((player.pid, remote_gid));
                    self.join(peer, player.pid, remote_gid);
                }
            }
        }
        let leaving: Vec<(u32, u32)> = self
            .joined
            .iter()
            .filter(|&&(p, pid, gid)| {
                p == peer && !mirrored.contains(&gid) && !wanted.contains(&(pid, gid))
            })
            .map(|&(_, pid, gid)| (pid, gid))
            .collect();
        for (pid, gid) in leaving {
            self.leave(peer, pid, gid);
        }
    }

    fn join(&mut self, peer: usize, pid: u32, remote_gid: u32) {
        if self.joined.contains(&(peer, pid, remote_gid)) {
            return;
        }
        let joined = self.client(pid, peer).map(|c| {
            c.call_within(
                PROTOCOL_MATCHMAKING,
                11,
                &Writer::default().u32(remote_gid).string("").0,
                POLL_TIMEOUT,
            )
        });
        match joined {
            Some(Ok(_)) => {
                log_info!("Peering: PID {pid} joined lobby {remote_gid} on peer {peer}");
                self.joined.insert((peer, pid, remote_gid));
            }
            Some(Err(error)) => {
                log_warn!("Peering: PID {pid} could not join lobby {remote_gid}: {error}")
            }
            None => {}
        }
    }

    fn leave(&mut self, peer: usize, pid: u32, remote_gid: u32) {
        if let Some(client) = self.client(pid, peer) {
            match client.call_within(
                PROTOCOL_MATCHMAKING,
                12,
                &Writer::default().u32(remote_gid).0,
                POLL_TIMEOUT,
            ) {
                Ok(_) => log_info!("Peering: PID {pid} left lobby {remote_gid} on peer {peer}"),
                Err(error) => log_warn!(
                    "Peering: PID {pid} could not leave lobby {remote_gid} on peer {peer}: {error}"
                ),
            }
        }
        self.joined.remove(&(peer, pid, remote_gid));
    }

    /// Passes a local game's probe request on to the peer whose stations it
    /// names.
    fn probe(&mut self, pid: u32, targets: &[String]) {
        let parameters = targets
            .iter()
            .fold(Writer::default().u32(targets.len() as u32), |w, t| {
                w.string(t)
            })
            .0;
        for peer in 0..self.peers() {
            if let Some(client) = self.client(pid, peer) {
                let _ =
                    client.call_within(crate::server::PROTOCOL_NAT, 1, &parameters, POLL_TIMEOUT);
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

/// The `PID=` a station URL names.
fn url_pid(url: &str) -> Option<u32> {
    url.split(';')
        .find_map(|part| part.strip_prefix("PID="))
        .and_then(|pid| pid.parse().ok())
}

/// One lobby's participant URLs, grouped by remote PID.
type ListedParticipants = Vec<(u32, Vec<String>)>;

/// One lobby found by an observer round, with the participants' URLs and
/// whether it is one of ours or our own mirror.
struct ScannedLobby {
    gathering: Gathering,
    listed: ListedParticipants,
    local: Option<u32>,
    mine: bool,
    /// Behind Back on Air's relay (virtual `10.254.x.y` stations): visible
    /// but not joinable by our stand-ins until the relay is bridged.
    virtual_lobby: bool,
}

/// The station URLs in a `GetParticipantsURLs` answer, grouped by the PID
/// their `PID=` names. The unregistered caller (an empty URL) is skipped.
fn participant_urls(data: &[u8]) -> Vec<(u32, Vec<String>)> {
    let mut reader = Reader(data);
    let mut by_pid: Vec<(u32, Vec<String>)> = Vec::new();
    for _ in 0..reader.u32().unwrap_or(0).min(64) {
        let Some(url) = reader.string().filter(|url| !url.is_empty()) else {
            continue;
        };
        let Some(remote) = url_pid(&url) else {
            continue;
        };
        match by_pid.iter_mut().find(|(pid, _)| *pid == remote) {
            Some((_, urls)) => urls.push(url),
            None => by_pid.push((remote, vec![url])),
        }
    }
    by_pid
}

/// The host name a lobby carries in its description. The game names a
/// lobby after its host's online name; on Back on Air the friends list is
/// always empty, so this is how an allowlisted host is recognised there.
fn lobby_host_name(gathering: &Gathering) -> Option<&str> {
    let name = gathering.description.trim();
    (!name.is_empty()).then_some(name)
}

/// Whether a station URL names a Back on Air relay virtual address
/// (`10.254.x.y`), which our own stations cannot reach directly.
fn is_virtual_station_url(url: &str) -> bool {
    crate::peerclient::url_endpoint(url)
        .is_some_and(|(address, _)| crate::tunnel::virtual_address(&address).is_some())
}

/// The local name used for a peer player whose name the peer does not give
/// out (Back on Air's friends list is always empty). It carries the peer's
/// PID, so every such player gets a distinct, stable synthetic identity.
fn placeholder_name(remote: u32) -> String {
    format!("Player {remote}")
}

/// A friends list: the count, then for each the PID, name, relationship,
/// details and status. The layout is our own server's and verified against
/// Revised's.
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
    let register = std::env::var("SPLITSECPC_SPIKE_NOREGISTER").is_err();
    // `SPLITSECPC_SPIKE_URLS`: station URLs to register with, comma-separated,
    // so a scripted session looks like a game that has addresses (peering
    // mirrors players whose stations are known).
    let urls: Vec<String> = std::env::var("SPLITSECPC_SPIKE_URLS")
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let registered: Option<&[String]> = register.then_some(&urls[..]);
    // `SPLITSECPC_SPIKE_RELAY`: a Back on Air relay address, so the spike
    // session sees the relay pool's lobbies too.
    let relay = std::env::var("SPLITSECPC_SPIKE_RELAY").ok();
    let mut client =
        PeerClient::sign_in_with_relay(address, name, password, registered, relay.as_deref())?;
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
    // Waits first, pumping, when the other side needs time to show lobbies.
    let wait = std::env::var("SPLITSECPC_SPIKE_WAIT")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(0);
    let until = Instant::now() + Duration::from_secs(wait);
    while Instant::now() < until {
        client.pump(Duration::from_millis(100))?;
    }
    for kind in ["ATVGameSession", "ATVPrivateSession", "ATVSession"] {
        let parameters = Writer::default().string(kind).u32(0).u32(20).0;
        match client.call(PROTOCOL_MATCHMAKING, 17, &parameters) {
            Ok(data) => {
                println!(
                    "FindByType {kind}: {} bytes
  {}",
                    data.len(),
                    hex(&data)
                );
                for lobby in crate::matchmaking::read_gatherings(&data).unwrap_or_default() {
                    println!(
                        "  lobby {} {:?} owner {} host {} {}-{} settings {:?} {:?} tail {}",
                        lobby.id,
                        lobby.kind,
                        lobby.owner,
                        lobby.host,
                        lobby.min,
                        lobby.max,
                        lobby.settings,
                        lobby.description,
                        hex(&lobby.tail)
                    );
                    if std::env::var("SPLITSECPC_SPIKE_JOIN").is_ok() {
                        let joined = client.call(
                            PROTOCOL_MATCHMAKING,
                            11,
                            &Writer::default().u32(lobby.id).string("").0,
                        );
                        println!("    joined lobby {}: {joined:?}", lobby.id);
                    }
                    let urls =
                        client.call(PROTOCOL_MATCHMAKING, 16, &Writer::default().u32(lobby.id).0);
                    match urls {
                        Ok(data) => {
                            let mut reader = Reader(&data);
                            for _ in 0..reader.u32().unwrap_or(0) {
                                println!("    participant URL {:?}", reader.string());
                            }
                        }
                        Err(error) => println!("    participants: {error}"),
                    }
                }
            }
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

    fn parse(list: &str) -> Option<PeerConfig> {
        PeerConfig::parse(list, "password", |name| match name {
            "SPLITSECPC_PEER_PASSWORD_BOA" => Some("hunter2".to_string()),
            "SPLITSECPC_PEER_RELAY_BOA" => Some("relay.example:31122".to_string()),
            _ => None,
        })
    }

    #[test]
    fn the_list_of_peers_is_read_and_capped() {
        assert!(parse("").is_none());
        assert!(parse(" , ").is_none());
        let config = parse("a:1, boa=b.example:2 ,").unwrap();
        let seen: Vec<_> = config
            .peers
            .iter()
            .map(|p| (p.label.as_str(), p.address.as_str(), p.password.as_str()))
            .collect();
        // A bare address is its own label; a label can name its own password.
        assert_eq!(
            seen,
            [("a", "a:1", "password"), ("boa", "b.example:2", "hunter2")]
        );
        assert_eq!(config.peers[0].relay, None);
        assert_eq!(
            config.peers[1].relay.as_deref(),
            Some("relay.example:31122")
        );
        let many = (0..12)
            .map(|i| format!("h{i}:1"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(parse(&many).unwrap().peers.len(), MAX_PEERS);
        // The same label twice keeps the first.
        assert_eq!(parse("x=a:1,x=b:2").unwrap().peers.len(), 1);
    }

    #[test]
    fn a_labels_password_variable_is_made_of_letters_and_digits() {
        assert_eq!(
            password_variable("back-on.air"),
            "SPLITSECPC_PEER_PASSWORD_BACK_ON_AIR"
        );
        assert_eq!(
            relay_variable("back-on.air"),
            "SPLITSECPC_PEER_RELAY_BACK_ON_AIR"
        );
    }

    #[test]
    fn virtual_station_urls_are_recognized() {
        assert!(is_virtual_station_url(
            "prudp:/address=10.254.139.191;port=9103;sid=15;type=3"
        ));
        assert!(!is_virtual_station_url(
            "prudp:/address=168.119.255.17;port=31200;sid=15;type=3"
        ));
        assert!(!is_virtual_station_url("nonsense"));
    }

    #[test]
    fn the_allowlist_is_case_insensitive_and_optional() {
        assert_eq!(Allowlist::parse(""), None);
        assert_eq!(Allowlist::parse(" , "), None);
        let allowlist = Allowlist::parse(" WentTheFox, Other ").unwrap();
        assert!(allowlist.allows("wentthefox"));
        assert!(allowlist.allows("OTHER"));
        assert!(!allowlist.allows("Stranger"));
        assert_eq!(allowlist.to_string(), "other, wentthefox");
    }

    fn test_player(pid: u32, name: &str) -> LocalPlayer {
        LocalPlayer {
            pid,
            name: name.into(),
            urls: Vec::new(),
            standin: false,
        }
    }

    #[test]
    fn the_allowlist_keeps_only_lobbies_with_an_allowlisted_player() {
        let (events, _) = channel();
        let mut config = parse("peer=127.0.0.1:1").unwrap();
        config.allowlist = Some(Allowlist::parse("WentTheFox").unwrap());
        let manager = Manager::new(
            config,
            None,
            false,
            events,
            Arc::new(Mutex::new(Vec::new())),
        );
        // Without an allowlist nothing changes.
        let mut unrestricted = Snapshot {
            lobbies: vec![LocalLobby {
                gid: 1,
                gathering: Gathering {
                    kind: "ATVGameSession".into(),
                    id: 1,
                    owner: 1000,
                    host: 1000,
                    min: 2,
                    max: 8,
                    settings: [1, 0, 0, 0],
                    description: "other".into(),
                    tail: Vec::new(),
                    participants: vec![1000],
                },
                participants: vec![test_player(1000, "Other")],
            }],
            joins: vec![(test_player(1000, "Other"), synthetic_gid(0, 9))],
        };
        Manager::new(
            parse("peer=127.0.0.1:1").unwrap(),
            None,
            false,
            channel().0,
            Arc::new(Mutex::new(Vec::new())),
        )
        .restrict_snapshot(&mut unrestricted);
        assert_eq!(unrestricted.lobbies.len(), 1);
        assert_eq!(unrestricted.joins.len(), 1);

        let mut snapshot = Snapshot {
            lobbies: vec![
                LocalLobby {
                    gid: 1,
                    gathering: unrestricted.lobbies[0].gathering.clone(),
                    participants: vec![test_player(1000, "Other")],
                },
                LocalLobby {
                    gid: 2,
                    gathering: Gathering {
                        id: 2,
                        owner: 1001,
                        host: 1001,
                        description: "peered".into(),
                        participants: vec![1001, 1002],
                        ..unrestricted.lobbies[0].gathering.clone()
                    },
                    participants: vec![test_player(1001, "Other"), test_player(1002, "wentthefox")],
                },
            ],
            joins: vec![
                (test_player(1000, "Other"), synthetic_gid(0, 9)),
                (test_player(1001, "Other"), synthetic_gid(0, 10)),
                (test_player(1002, "WentTheFox"), synthetic_gid(0, 10)),
            ],
        };
        manager.restrict_snapshot(&mut snapshot);
        assert_eq!(
            snapshot
                .lobbies
                .iter()
                .map(|lobby| lobby.gid)
                .collect::<Vec<_>>(),
            [2]
        );
        // The whole lobby is kept, both its allowlisted player and the
        // other local player in it.
        let participants: Vec<_> = snapshot.lobbies[0]
            .participants
            .iter()
            .map(|player| player.name.as_str())
            .collect();
        assert_eq!(participants, ["Other", "wentthefox"]);
        assert_eq!(snapshot.joins.len(), 2);
        assert!(snapshot
            .joins
            .iter()
            .all(|(_, gid)| *gid == synthetic_gid(0, 10)));

        // A stand-in joining a peer lobby that holds an allowlisted peer
        // player is kept even though its own name is not allowlisted; one
        // without an allowlisted player is dropped.
        let mut manager = Manager::new(
            {
                let mut config = parse("peer=127.0.0.1:1").unwrap();
                config.allowlist = Some(Allowlist::parse("WentTheFox").unwrap());
                config
            },
            None,
            true,
            channel().0,
            Arc::new(Mutex::new(Vec::new())),
        );
        let allowed_gid = synthetic_gid(0, 11);
        let denied_gid = synthetic_gid(0, 12);
        manager.allowed_peer_lobbies.insert(allowed_gid);
        let mut peer_joins = Snapshot {
            lobbies: Vec::new(),
            joins: vec![
                (test_player(2000, "ARMSTRONG"), allowed_gid),
                (test_player(2000, "ARMSTRONG"), denied_gid),
            ],
        };
        manager.restrict_snapshot(&mut peer_joins);
        assert_eq!(peer_joins.joins.len(), 1);
        assert_eq!(peer_joins.joins[0].1, allowed_gid);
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
        let mut remote =
            PeerClient::sign_in(&peer.auth, "Remote Bob", "password", Some(&[])).unwrap();
        let config = parse(&peer.auth).unwrap();
        let handle = start(config, None, false);

        // What the peer's own players see of us.
        let sees_ann = |remote: &mut PeerClient| {
            let list = remote
                .call(PROTOCOL_FRIENDS, 10, &Writer::default().u8(1).u8(0).0)
                .unwrap();
            read_friends(&list)
                .unwrap()
                .iter()
                .any(|(_, name)| name == "Local Ann")
        };

        // Nobody is present here, so the manager signs nobody in anywhere.
        std::thread::sleep(Duration::from_millis(1500));
        assert!(handle.events.try_recv().is_err());
        assert!(!sees_ann(&mut remote));

        handle
            .intents
            .send(Intent::Present(LocalPlayer {
                pid: 1000,
                name: "Local Ann".into(),
                urls: Vec::new(),
                standin: false,
            }))
            .unwrap();
        let players = wait_for(&handle.events, |event| match event {
            Event::Presence { peer: 0, players } if !players.is_empty() => Some(players.clone()),
            _ => None,
        });
        // Bob only: Ann's own shadow is not shown back to her, and the
        // observer is not a player at all.
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].name, "Remote Bob");
        assert!(is_peer_pid(players[0].pid));
        // The shadow is a player on the peer (its sign-in can finish after
        // the observer's first poll).
        eventually("the shadow is on the peer", || sees_ann(&mut remote));

        handle.intents.send(Intent::Gone { pid: 1000 }).unwrap();
        wait_for(&handle.events, |event| match event {
            Event::Presence { peer: 0, players } if players.is_empty() => Some(()),
            _ => None,
        });
        // The shadow signed out of the peer again.
        let until = Instant::now() + Duration::from_secs(10);
        while sees_ann(&mut remote) {
            assert!(Instant::now() < until, "the shadow stayed on the peer");
            remote.pump(Duration::from_millis(50)).unwrap();
        }
        remote.disconnect();
    }

    #[test]
    fn a_watching_observer_finds_an_allowlisted_players_public_lobby() {
        use crate::peerclient::testing::{loopback, Anyone};
        use crate::server::PROTOCOL_MATCHMAKING as MM;
        let peer = loopback(Arc::new(Anyone::default()));
        let host_urls = vec!["prudp:/address=10.1.1.1;port=9103;sid=15;type=3".to_string()];
        let mut host =
            PeerClient::sign_in(&peer.auth, "WentTheFox", "password", Some(&host_urls)).unwrap();
        let made = host
            .call(MM, 1, &lobby_bytes("hosted on the peer"))
            .unwrap();
        let theirs = Reader(&made).u32().unwrap();
        host.call(MM, 11, &Writer::default().u32(theirs).string("").0)
            .unwrap();
        // Another public lobby without an allowlisted player stays out.
        let mut other =
            PeerClient::sign_in(&peer.auth, "Stranger", "password", Some(&host_urls)).unwrap();
        let made = other.call(MM, 1, &lobby_bytes("not peered")).unwrap();
        let other_gid = Reader(&made).u32().unwrap();
        other
            .call(MM, 11, &Writer::default().u32(other_gid).string("").0)
            .unwrap();

        let mut config = parse(&peer.auth).unwrap();
        config.allowlist = Some(Allowlist::parse("WentTheFox").unwrap());
        // No local sign-in: only hosting stand-ins and the quiet watch.
        let handle = start(config, None, true);
        let lobbies = wait_for(&handle.events, |event| match event {
            Event::Lobbies { peer: 0, lobbies }
                if lobbies
                    .iter()
                    .any(|lobby| lobby.gathering.description == "hosted on the peer") =>
            {
                Some(lobbies.clone())
            }
            _ => None,
        });
        assert_eq!(
            lobbies
                .iter()
                .map(|lobby| lobby.gathering.description.as_str())
                .collect::<Vec<_>>(),
            ["hosted on the peer"]
        );
        assert!(lobbies[0].allowed);
        assert_eq!(lobbies[0].gid, synthetic_gid(0, theirs));
        assert!(lobbies[0]
            .participants
            .iter()
            .any(|participant| participant.urls.iter().any(|url| url.contains("10.1.1.1"))));
        let stats = handle.stats.lock().unwrap();
        assert_eq!(stats.len(), 1);
        assert!(stats[0].online);
        assert_eq!(stats[0].players, 2);
        assert_eq!(stats[0].lobbies, 2);
        drop(stats);
        host.disconnect();
        other.disconnect();
    }

    #[test]
    fn a_watching_observer_finds_an_allowlisted_host_by_lobby_name() {
        use crate::peerclient::testing::{loopback, Anyone};
        use crate::server::PROTOCOL_MATCHMAKING as MM;
        let peer = loopback(Arc::new(Anyone::default()));
        let host_urls = vec!["prudp:/address=10.1.1.1;port=9103;sid=15;type=3".to_string()];
        // The account name is not allowlisted (as on Back on Air, where the
        // friends list is empty); the lobby description carries the host's
        // online name, which is.
        let mut host =
            PeerClient::sign_in(&peer.auth, "Stranger", "password", Some(&host_urls)).unwrap();
        let made = host.call(MM, 1, &lobby_bytes("WentTheFox")).unwrap();
        let theirs = Reader(&made).u32().unwrap();
        host.call(MM, 11, &Writer::default().u32(theirs).string("").0)
            .unwrap();
        let mut other =
            PeerClient::sign_in(&peer.auth, "Other", "password", Some(&host_urls)).unwrap();
        let made = other.call(MM, 1, &lobby_bytes("not peered")).unwrap();
        let other_gid = Reader(&made).u32().unwrap();
        other
            .call(MM, 11, &Writer::default().u32(other_gid).string("").0)
            .unwrap();

        let mut config = parse(&peer.auth).unwrap();
        config.allowlist = Some(Allowlist::parse("WentTheFox").unwrap());
        let handle = start(config, None, true);
        let lobbies = wait_for(&handle.events, |event| match event {
            Event::Lobbies { peer: 0, lobbies }
                if lobbies
                    .iter()
                    .any(|lobby| lobby.gathering.description == "WentTheFox") =>
            {
                Some(lobbies.clone())
            }
            _ => None,
        });
        assert_eq!(
            lobbies
                .iter()
                .map(|lobby| lobby.gathering.description.as_str())
                .collect::<Vec<_>>(),
            ["WentTheFox"]
        );
        assert!(lobbies[0].allowed);
        assert_eq!(lobbies[0].gid, synthetic_gid(0, theirs));
        host.disconnect();
        other.disconnect();
    }

    #[test]
    fn only_allowlisted_accounts_and_their_lobbies_trigger_peering() {
        use crate::peerclient::testing::{loopback, Anyone};
        let peer = loopback(Arc::new(Anyone::default()));
        let mut remote =
            PeerClient::sign_in(&peer.auth, "Remote Bob", "password", Some(&[])).unwrap();
        let mut config = parse(&peer.auth).unwrap();
        config.allowlist = Some(Allowlist::parse("WentTheFox").unwrap());
        // Stand-in hosting alone starts only the quiet watch: nothing is
        // mirrored or allocated until an allowlisted player turns up, and a
        // non-allowlisted local sign-in still does nothing.
        let handle = start(config, None, true);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(handle.events.try_recv().is_err());
        handle
            .intents
            .send(Intent::Present(LocalPlayer {
                pid: 1000,
                name: "Other".into(),
                urls: Vec::new(),
                standin: false,
            }))
            .unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(handle.events.try_recv().is_err());

        // The allowlisted account brings the observer and its shadow online.
        handle
            .intents
            .send(Intent::Present(LocalPlayer {
                pid: 1001,
                name: "WentTheFox".into(),
                urls: Vec::new(),
                standin: false,
            }))
            .unwrap();
        let players = wait_for(&handle.events, |event| match event {
            Event::Presence { peer: 0, players } if !players.is_empty() => Some(players.clone()),
            _ => None,
        });
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].name, "Remote Bob");

        // One lobby without an allowlisted player, one holding WentTheFox
        // (owned by Other): only the latter is mirrored, whole.
        let template = Gathering {
            kind: "ATVGameSession".into(),
            id: 0,
            owner: 0,
            host: 0,
            min: 2,
            max: 8,
            settings: [1, 0, 0, 0],
            description: String::new(),
            tail: {
                let mut tail = vec![0u8; 40];
                tail[0] = 1;
                tail
            },
            participants: Vec::new(),
        };
        let lobby = |gid, owner, description: &str, participants: Vec<LocalPlayer>| LocalLobby {
            gid,
            gathering: Gathering {
                id: gid,
                owner,
                host: owner,
                description: description.into(),
                participants: participants.iter().map(|p| p.pid).collect(),
                ..template.clone()
            },
            participants,
        };
        handle
            .intents
            .send(Intent::Snapshot(Snapshot {
                lobbies: vec![
                    lobby(10, 1000, "not peered", vec![test_player(1000, "Stranger")]),
                    lobby(
                        11,
                        1002,
                        "peered here",
                        vec![test_player(1002, "Other"), test_player(1001, "WentTheFox")],
                    ),
                ],
                joins: Vec::new(),
            }))
            .unwrap();
        eventually("the allowlisted lobby is shown on the peer", || {
            peer.config
                .matchmaking
                .lock()
                .unwrap()
                .snapshot()
                .lobbies
                .iter()
                .any(|lobby| lobby.description == "peered here")
        });
        std::thread::sleep(Duration::from_millis(1500));
        assert!(peer
            .config
            .matchmaking
            .lock()
            .unwrap()
            .snapshot()
            .lobbies
            .iter()
            .all(|lobby| lobby.description != "not peered"));
        let friends = remote
            .call(PROTOCOL_FRIENDS, 10, &Writer::default().u8(1).u8(0).0)
            .unwrap();
        let names: Vec<_> = read_friends(&friends)
            .unwrap()
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        assert!(names.iter().any(|name| name == "Other"));
        assert!(!names.iter().any(|name| name == "Stranger"));
        remote.disconnect();
    }

    #[test]
    fn several_peers_are_kept_apart_and_a_dead_one_does_not_hold_up_the_rest() {
        use crate::peerclient::testing::{loopback, Anyone};
        let first = loopback(Arc::new(Anyone::default()));
        let second = loopback(Arc::new(Anyone::default()));
        // Nothing answers here: a peer that is down.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut one = PeerClient::sign_in(&first.auth, "Same Name", "password", Some(&[])).unwrap();
        let mut two =
            PeerClient::sign_in(&second.auth, "Same Name", "password", Some(&[])).unwrap();
        let mut two_more =
            PeerClient::sign_in(&second.auth, "Other", "password", Some(&[])).unwrap();
        let list = format!(
            "dead={},first={},second={}",
            silent.local_addr().unwrap(),
            first.auth,
            second.auth
        );
        let handle = start(parse(&list).unwrap(), None, false);
        handle
            .intents
            .send(Intent::Present(LocalPlayer {
                pid: 1000,
                name: "Local Ann".into(),
                urls: Vec::new(),
                standin: false,
            }))
            .unwrap();
        let mut seen: HashMap<usize, Vec<RemotePlayer>> = HashMap::new();
        let until = Instant::now() + Duration::from_secs(30);
        while !(seen.get(&1).is_some_and(|p| p.len() == 1)
            && seen.get(&2).is_some_and(|p| p.len() == 2))
        {
            assert!(Instant::now() < until, "peers never reported: {seen:?}");
            if let Ok(Event::Presence { peer, players }) =
                handle.events.recv_timeout(Duration::from_millis(200))
            {
                seen.insert(peer, players);
            }
        }
        // The same name on two peers is two players, each in its peer's range.
        assert_eq!(seen[&1][0].name, "Same Name");
        assert_eq!(seen[&2].iter().filter(|p| p.name == "Same Name").count(), 1);
        let ids: HashSet<u32> = seen.values().flatten().map(|p| p.pid).collect();
        assert_eq!(ids.len(), 3);
        assert!(seen[&1].iter().all(
            |p| p.pid / PEER_PID_STRIDE == (PEER_PID_BASE + PEER_PID_STRIDE) / PEER_PID_STRIDE
        ));
        assert!(seen.get(&0).is_none_or(|p| p.is_empty()));
        for client in [&mut one, &mut two, &mut two_more] {
            client.disconnect();
        }
    }

    fn lobby_bytes(description: &str) -> Vec<u8> {
        // Attribute 0 is 1 for a public lobby.
        let mut tail = vec![0u8; 40];
        tail[0] = 1;
        Gathering {
            kind: "ATVGameSession".into(),
            id: 0,
            owner: 0,
            host: 0,
            min: 2,
            max: 8,
            settings: [1, 0, 0, 0],
            description: description.into(),
            tail,
            participants: Vec::new(),
        }
        .write(Writer::default())
        .0
    }

    fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(25);
        while !check() {
            assert!(Instant::now() < until, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn lobbies_are_mirrored_both_ways_and_joins_cross() {
        use crate::peerclient::testing::{loopback, Anyone};
        use crate::server::PROTOCOL_MATCHMAKING as MM;
        let peer = loopback(Arc::new(Anyone::default()));
        let ours = loopback(Arc::new(Anyone::default()));
        let handle = start(parse(&peer.auth).unwrap(), None, false);
        ours.config.matchmaking.lock().unwrap().set_peering(handle);

        // A host on the peer with a public lobby.
        let host_urls = vec!["prudp:/address=10.1.1.1;port=9103;sid=15;type=3".to_string()];
        let mut host =
            PeerClient::sign_in(&peer.auth, "Peer Host", "password", Some(&host_urls)).unwrap();
        let made = host.call(MM, 1, &lobby_bytes("hosted there")).unwrap();
        let theirs = Reader(&made).u32().unwrap();
        // The game joins its own lobby after making it.
        host.call(MM, 11, &Writer::default().u32(theirs).string("").0)
            .unwrap();

        // Our player signs in here.
        let ann_urls = vec!["prudp:/address=10.2.2.2;port=9103;sid=15;type=3".to_string()];
        let mut ann =
            PeerClient::sign_in(&ours.auth, "Local Ann", "password", Some(&ann_urls)).unwrap();

        // The peer's lobby is listed to her, under a synthetic ID.
        let mut found = None;
        eventually("the peer's lobby is listed here", || {
            let list = ann
                .call(
                    MM,
                    17,
                    &Writer::default().string("ATVGameSession").u32(0).u32(20).0,
                )
                .unwrap();
            found = crate::matchmaking::read_gatherings(&list)
                .unwrap()
                .into_iter()
                .find(|g| g.description == "hosted there");
            found.is_some()
        });
        let lobby = found.unwrap();
        assert_eq!(split_gid(lobby.id), Some((0, theirs)));
        assert!(is_peer_pid(lobby.owner));
        // Joining it joins her shadow on the peer.
        ann.call(MM, 11, &Writer::default().u32(lobby.id).string("").0)
            .unwrap();
        eventually("her shadow joined the peer's lobby", || {
            let urls = host.call(MM, 16, &Writer::default().u32(theirs).0).unwrap();
            // The host is first and the caller's own last; a joiner is
            // between: three entries (the host listed to itself is alone).
            Reader(&urls).u32().unwrap() >= 1 && {
                let found = peer.config.matchmaking.lock().unwrap().snapshot();
                found
                    .lobbies
                    .iter()
                    .any(|l| l.id == theirs && l.participants.len() == 2)
            }
        });

        // Her own public lobby is shown on the peer, and a guest there joins.
        let made = ann.call(MM, 1, &lobby_bytes("hosted here")).unwrap();
        let mine = Reader(&made).u32().unwrap();
        ann.call(MM, 11, &Writer::default().u32(mine).string("").0)
            .unwrap();
        eventually("her lobby is shown on the peer", || {
            peer.config
                .matchmaking
                .lock()
                .unwrap()
                .snapshot()
                .lobbies
                .iter()
                .any(|l| l.description == "hosted here")
        });
        let mut guest =
            PeerClient::sign_in(&peer.auth, "Peer Guest", "password", Some(&host_urls)).unwrap();
        let shown = peer
            .config
            .matchmaking
            .lock()
            .unwrap()
            .snapshot()
            .lobbies
            .into_iter()
            .find(|l| l.description == "hosted here")
            .unwrap();
        guest
            .call(MM, 11, &Writer::default().u32(shown.id).string("").0)
            .unwrap();
        eventually("the guest is in her lobby here", || {
            ours.config
                .matchmaking
                .lock()
                .unwrap()
                .snapshot()
                .lobbies
                .iter()
                .any(|l| l.description == "hosted here" && l.participants.len() == 2)
        });

        // When her lobby closes, it goes from the peer.
        ann.call(MM, 2, &Writer::default().u32(mine).0).unwrap();
        eventually("her lobby is gone from the peer", || {
            !peer
                .config
                .matchmaking
                .lock()
                .unwrap()
                .snapshot()
                .lobbies
                .iter()
                .any(|l| l.description == "hosted here")
        });
        for client in [&mut host, &mut guest, &mut ann] {
            client.disconnect();
        }
    }

    #[test]
    fn a_standins_shadow_asks_the_peers_host_to_probe_it() {
        use crate::peerclient::testing::{loopback, Anyone};
        use crate::server::{PROTOCOL_MATCHMAKING as MM, PROTOCOL_NAT};
        let peer = loopback(Arc::new(Anyone::default()));
        // A game on the peer hosting a public lobby: it joins its own.
        let host_urls = vec!["prudp:/address=10.1.1.1;port=9103;sid=15;type=3".to_string()];
        let mut host =
            PeerClient::sign_in(&peer.auth, "Peer Host", "password", Some(&host_urls)).unwrap();
        let made = host.call(MM, 1, &lobby_bytes("hosted there")).unwrap();
        let theirs = Reader(&made).u32().unwrap();
        host.call(MM, 11, &Writer::default().u32(theirs).string("").0)
            .unwrap();

        let handle = start(parse(&peer.auth).unwrap(), None, true);
        let standin = LocalPlayer {
            pid: 1024,
            name: "ARMSTRONG".into(),
            urls: vec!["prudp:/address=10.3.3.3;port=31200;sid=15;type=3".to_string()],
            standin: true,
        };
        handle
            .intents
            .send(Intent::Snapshot(Snapshot {
                lobbies: Vec::new(),
                joins: vec![(standin, synthetic_gid(0, theirs))],
            }))
            .unwrap();

        let until = Instant::now() + Duration::from_secs(20);
        let mut asked = None;
        while asked.is_none() && Instant::now() < until {
            host.pump(Duration::from_millis(50)).unwrap();
            asked = host
                .take_incoming()
                .into_iter()
                .filter(|call| call.protocol == PROTOCOL_NAT && call.method == 2)
                .find_map(|call| Reader(&call.parameters).string());
        }
        let remote = wait_for(&handle.events, |event| match event {
            Event::ShadowId {
                local: 1024,
                peer: 0,
                remote,
            } => Some(*remote),
            _ => None,
        });
        let lobbies = peer.config.matchmaking.lock().unwrap().snapshot().lobbies;
        let lobby = lobbies.iter().find(|l| l.id == theirs).unwrap();
        assert!(lobby.participants.contains(&remote));
        let url = asked.expect("the host was never asked to probe the stand-in");
        assert!(url.contains("address=10.3.3.3;port=31200"), "{url}");
        host.disconnect();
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
