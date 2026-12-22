//! The authentication server and the secure server. Formats other than what the
//! README lists as verified follow other Quazal games and are assumptions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use signal_hook::consts::{SIGINT, SIGTERM};

use crate::accounts::{self, Account, Accounts, Database};
use crate::api;
use crate::crypto::{self, payload_cipher};
use crate::describe;
use crate::limits::Buckets;
use crate::matchmaking::{Matchmaking, NOTIFY_JOIN, VIRTUAL_STANDIN_NAME, VIRTUAL_STANDIN_PID};
use crate::metrics;
use crate::peer;
use crate::prudp::ParseError;
use crate::prudp::*;
use crate::racetunnel::RaceTunnel;
use crate::rmc::{Reader, Request, Writer};
use crate::stats;
use crate::trace;
use crate::tunnel::Tunnel;
use crate::tunnelcontrol::RemoteTunnels;
use crate::{hex, is_transient};

pub(crate) const PROTOCOL_AUTHENTICATION: u8 = 0x0a;
pub(crate) const PROTOCOL_NAT: u8 = 0x03;
pub(crate) const PROTOCOL_SECURE: u8 = 0x0b;
pub(crate) const PROTOCOL_FRIENDS: u8 = 0x14;
pub(crate) const PROTOCOL_MATCHMAKING: u8 = 0x15;
pub(crate) const PROTOCOL_NOTIFICATIONS: u8 = 0x0e;
pub(crate) const PROTOCOL_ACCOUNTS: u8 = 0x19;

/// The principal of the secure server, which tickets are issued for.
pub(crate) const SERVER_PID: u32 = 2;
/// The account every game knows, which can only create accounts. Its password
/// is a constant of the retail game (as found by Back on Air).
const GUEST_PID: u32 = 100;
const GUEST_NAME: &str = "guest";
const GUEST_PASSWORD: &[u8] = b"h7fyctiuucf";

pub(crate) const RESULT_OK: u32 = 0x0001_0001;
/// RendezVous::InvalidUsername
const ERROR_USERNAME_EXISTS: u32 = 0x8003_0066;
const ERROR_NOT_IMPLEMENTED: u32 = 0x8001_0002;
const ERROR_ACCESS_DENIED: u32 = 0x8001_0006;
const ERROR_INVALID_USERNAME: u32 = 0x8003_0064;

/// Larger than any message we expect, so a peer cannot fill our memory.
pub(crate) const MAX_MESSAGE: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 512;
const MAX_PER_ADDRESS: usize = 8;
/// DATA packets kept while one before them is missing.
const MAX_AHEAD: u16 = 32;
/// How long a ticket may be used to connect.
const TICKET_LIFETIME: Duration = Duration::from_secs(120);
pub const RACE_TUNNEL_PORT: u16 = 31200;

/// The first race tunnel port: `SPLITSECPC_RACE_TUNNEL_PORT` where a second
/// server runs beside another on one machine, 31200 otherwise.
pub fn race_tunnel_port() -> u16 {
    std::env::var("SPLITSECPC_RACE_TUNNEL_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(RACE_TUNNEL_PORT)
}
/// Payload bytes of one DATA packet of ours.
pub(crate) const MAX_FRAGMENT: usize = 900;
pub(crate) const RESEND_AFTER: Duration = Duration::from_millis(1500);
pub(crate) const RESEND_TRIES: u8 = 8;
/// Stand-in `NAT` 2 probe requests are spaced this far apart instead of
/// going out together: two in one tick can leave the first target unprobed
/// (seen with two stand-ins in a lobby).
pub(crate) const STANDIN_PROBE_GAP: Duration = Duration::from_millis(400);
/// Silence after which a client is pinged, and again as long as it lasts.
const PING_AFTER: Duration = Duration::from_secs(10);
/// Silence after which a client is dropped. The game can be quiet for long
/// during a race, so players sharing a lobby get much longer.
const IDLE_DROP: Duration = Duration::from_secs(180);
const IDLE_DROP_IN_GAME: Duration = Duration::from_secs(1200);
const IDLE_DROP_AUTHENTICATION: Duration = Duration::from_secs(20);

/// Stands for a player's address in the logs: the same for the same address and
/// port while the server runs, and not reversible without its random salt.
pub fn who(address: impl std::fmt::Display) -> String {
    static SALT: std::sync::LazyLock<[u8; 16]> = std::sync::LazyLock::new(crypto::random);
    let digest = crypto::seal(&*SALT, address.to_string().as_bytes());
    format!("client #{}", hex(&digest[digest.len() - 3..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Authentication,
    Secure,
}

impl Service {
    /// For traces: a plain word.
    fn name(self) -> &'static str {
        match self {
            Service::Authentication => "auth",
            Service::Secure => "secure",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Service::Authentication => metrics::AUTH,
            Service::Secure => metrics::SECURE,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Service::Authentication => "service=\"auth\"",
            Service::Secure => "service=\"secure\"",
        }
    }
}

pub struct Config {
    pub accounts: Arc<dyn Accounts>,
    /// Where the game is told to find the secure server.
    pub secure_address: String,
    pub secure_port: u16,
    /// Encrypts the part of a ticket only the server reads.
    pub ticket_key: [u8; 16],
    pub matchmaking: Mutex<Matchmaking>,
    /// PIDs whose password changed, for the secure server to sign out.
    pub signed_out: Mutex<Vec<u32>>,
    /// PIDs whose lobby an operator closed: the secure server ends their
    /// connections, so the games disconnect and leave the room on their
    /// own (a "lobby closed" notification alone does not make them).
    pub closed: Mutex<Vec<u32>>,
    /// Tell players about joins and departures. The layout is unverified.
    pub notifications: bool,
    /// Let the game create accounts by itself.
    pub open_registration: bool,
    /// How many players the race tunnel can carry at once, from the ports the
    /// deployment exposes. Zero when it is unknown.
    pub capacity: usize,
    /// Set by a signal or the API to stop and save.
    pub stop: Arc<std::sync::atomic::AtomicBool>,
}

/// Per source address unless said otherwise.
struct Limits {
    packets: Buckets<IpAddr>,
    connects: Buckets<IpAddr>,
    logins: Buckets<IpAddr>,
    /// Accounts created from one address, and by everybody.
    creations: Buckets<IpAddr>,
    all_creations: Buckets<()>,
    /// Tickets for one name: a ticket lets its holder guess passwords offline.
    names: Buckets<(String, IpAddr)>,
    /// RMC calls, per connection.
    calls: Buckets<(SocketAddr, u8)>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            packets: Buckets::new(150.0, 300.0),
            connects: Buckets::new(0.5, 12.0),
            logins: Buckets::new(0.2, 8.0),
            creations: Buckets::new(5.0 / 3600.0, 5.0),
            all_creations: Buckets::new(500.0 / 3600.0, 500.0),
            names: Buckets::new(0.1, 6.0),
            calls: Buckets::new(20.0, 60.0),
        }
    }
}

struct Unacked {
    datagram: Vec<u8>,
    sent: Instant,
    tries: u8,
}

/// The last call a client made, kept so that a poll the server missed while
/// restarting can be answered after it.
struct LastCall {
    protocol: u8,
    method: u32,
    call: u32,
    parameters: Vec<u8>,
    at: Instant,
    /// Read back from the saved state: the game has sent nothing since.
    restored: bool,
}

/// How long after a restore a game may stay silent before its open poll is
/// answered. A game whose poll was answered before the stop polls again
/// within 0.5 s; one whose poll was lost sends nothing until answered
/// (verified 2026-12-08). Answering a call the game had not sent yet broke
/// its calls a few seconds later, and it froze on leaving the lobby.
const SILENT_AFTER_RESTORE: Duration = Duration::from_secs(1);

/// How recent a poll must be when the server stops for its successor to be
/// answered after the restart. The game polls every 0.5 s (verified).
const OPEN_POLL: Duration = Duration::from_secs(2);

struct Connection {
    /// What the client must sign its packets with.
    signature: [u8; 4],
    /// The sequence ID of the client's next DATA packet.
    expected: u16,
    /// Set after a restart: what was sent while the server was down may never
    /// come again, so the next DATA packet is taken as it is.
    resync: bool,
    /// DATA packets that arrived early, by sequence ID.
    ahead: HashMap<u16, Packet>,
    /// Signs everything we send to this client.
    client_signature: [u8; 4],
    session: u8,
    sequence: u16,
    pid: Option<u32>,
    fragments: Vec<u8>,
    /// What we answered to each request, to repeat it if it is sent again.
    replies: HashMap<u16, Vec<Vec<u8>>>,
    /// The client's CONNECT, to address packets of our own.
    template: Packet,
    /// Our reliable packets awaiting an acknowledgement, by sequence ID.
    unacked: HashMap<u16, Unacked>,
    last_seen: Instant,
    last_ping: Option<Instant>,
    ping_sequence: u16,
    last_call: Option<LastCall>,
}

impl Connection {
    /// Splits a message into reliable DATA packets (the last has fragment ID
    /// 0) and keeps them until acknowledged.
    fn send(&mut self, message: &[u8]) -> Vec<Vec<u8>> {
        let parts: Vec<&[u8]> = message.chunks(MAX_FRAGMENT).collect();
        parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                self.sequence = self.sequence.wrapping_add(1);
                let fragment = if i + 1 == parts.len() { 0 } else { i + 1 };
                let mut body = vec![fragment as u8];
                body.extend(pack(part));
                let datagram = Packet {
                    kind: TYPE_DATA,
                    sequence: self.sequence,
                    session: self.session,
                    ..reply_to(
                        &self.template,
                        FLAG_RELIABLE | FLAG_NEED_ACK,
                        self.client_signature,
                        body,
                    )
                }
                .encode();
                let unacked = Unacked {
                    datagram: datagram.clone(),
                    sent: Instant::now(),
                    tries: 1,
                };
                self.unacked.insert(self.sequence, unacked);
                datagram
            })
            .collect()
    }
}

pub struct Server {
    service: Service,
    config: Arc<Config>,
    connections: HashMap<(SocketAddr, u8), Connection>,
    outbox: Vec<(SocketAddr, Vec<u8>)>,
    limits: Limits,
    /// Number of our latest call to a client.
    calls: u32,
    /// When to answer the polls of games still silent since a restore.
    pub answer_polls_at: Option<Instant>,
    /// Stand-in NAT probe requests waiting for their turn: (player to ask,
    /// stand-in PID, URL), sent at most one per `tick`.
    pending_standin_probes: VecDeque<(u32, u32, String)>,
    /// When the last stand-in probe request went out.
    last_standin_probe: Option<Instant>,
}

fn unix_time() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as u32)
}

/// 16 bytes as 32 hexadecimal digits.
fn parse_hash(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(text, 16).ok().map(u128::to_be_bytes)
}

/// A packet going back the way `request` came.
fn reply_to(request: &Packet, flags: u8, signature: [u8; 4], body: Vec<u8>) -> Packet {
    Packet {
        source: request.destination,
        destination: request.source,
        kind: request.kind,
        flags,
        session: request.session,
        signature,
        sequence: request.sequence,
        body,
    }
}

/// Strips the compression flag from a decrypted payload and inflates it.
/// The code of an error response.
fn error_code(response: &[u8]) -> Option<u32> {
    let mut reader = Reader(response);
    let mut body = Reader(reader.buffer()?);
    body.u8()?;
    (body.u8()? == 0).then(|| body.u32())?
}

pub(crate) fn unpack(payload: &[u8]) -> Option<Vec<u8>> {
    match payload.split_first()? {
        (0, data) => Some(data.to_vec()),
        (_, data) => {
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, MAX_MESSAGE).ok()
        }
    }
}

pub(crate) fn pack(message: &[u8]) -> Vec<u8> {
    let mut payload = vec![0];
    payload.extend_from_slice(message);
    payload_cipher(&payload)
}

impl Server {
    pub fn new(service: Service, config: Arc<Config>) -> Self {
        Server {
            service,
            config,
            connections: HashMap::new(),
            outbox: Vec::new(),
            limits: Limits::default(),
            calls: 0,
            answer_polls_at: None,
            pending_standin_probes: VecDeque::new(),
            last_standin_probe: None,
        }
    }

    /// Returns the datagrams to send back to `peer`.
    ///
    /// `signature` is what the client must sign with if this is a SYN.
    pub fn handle(
        &mut self,
        peer: SocketAddr,
        packet: &Packet,
        signature: [u8; 4],
    ) -> Vec<Vec<u8>> {
        if !self.limits.packets.allow(&peer.ip(), Instant::now()) {
            metrics::dropped("reason=\"rate_limit\"");
            return Vec::new();
        }
        let key = (peer, packet.source);
        if !matches!(packet.kind, TYPE_SYN | TYPE_CONNECT) && !self.connections.contains_key(&key) {
            self.follow(key, packet);
        }
        // Everything after the SYN is signed, which is all that stands between
        // this protocol and forged packets.
        if packet.kind != TYPE_SYN {
            let expected = match (packet.kind, self.connections.get(&key)) {
                (TYPE_CONNECT, _) => signature,
                (_, Some(connection)) => connection.signature,
                (_, None) => {
                    log_warn!("DROP packet from {}, which is not connected", who(peer));
                    metrics::dropped("reason=\"unknown_source\"");
                    return Vec::new();
                }
            };
            if packet.signature != expected {
                log_warn!("DROP wrongly signed packet from {}", who(peer));
                metrics::dropped("reason=\"bad_signature\"");
                return Vec::new();
            }
        }
        let label = self.service.label();
        if let Some(connection) = self.connections.get_mut(&key) {
            let pinged = connection.last_ping.filter(|_| {
                packet.kind == TYPE_PING
                    && packet.flags & FLAG_ACK != 0
                    && packet.sequence == connection.ping_sequence
            });
            if let Some(sent) = pinged {
                metrics::observe("splitsecpc_client_rtt_seconds", label, sent.elapsed());
            }
            connection.last_seen = Instant::now();
            connection.last_ping = None;
        }
        if packet.flags & FLAG_ACK != 0 {
            if packet.kind == TYPE_DATA {
                if let Some(connection) = self.connections.get_mut(&key) {
                    // A resent one could be acknowledging either copy.
                    let first = connection.unacked.remove(&packet.sequence);
                    if let Some(first) = first.filter(|u| u.tries == 0) {
                        let rtt = first.sent.elapsed();
                        metrics::observe("splitsecpc_client_rtt_seconds", label, rtt);
                    }
                }
            }
            return Vec::new();
        }
        match packet.kind {
            TYPE_SYN => {
                let reply = reply_to(packet, FLAG_ACK, [0; 4], signature.to_vec());
                vec![reply.encode()]
            }
            TYPE_CONNECT => self.connect(key, packet),
            TYPE_DATA => self.receive(key, packet),
            TYPE_DISCONNECT | TYPE_PING => {
                let Some(connection) = self.connections.get(&key) else {
                    return Vec::new();
                };
                let reply = reply_to(packet, FLAG_ACK, connection.client_signature, Vec::new());
                if packet.kind == TYPE_DISCONNECT {
                    log_info!("{:?}: {} disconnected", self.service, who(peer));
                    metrics::count("splitsecpc_connections_ended_total", "reason=\"closed\"");
                    self.drop_connection(key);
                }
                vec![reply.encode()]
            }
            _ => {
                log_warn!("TODO no reply for {packet:?}");
                Vec::new()
            }
        }
    }

    /// A player whose address changed (another network, a router that forgot
    /// them) goes on using their connection from the new one, and freezes if
    /// ignored. Only the connection's own signature moves it; whoever can read
    /// their traffic could learn that and take the connection over.
    fn follow(&mut self, key: (SocketAddr, u8), packet: &Packet) {
        if self.service != Service::Secure {
            return;
        }
        let mut same = self.connections.iter().filter(|&(&(_, port), c)| {
            port == key.1
                && c.session == packet.session
                && c.signature == packet.signature
                && c.pid.is_some_and(|pid| pid != GUEST_PID)
        });
        // Were there two, there would be no telling which this is.
        let (Some((&old, connection)), None) = (same.next(), same.next()) else {
            return;
        };
        let pid = connection.pid.expect("filtered on it");
        let connection = self.connections.remove(&old).expect("just found");
        self.connections.insert(key, connection);
        log_info!(
            "Secure: PID {pid} moved from {} to {}",
            who(old.0),
            who(key.0)
        );
        metrics::count("splitsecpc_connections_moved_total", "");
        self.lobbies().moved(pid, old.0, key.0);
    }

    fn report_gauges(&self) {
        let label = self.service.label();
        metrics::set("splitsecpc_connections", label, self.connections.len());
        if self.service == Service::Secure {
            let signed_in: HashSet<u32> = self
                .connections
                .values()
                .filter_map(|c| c.pid.filter(|&pid| pid != GUEST_PID))
                .collect();
            let lobbies = self.lobbies();
            lobbies.report_gauges();
            let (open, lobby_players, last_lobby) = lobbies.totals();
            let lobby_owners = lobbies.owners();
            let now = stats::Now {
                players: {
                    // Sorted, so that unchanged numbers are not written again.
                    let mut players: Vec<u32> = signed_in.into_iter().collect();
                    players.sort_unstable();
                    players
                },
                lobbies: open,
                lobby_players,
                modes: lobbies.mode_players(),
            };
            stats::now(now, last_lobby, &lobby_owners);
        }
    }

    fn lobbies(&self) -> std::sync::MutexGuard<'_, Matchmaking> {
        self.config.matchmaking.lock().expect("matchmaking lock")
    }

    /// The connections, to carry over a restart.
    pub fn save(&self) -> Vec<u8> {
        let mut w = Writer::default()
            .u32(self.calls)
            .u32(self.connections.len() as u32);
        for (&(peer, port), c) in &self.connections {
            w = w
                .string(&peer.to_string())
                .u8(port)
                .bytes(&c.client_signature)
                .u8(c.session)
                .u16(c.sequence)
                // PIDs are never 0.
                .u32(c.pid.unwrap_or(0))
                .buffer(&c.template.encode())
                .u16(c.ping_sequence)
                .bytes(&c.signature)
                .u16(c.expected)
                .u32(c.unacked.len() as u32);
            for (&sequence, unacked) in &c.unacked {
                w = w.u16(sequence).buffer(&unacked.datagram);
            }
        }
        let polls: Vec<_> = self
            .connections
            .iter()
            .filter_map(|(key, c)| Some((key, c.last_call.as_ref()?)))
            .filter(|(_, last)| {
                describe::is_poll(last.protocol, last.method) && last.at.elapsed() < OPEN_POLL
            })
            .collect();
        w = w.u32(polls.len() as u32);
        for (&(peer, port), last) in polls {
            w = w
                .string(&peer.to_string())
                .u8(port)
                .u8(last.protocol)
                .u32(last.method)
                .u32(last.call)
                .buffer(&last.parameters);
        }
        w.0
    }

    /// Reads what `save` wrote. `None` if it is damaged.
    pub fn restore(&mut self, data: &[u8]) -> Option<()> {
        let mut r = Reader(data);
        self.calls = r.u32()?;
        for _ in 0..r.u32()? {
            let peer = r.string()?.parse().ok()?;
            let port = r.u8()?;
            let client_signature = r.bytes(4)?.try_into().ok()?;
            let session = r.u8()?;
            let sequence = r.u16()?;
            let pid = Some(r.u32()?).filter(|&pid| pid != 0);
            let template = Packet::parse(r.buffer()?).ok()?;
            let ping_sequence = r.u16()?;
            let signature = r.bytes(4)?.try_into().ok()?;
            let expected = r.u16()?;
            let now = Instant::now();
            let mut unacked = HashMap::new();
            for _ in 0..r.u32()? {
                let number = r.u16()?;
                let datagram = r.buffer()?.to_vec();
                let entry = Unacked {
                    datagram,
                    sent: now,
                    tries: 1,
                };
                unacked.insert(number, entry);
            }
            let connection = Connection {
                signature,
                expected,
                resync: true,
                ahead: HashMap::new(),
                client_signature,
                session,
                sequence,
                pid,
                fragments: Vec::new(),
                replies: HashMap::new(),
                template,
                unacked,
                last_seen: now,
                last_ping: None,
                ping_sequence,
                last_call: None,
            };
            self.connections.insert((peer, port), connection);
        }
        // Added later, so a state saved without it is still read.
        for _ in 0..r.u32().unwrap_or(0) {
            let peer: SocketAddr = r.string()?.parse().ok()?;
            let port = r.u8()?;
            let call = LastCall {
                protocol: r.u8()?,
                method: r.u32()?,
                call: r.u32()?,
                parameters: r.buffer()?.to_vec(),
                at: Instant::now(),
                restored: true,
            };
            if let Some(connection) = self.connections.get_mut(&(peer, port)) {
                connection.last_call = Some(call);
            }
        }
        Some(())
    }

    /// Answers each poll a game must have sent while the server was down.
    /// The game numbers its calls one after another and resends a call for
    /// only 0.6 s; if that gets no answer, it waits for it for good and the
    /// screen freezes (verified 2026-12-08). A game whose last call before the
    /// restart was a poll is answered as if it had sent the next one. Returns
    /// how many were answered.
    pub fn answer_open_polls(&mut self) -> usize {
        let open: Vec<_> = self
            .connections
            .iter_mut()
            .filter_map(|(&key, connection)| {
                Some((key, connection.pid, connection.last_call.take()?))
            })
            .filter(|(_, _, last)| last.restored && describe::is_poll(last.protocol, last.method))
            .collect();
        let mut answered = 0;
        for (key, pid, last) in open {
            let request = Request {
                protocol: last.protocol,
                call: last.call.wrapping_add(1),
                method: last.method,
                parameters: last.parameters,
            };
            let Some(response) = self.call(key.0, pid, &request) else {
                continue;
            };
            let Some(connection) = self.connections.get_mut(&key) else {
                continue;
            };
            log_info!(
                "Answered call {} of PID {} ahead, the one after its last before the stop",
                request.call,
                pid.unwrap_or(0)
            );
            for datagram in connection.send(&response) {
                self.outbox.push((key.0, datagram));
            }
            answered += 1;
        }
        answered
    }

    fn drop_connection(&mut self, key: (SocketAddr, u8)) {
        let Some(pid) = self.connections.remove(&key).and_then(|c| c.pid) else {
            return;
        };
        self.lobbies().player_gone(pid);
        self.send_notices();
    }

    /// Ends the connections of players whose password was changed elsewhere,
    /// as if they had signed in again.
    fn sign_out_changed_passwords(&mut self) {
        let pids = std::mem::take(&mut *self.config.signed_out.lock().expect("sign-out lock"));
        let old: Vec<_> = self
            .connections
            .iter()
            .filter(|(_, c)| c.pid.is_some_and(|pid| pids.contains(&pid)))
            .map(|(&key, _)| key)
            .collect();
        for key in old {
            log_info!("A password changed: connection ended");
            metrics::count("splitsecpc_connections_ended_total", "reason=\"password\"");
            self.end_connection(key);
        }
    }

    /// Ends the connections of players whose lobby an operator closed, so
    /// their games leave it on their own.
    fn sign_out_closed_lobbies(&mut self) {
        let pids = std::mem::take(&mut *self.config.closed.lock().expect("closed lock"));
        if pids.is_empty() {
            return;
        }
        let old: Vec<_> = self
            .connections
            .iter()
            .filter(|(_, c)| c.pid.is_some_and(|pid| pids.contains(&pid)))
            .map(|(&key, _)| key)
            .collect();
        for key in old {
            log_info!("A lobby was closed: connection ended");
            metrics::count(
                "splitsecpc_connections_ended_total",
                "reason=\"lobby-closed\"",
            );
            self.end_connection(key);
        }
    }

    /// Drops a connection whose game may still be running, and tells it so.
    /// Only forgetting it leaves that game looking signed in.
    fn end_connection(&mut self, key: (SocketAddr, u8)) {
        if let Some(connection) = self.connections.get(&key) {
            let goodbye = Packet {
                kind: TYPE_DISCONNECT,
                sequence: connection.sequence.wrapping_add(1),
                session: connection.session,
                ..reply_to(
                    &connection.template,
                    FLAG_NEED_ACK,
                    connection.client_signature,
                    Vec::new(),
                )
            };
            self.outbox.push((key.0, goodbye.encode()));
        }
        self.drop_connection(key);
    }

    fn send_notices(&mut self) {
        // Delayed stand-in top-ups whose time has come (they
        // generate JOIN notices, flushed just below).
        self.lobbies().refresh_due_standins(Instant::now());
        // Hand a pre-hosted seat-warmer lobby to its real guest once it stayed.
        self.lobbies().tick_seat_warmer();
        let notices = self.lobbies().take_notices();
        // A peer's request that one of our players' games probe a station.
        let probes = self.lobbies().take_probes();
        for (pid, url) in probes {
            log_info!("Probe: a peer asks PID {pid} to probe one of its stations");
            let own = Writer::default().string(&url).0;
            self.call_client(pid, PROTOCOL_NAT, 2, &own);
        }
        if !self.config.notifications {
            return;
        }
        for notice in notices {
            log_info!("Notify: {notice:?}");
            let data = Writer::default()
                .u32(notice.source)
                .u32(notice.kind)
                .u32(notice.parameters[0])
                .u32(notice.parameters[1])
                .string(&notice.text);
            self.call_client(notice.to, PROTOCOL_NOTIFICATIONS, 1, &data.0);
            // A participant that joins a lobby normally fetches the other's
            // address itself, but the host of its own lobby does not (seen
            // 2026-12-12: a lone host never asked for the stand-in's, so the
            // stand-in stayed invisible). Ask this player to probe the
            // stand-in instead, as a guest's probe request does; fetching
            // its URL also opens the tunnel ports and wakes the stand-in.
            if notice.kind == NOTIFY_JOIN && self.lobbies().is_peer_standin(notice.source) {
                let url = self
                    .lobbies()
                    .stations_for(notice.to, notice.source)
                    .and_then(|urls| urls.into_iter().next());
                if let Some(url) = url {
                    self.pending_standin_probes
                        .push_back((notice.to, notice.source, url));
                }
            }
        }
        self.send_pending_standin_probes(Instant::now());
    }

    /// Sends queued stand-in NAT probe requests one at a time, spaced by
    /// `STANDIN_PROBE_GAP`: two requests sent together can leave the first
    /// stand-in unprobed (and behind a relay, without a working session).
    fn send_pending_standin_probes(&mut self, now: Instant) {
        if self
            .last_standin_probe
            .is_some_and(|last| now.saturating_duration_since(last) < STANDIN_PROBE_GAP)
        {
            return;
        }
        let Some((to, source, url)) = self.pending_standin_probes.pop_front() else {
            return;
        };
        self.last_standin_probe = Some(now);
        log_info!("Probe: asking PID {to} to probe the stand-in PID {source}");
        let own = Writer::default().string(&url).0;
        self.call_client(to, PROTOCOL_NAT, 2, &own);
    }

    /// Resends what was not acknowledged, pings silent clients and drops dead
    /// ones. Returns the datagrams to send.
    pub fn tick(&mut self, now: Instant) -> Vec<(SocketAddr, Vec<u8>)> {
        if self.service == Service::Secure {
            self.lobbies().apply_peer_events();
            self.send_notices();
            self.sign_out_changed_passwords();
            self.sign_out_closed_lobbies();
            if self.answer_polls_at.is_some_and(|at| now >= at) {
                self.answer_polls_at = None;
                let answered = self.answer_open_polls();
                if answered > 0 {
                    log_info!("Answered {answered} polls lost while the server was down");
                }
            }
        }
        let mut dead = Vec::new();
        for (&key, connection) in &mut self.connections {
            let idle = now.saturating_duration_since(connection.last_seen);
            let limit = match (self.service, connection.pid) {
                (Service::Authentication, _) => IDLE_DROP_AUTHENTICATION,
                (_, Some(pid))
                    if self
                        .config
                        .matchmaking
                        .lock()
                        .expect("matchmaking lock")
                        .in_game(pid) =>
                {
                    IDLE_DROP_IN_GAME
                }
                _ => IDLE_DROP,
            };
            let mut lost = false;
            for unacked in connection.unacked.values_mut() {
                if now.saturating_duration_since(unacked.sent) < RESEND_AFTER {
                    continue;
                }
                if unacked.tries >= RESEND_TRIES {
                    lost = true;
                    break;
                }
                unacked.tries += 1;
                unacked.sent = now;
                metrics::count("splitsecpc_retransmits_total", self.service.label());
                self.outbox.push((key.0, unacked.datagram.clone()));
            }
            if lost || idle > limit {
                log_warn!("{:?}: {} timed out", self.service, who(key.0));
                metrics::count("splitsecpc_connections_ended_total", "reason=\"timeout\"");
                dead.push(key);
                continue;
            }
            let ping_due = connection
                .last_ping
                .is_none_or(|at| now.saturating_duration_since(at) >= PING_AFTER);
            if self.service == Service::Secure && idle >= PING_AFTER && ping_due {
                connection.last_ping = Some(now);
                connection.ping_sequence = connection.ping_sequence.wrapping_add(1);
                let ping = Packet {
                    kind: TYPE_PING,
                    sequence: connection.ping_sequence,
                    session: connection.session,
                    ..reply_to(
                        &connection.template,
                        FLAG_NEED_ACK,
                        connection.client_signature,
                        Vec::new(),
                    )
                };
                self.outbox.push((key.0, ping.encode()));
            }
        }
        for key in dead {
            self.drop_connection(key);
        }
        self.take_outbox()
    }

    fn connect(&mut self, key: (SocketAddr, u8), packet: &Packet) -> Vec<Vec<u8>> {
        let Some((client_signature, payload)) = packet.body.split_first_chunk::<4>() else {
            return Vec::new();
        };
        let repeated = self
            .connections
            .get(&key)
            .is_some_and(|c| c.template == *packet);
        if !repeated {
            let ip = key.0.ip();
            let from_there = self.connections.keys().filter(|k| k.0.ip() == ip).count();
            // Several players of one household share an address.
            if self.connections.len() >= MAX_CONNECTIONS
                || from_there >= MAX_PER_ADDRESS
                || !self.limits.connects.allow(&ip, Instant::now())
            {
                log_warn!("{:?}: refused CONNECT from {}", self.service, who(key.0));
                metrics::dropped("reason=\"refused_connect\"");
                return Vec::new();
            }
        }
        let mut connection = Connection {
            signature: packet.signature,
            // CONNECT is 1.
            expected: packet.sequence.wrapping_add(1),
            resync: false,
            ahead: HashMap::new(),
            client_signature: *client_signature,
            session: packet.session,
            sequence: 0,
            pid: None,
            fragments: Vec::new(),
            replies: HashMap::new(),
            template: packet.clone(),
            unacked: HashMap::new(),
            last_seen: Instant::now(),
            last_ping: None,
            ping_sequence: 0,
            last_call: None,
        };
        let mut body = vec![0; 4];
        if self.service == Service::Secure {
            let Some((pid, response)) = self.check_ticket(payload) else {
                log_warn!("Secure: rejected CONNECT from {}", who(key.0));
                metrics::dropped("reason=\"refused_connect\"");
                return Vec::new();
            };
            log_info!("Secure: {} connected as PID {pid}", who(key.0));
            connection.pid = Some(pid);
            body.extend(response);
            // A player signing in again replaces their old connection.
            let old: Vec<_> = self
                .connections
                .iter()
                .filter(|&(&other, c)| other != key && c.pid == Some(pid) && pid != GUEST_PID)
                .map(|(&other, _)| other)
                .collect();
            for other in old {
                metrics::count("splitsecpc_connections_ended_total", "reason=\"replaced\"");
                self.end_connection(other);
            }
        }
        // A game that was closed without leaving connects again from the same
        // port. Its old session is over, lobby and all.
        if !repeated {
            if self.connections.contains_key(&key) {
                metrics::count("splitsecpc_connections_ended_total", "reason=\"replaced\"");
            }
            self.drop_connection(key);
        }
        self.connections.insert(key, connection);
        vec![reply_to(packet, FLAG_ACK, *client_signature, body).encode()]
    }

    /// Validates a secure CONNECT payload: the ticket we issued, then the PID,
    /// connection ID and a challenge sealed with the session key. Returns the
    /// PID and the payload of the answer.
    fn check_ticket(&self, payload: &[u8]) -> Option<(u32, Vec<u8>)> {
        // Whether the payload is wrapped like DATA is not known for this game.
        let parse = |data: &[u8]| {
            let mut reader = Reader(data);
            Some((reader.buffer()?.to_vec(), reader.buffer()?.to_vec()))
        };
        let (wrapped, (ticket, check)) = match parse(payload) {
            Some(buffers) => (false, buffers),
            None => (true, parse(&unpack(&payload_cipher(payload))?)?),
        };

        let ticket = crypto::open(&self.config.ticket_key, &ticket)?;
        let mut ticket = Reader(&ticket);
        let pid = ticket.u32()?;
        let session_key = ticket.bytes(16)?;
        if ticket.u32()? < unix_time() {
            return None;
        }

        let check = crypto::open(session_key, &check)?;
        let mut check = Reader(&check);
        if check.u32()? != pid {
            return None;
        }
        let _connection_id = check.u32()?;
        let challenge = check.u32()?;
        let response = Writer::default().u32(4).u32(challenge.wrapping_add(1)).0;
        Some((pid, if wrapped { pack(&response) } else { response }))
    }

    /// Hands DATA packets on in the order they were sent.
    fn receive(&mut self, key: (SocketAddr, u8), packet: &Packet) -> Vec<Vec<u8>> {
        let Some(connection) = self.connections.get_mut(&key) else {
            return Vec::new();
        };
        let behind = connection.expected.wrapping_sub(packet.sequence);
        let mut skipped = Vec::new();
        if std::mem::take(&mut connection.resync) && !(1..0x8000).contains(&behind) {
            // The packets sent while the server was down are acknowledged
            // too: the game keeps them in its send window, and with seven
            // more after one never acknowledged it stopped sending at all
            // (2026-12-08, both games, after a lost poll was answered).
            let gap = packet.sequence.wrapping_sub(connection.expected);
            if gap <= MAX_AHEAD {
                let signature = connection.client_signature;
                for missing in 0..gap {
                    let lost = Packet {
                        sequence: connection.expected.wrapping_add(missing),
                        ..packet.clone()
                    };
                    skipped.push(reply_to(&lost, FLAG_ACK, signature, vec![0]).encode());
                }
            }
            connection.expected = packet.sequence;
        }
        let mut replies = skipped;
        replies.extend(self.receive_in_order(key, packet));
        replies
    }

    fn receive_in_order(&mut self, key: (SocketAddr, u8), packet: &Packet) -> Vec<Vec<u8>> {
        let Some(connection) = self.connections.get_mut(&key) else {
            return Vec::new();
        };
        let ahead = packet.sequence.wrapping_sub(connection.expected);
        // Behind (a repeat) is dealt with by `data`.
        if ahead > 0 && ahead < 0x8000 {
            let Some(&fragment) = packet.body.first() else {
                return Vec::new();
            };
            if ahead > MAX_AHEAD {
                return Vec::new();
            }
            connection.ahead.insert(packet.sequence, packet.clone());
            let signature = connection.client_signature;
            return vec![reply_to(packet, FLAG_ACK, signature, vec![fragment]).encode()];
        }
        let in_order = ahead == 0;
        let mut replies = self.data(key, packet);
        if !in_order {
            return replies;
        }
        while let Some(connection) = self.connections.get_mut(&key) {
            connection.expected = connection.expected.wrapping_add(1);
            let Some(next) = connection.ahead.remove(&connection.expected) else {
                break;
            };
            replies.extend(self.data(key, &next));
        }
        replies
    }

    fn data(&mut self, key: (SocketAddr, u8), packet: &Packet) -> Vec<Vec<u8>> {
        let peer = key.0;
        let Some(connection) = self.connections.get_mut(&key) else {
            log_warn!("DROP DATA from {}, which is not connected", who(peer));
            return Vec::new();
        };
        let Some((&fragment, payload)) = packet.body.split_first() else {
            return Vec::new();
        };
        let ack = reply_to(
            packet,
            FLAG_ACK,
            connection.client_signature,
            vec![fragment],
        )
        .encode();
        if let Some(replies) = connection.replies.get(&packet.sequence) {
            return [vec![ack], replies.clone()].concat();
        }

        // Each fragment is wrapped on its own.
        let Some(part) = unpack(&payload_cipher(payload)) else {
            return vec![ack];
        };
        connection.fragments.extend(part);
        if connection.fragments.len() > MAX_MESSAGE {
            connection.fragments.clear();
            return Vec::new();
        }
        if fragment != 0 {
            connection.replies.insert(packet.sequence, Vec::new());
            return vec![ack];
        }
        let message = std::mem::take(&mut connection.fragments);
        let pid = connection.pid;
        let request = Request::parse(&message);
        if request.is_some() && !self.limits.calls.allow(&key, Instant::now()) {
            return vec![ack];
        }
        // One trace per call, with the database queries made while answering it.
        let mut span = request
            .as_ref()
            .filter(|r| !describe::is_poll(r.protocol, r.method) || trace::polls_traced())
            .map(|r| {
                let name = describe::call(r.protocol, r.method).unwrap_or("unknown call");
                trace::Span::root(name, trace::Kind::Server)
            });
        let response = match &request {
            Some(request)
                if self.service == Service::Secure
                    && request.protocol == PROTOCOL_NAT
                    && matches!(request.method, 1 | 3) =>
            {
                pid.and_then(|pid| self.probe(pid, &request.parameters))
                    .map(|()| request.success(&[]))
            }
            Some(request) => self.call(peer, pid, request),
            None => None,
        };
        // A call left unanswered freezes the game for good.
        let answered = response.is_some();
        let response =
            response.or_else(|| request.as_ref().map(|r| r.error(ERROR_NOT_IMPLEMENTED)));
        if let (Some(span), Some(r)) = (span.as_mut(), &request) {
            use trace::Value::{Bool, Int, Str};
            span.set("rpc.system", Str("quazal-rmc"));
            span.set("rpc.service", Str(self.service.name()));
            span.set("rpc.protocol_id", Int(i64::from(r.protocol)));
            span.set("rpc.method_id", Int(i64::from(r.method)));
            span.set("splitsecpc.answered", Bool(answered));
            span.set(
                "splitsecpc.signed_in",
                Bool(pid.is_some_and(|pid| pid != GUEST_PID)),
            );
            if let Some(code) = response.as_deref().and_then(error_code) {
                span.set("rpc.error_code", Int(i64::from(code)));
                span.set_error();
            } else if !answered {
                span.set_error();
            }
        }
        drop(span);
        match &request {
            Some(r) => {
                let from = match pid {
                    Some(pid) => format!("PID {pid}"),
                    None => who(peer),
                };
                let raw = if describe::is_secret(r.protocol, r.method) {
                    "(not logged)".into()
                } else {
                    hex(&r.parameters)
                };
                let numbers = format!(
                    "protocol {:#04x} method {} call {}",
                    r.protocol, r.method, r.call
                );
                if answered {
                    if let Some(mut line) = describe::line(r.protocol, r.method, &r.parameters) {
                        if let Some(code) = response.as_deref().and_then(error_code) {
                            line.push_str(&format!(" -- refused with {code:#x}"));
                        }
                        if describe::is_poll(r.protocol, r.method) {
                            log_debug!("{:?}: {from} {line}", self.service);
                        } else {
                            log_info!("{:?}: {from} {line}", self.service);
                        }
                    }
                    log_debug!("{:?}: {numbers} {raw}", self.service);
                } else {
                    log_warn!(
                        "{:?}: {from} {numbers} {raw} -- unknown call, answered with an error",
                        self.service
                    );
                    metrics::count("splitsecpc_unimplemented_calls_total", self.service.label());
                }
            }
            // A request has the high bit of its protocol ID set; without it,
            // this answers a call of ours.
            None if message.get(4).is_some_and(|p| p & 0x80 == 0) => {
                log_debug!("{:?}: answer to our call {}", self.service, hex(&message))
            }
            None => log_warn!("{:?}: TODO unknown message {}", self.service, hex(&message)),
        }

        self.send_notices();
        // The message may be the client's answer to a call of ours.
        let Some(connection) = self.connections.get_mut(&key) else {
            return vec![ack];
        };
        let replies: Vec<Vec<u8>> = response
            .into_iter()
            .flat_map(|response| connection.send(&response))
            .collect();
        connection.replies.insert(packet.sequence, replies.clone());
        if let Some(request) = request {
            connection.last_call = Some(LastCall {
                protocol: request.protocol,
                method: request.method,
                call: request.call,
                parameters: request.parameters,
                at: Instant::now(),
                restored: false,
            });
        }
        [vec![ack], replies].concat()
    }

    fn call(&mut self, peer: SocketAddr, pid: Option<u32>, request: &Request) -> Option<Vec<u8>> {
        let mut parameters = Reader(&request.parameters);
        let guest_may = matches!(
            (request.protocol, request.method),
            (PROTOCOL_SECURE, 1 | 4) | (PROTOCOL_ACCOUNTS, 1)
        );
        if self.service == Service::Secure && pid == Some(GUEST_PID) && !guest_may {
            return Some(request.error(ERROR_ACCESS_DENIED));
        }
        match (self.service, request.protocol, request.method) {
            // Login and LoginEx, whose extra data is not used
            (Service::Authentication, PROTOCOL_AUTHENTICATION, 1 | 2) => {
                let name = parameters.string()?;
                let now = Instant::now();
                let by_name = (name.to_lowercase(), peer.ip());
                if !self.limits.logins.allow(&peer.ip(), now)
                    || !self.limits.names.allow(&by_name, now)
                {
                    log_warn!("Login: too many attempts from {}", who(peer.ip()));
                    metrics::count("splitsecpc_logins_total", "result=\"rate_limited\"");
                    return Some(request.error(ERROR_ACCESS_DENIED));
                }
                let found = if name == GUEST_NAME && self.config.open_registration {
                    let key = crypto::derive_key(GUEST_PASSWORD, GUEST_PID);
                    Ok(Some(Account {
                        pid: GUEST_PID,
                        key,
                    }))
                } else {
                    self.config.accounts.by_name(&name)
                };
                let account = match found {
                    Ok(Some(account)) => account,
                    Ok(None) => {
                        log_info!("Login: no account named {name:?}");
                        metrics::count("splitsecpc_logins_total", "result=\"unknown_name\"");
                        // A normal answer holding the error: only then does
                        // the game offer to create the account.
                        let data = Writer::default()
                            .u32(ERROR_INVALID_USERNAME)
                            .u32(0)
                            .buffer(&[])
                            .string("prudp:/")
                            .u32(0)
                            .string("")
                            .string("");
                        return Some(request.success(&data.0));
                    }
                    Err(error) => {
                        log_error!("Login: account lookup failed: {error}");
                        metrics::count("splitsecpc_logins_total", "result=\"error\"");
                        return None;
                    }
                };
                log_info!("Login: {name:?} is PID {}", account.pid);
                metrics::count("splitsecpc_logins_total", "result=\"ok\"");
                if account.pid != GUEST_PID {
                    stats::sign_in(account.pid);
                }
                self.lobbies().set_name(account.pid, name);
                let ticket = self.ticket(account);
                let url = format!(
                    "prudps:/address={};port={};CID=1;PID={SERVER_PID};sid=1;stream=3;type=2",
                    self.config.secure_address, self.config.secure_port
                );
                let data = Writer::default()
                    .u32(RESULT_OK)
                    .u32(account.pid)
                    .buffer(&ticket)
                    // RVConnectionData: regular URL, no special protocols
                    .string(&url)
                    .u32(0)
                    .string("")
                    // Server build name
                    .string("");
                Some(request.success(&data.0))
            }
            // RequestTicket
            (Service::Authentication, PROTOCOL_AUTHENTICATION, 3) => {
                let wanted = parameters.u32()?;
                if wanted == GUEST_PID && self.config.open_registration {
                    let key = crypto::derive_key(GUEST_PASSWORD, GUEST_PID);
                    let ticket = self.ticket(Account {
                        pid: GUEST_PID,
                        key,
                    });
                    let data = Writer::default().u32(RESULT_OK).buffer(&ticket);
                    return Some(request.success(&data.0));
                }
                let account = match self.config.accounts.by_pid(wanted) {
                    Ok(account) => account?,
                    Err(error) => {
                        log_error!("RequestTicket: account lookup failed: {error}");
                        return None;
                    }
                };
                let ticket = self.ticket(account);
                let data = Writer::default().u32(RESULT_OK).buffer(&ticket);
                Some(request.success(&data.0))
            }
            // Register and RegisterEx, whose extra data is not used
            (Service::Secure, PROTOCOL_SECURE, 1 | 4) => {
                let pid = pid?;
                let count = parameters.u32()?;
                let urls = (0..count.min(16))
                    .map(|_| parameters.string())
                    .collect::<Option<Vec<_>>>()?;
                log_info!("Register: PID {pid} has {} addresses", urls.len());
                let url = format!(
                    "prudp:/address={};port={};sid=15;type=3",
                    peer.ip(),
                    peer.port()
                );
                // Others are told the game's own addresses, then the one we see.
                // Ours is useless to them if it is loopback, and may be a
                // relay's rather than the game's.
                let mut stations = urls;
                let mut url = url;
                // A guest is not a player others could reach.
                if pid != GUEST_PID {
                    let tunnelled = self.lobbies().bind_tunnel(pid, peer.ip(), &stations);
                    match tunnelled {
                        // The only address anybody is told is the virtual one.
                        Some(virtual_url) => {
                            url = virtual_url;
                            stations = vec![url.clone()];
                        }
                        None if !peer.ip().is_loopback() => stations.push(url.clone()),
                        None => {}
                    }
                    self.lobbies().register_stations(pid, stations);
                    self.lobbies().signed_in_from(pid, peer);
                }
                let data = Writer::default().u32(RESULT_OK).u32(pid).string(&url);
                Some(request.success(&data.0))
            }
            // RequestConnectionData and RequestURLs, about another player
            (Service::Secure, PROTOCOL_SECURE, method @ (2 | 3)) => {
                let _connection_id = parameters.u32()?;
                let target = parameters.u32()?;
                let urls = self.lobbies().stations_for(pid?, target);
                let found = u8::from(urls.is_some());
                let urls = urls.unwrap_or_default();
                let data = urls.iter().fold(
                    Writer::default().u8(found).u32(urls.len() as u32),
                    |w, url| {
                        let w = w.string(url);
                        // The connection ID is the PID here.
                        if method == 2 {
                            w.u32(target)
                        } else {
                            w
                        }
                    },
                );
                Some(request.success(&data.0))
            }
            // CreateAccount(name, key, groups, email), asked by a guest
            (Service::Secure, PROTOCOL_ACCOUNTS, 1) => {
                let name = parameters.string()?;
                let hash = parse_hash(&parameters.string()?);
                if pid != Some(GUEST_PID) || !self.config.open_registration {
                    return Some(request.error(ERROR_ACCESS_DENIED));
                }
                let result = match hash {
                    Some(hash) if accounts::valid_name(&name) => {
                        let now = Instant::now();
                        if !self.limits.creations.allow(&peer.ip(), now)
                            || !self.limits.all_creations.allow(&(), now)
                        {
                            ERROR_ACCESS_DENIED
                        } else {
                            match self.config.accounts.create(&name, hash) {
                                Ok(true) => {
                                    log_info!("CreateAccount: {name:?}");
                                    metrics::count(
                                        "splitsecpc_account_creations_total",
                                        "result=\"ok\"",
                                    );
                                    RESULT_OK
                                }
                                Ok(false) => {
                                    metrics::count(
                                        "splitsecpc_account_creations_total",
                                        "result=\"refused\"",
                                    );
                                    ERROR_USERNAME_EXISTS
                                }
                                Err(error) => {
                                    log_error!("CreateAccount failed: {error}");
                                    metrics::count(
                                        "splitsecpc_account_creations_total",
                                        "result=\"error\"",
                                    );
                                    return None;
                                }
                            }
                        }
                    }
                    _ => ERROR_INVALID_USERNAME,
                };
                Some(request.success(&Writer::default().u32(result).0))
            }
            // ChangePassword(new key), only while the game manages its accounts
            (Service::Secure, PROTOCOL_ACCOUNTS, 4) => {
                let hash = parse_hash(&parameters.string()?);
                let changed = match hash.filter(|_| self.config.open_registration) {
                    Some(hash) => self.config.accounts.set_hash(pid?, hash).ok()?,
                    None => false,
                };
                Some(request.success(&[u8::from(changed)]))
            }
            // GetPID(name), asked when a friend is selected. The meaning is
            // assumed from Quazal's protocol; 0 for nobody.
            (Service::Secure, PROTOCOL_AUTHENTICATION, 4) => {
                let name = parameters.string()?;
                let mut found = if self.lobbies().standin_friend_enabled()
                    && name.eq_ignore_ascii_case(VIRTUAL_STANDIN_NAME)
                {
                    VIRTUAL_STANDIN_PID
                } else if let Some(pid) = self.lobbies().standin_pid_by_name(&name) {
                    pid
                } else {
                    let found = self.config.accounts.by_name(&name).ok()?;
                    found.map_or(0, |account| account.pid)
                };
                if pid.is_some_and(|pid| self.lobbies().hidden_by(pid, found)) {
                    found = 0;
                }
                Some(request.success(&Writer::default().u32(found).0))
            }
            // GetStatus(PID), asked before adding a friend by name: an error
            // reads as "player is offline". The name and layout are Quazal's,
            // the wording is assumed.
            (Service::Secure, PROTOCOL_ACCOUNTS, 18) => {
                let other = parameters.u32()?;
                let online = (other == VIRTUAL_STANDIN_PID
                    && self.lobbies().standin_friend_enabled())
                    || self.lobbies().stations_of(other).is_some();
                let status = if online { "Online" } else { "Offline" };
                Some(request.success(&Writer::default().string(status).0))
            }
            // Everybody is a friend unless removed, which blocks. From the
            // friends list: ClearRelationship(PID) removes (seen from the
            // game), AddFriend(PID, ..) and AddFriendByName(name, ..) bring
            // back (the latter assumed). The virtual Stand-in friend is
            // never written to the database and stays listed: removing it
            // dismisses one stand-in from a private lobby the player hosts.
            // Fake stations are never listed as friends; AddFriend on a
            // stand-in player row (its Player Options prompt now reads "Add
            // to Friends") or RemoveFriend on one ejects that exact stand-in
            // from a private lobby the caller hosts, and never writes a block.
            (Service::Secure, PROTOCOL_FRIENDS, method @ (1 | 2 | 7)) => {
                let pid = pid?;
                let other = if method == 2 {
                    let name = parameters.string()?;
                    if self.lobbies().standin_friend_enabled()
                        && name.eq_ignore_ascii_case(VIRTUAL_STANDIN_NAME)
                    {
                        Some(VIRTUAL_STANDIN_PID)
                    } else if let Some(pid) = self.lobbies().standin_pid_by_name(&name) {
                        Some(pid)
                    } else {
                        let found = self.config.accounts.by_name(&name).ok()?;
                        found.map(|account| account.pid)
                    }
                } else {
                    let other = parameters.u32()?;
                    if other == VIRTUAL_STANDIN_PID {
                        self.lobbies()
                            .standin_friend_enabled()
                            .then_some(VIRTUAL_STANDIN_PID)
                    } else if self.lobbies().is_standin_pid(other) {
                        Some(other)
                    } else {
                        let found = self.config.accounts.by_pid(other).ok()?;
                        found.map(|account| account.pid)
                    }
                };
                if let Some(other) = other.filter(|&other| other != pid) {
                    let blocked = method == 7;
                    if other == VIRTUAL_STANDIN_PID {
                        if blocked {
                            self.lobbies().remove_virtual_friend(pid);
                            log_info!(
                                "Friends: PID {pid} removed the virtual Stand-in friend; kept listed"
                            );
                        } else {
                            log_info!("Friends: PID {pid} added the virtual Stand-in friend (always listed)");
                        }
                    } else if self.lobbies().is_standin_pid(other) {
                        let dismissed = self.lobbies().dismiss_standin(pid, other);
                        log_info!(
                            "Friends: PID {pid} {} fake station PID {other}: {}",
                            if blocked { "removed" } else { "added" },
                            if dismissed {
                                "dismissed from hosted private lobby"
                            } else {
                                "ignored (not host or not in hosted private lobby)"
                            }
                        );
                    } else if let Err(error) = self.config.accounts.set_block(pid, other, blocked) {
                        log_error!("Friends: storing the block failed: {error}");
                    } else {
                        let verb = if blocked { "blocked" } else { "unblocked" };
                        log_info!("Friends: PID {pid} {verb} PID {other}");
                        self.lobbies().set_block(pid, other, blocked);
                    }
                }
                // Answered with an error although it worked: the game takes that
                // in its stride, while a success reply to AddFriend froze it.
                Some(request.error(ERROR_NOT_IMPLEMENTED))
            }
            // AcceptFriendship: the method number is inferred from the older
            // Quazal numbering, where the detailed list is 10 as here.
            (Service::Secure, PROTOCOL_FRIENDS, 3) => {
                let other = parameters.u32()?;
                let accepted = self.lobbies().accept_friend(pid?, other);
                Some(request.success(&[u8::from(accepted)]))
            }
            // GetDetailedList: relationship type, then whether it is reversed.
            (Service::Secure, PROTOCOL_FRIENDS, 10) => {
                let relationship = parameters.u8()?;
                let friends = self.lobbies().friends_of(pid?, relationship);
                Some(request.success(&friends))
            }
            (Service::Secure, PROTOCOL_MATCHMAKING, method) => {
                let answer = self.lobbies().call(pid?, method, &request.parameters)?;
                Some(match answer {
                    Ok(data) => request.success(&data),
                    Err(code) => request.error(code),
                })
            }
            _ => None,
        }
    }

    /// Queues a call of our own on a player's secure connection. The answer
    /// is ignored.
    fn call_client(&mut self, pid: u32, protocol: u8, method: u32, parameters: &[u8]) {
        for (&(peer, _), connection) in &mut self.connections {
            if connection.pid != Some(pid) {
                continue;
            }
            self.calls += 1;
            let message = Request {
                protocol,
                call: self.calls,
                method,
                parameters: parameters.to_vec(),
            }
            .encode();
            for datagram in connection.send(&message) {
                self.outbox.push((peer, datagram));
            }
        }
    }

    /// Datagrams for other peers than the one just handled.
    pub fn take_outbox(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        std::mem::take(&mut self.outbox)
    }

    /// NATTraversal RequestProbeInitiation: have each target station probe the
    /// caller, with InitiateProbe.
    fn probe(&mut self, pid: u32, parameters: &[u8]) -> Option<()> {
        let mut reader = Reader(parameters);
        let count = reader.u32()?.min(16);
        let targets: Vec<String> = (0..count).map(|_| reader.string()).collect::<Option<_>>()?;
        let pairs = self.lobbies().probe(pid, &targets)?;
        let others: Vec<u32> = pairs.iter().map(|&(other, _)| other).collect();
        log_info!("Probe: asking PIDs {others:?} to probe PID {pid}");
        for (other, own) in pairs {
            let own = Writer::default().string(&own).0;
            self.call_client(other, PROTOCOL_NAT, 2, &own);
        }
        Some(())
    }

    /// A Kerberos ticket that only someone knowing the password can open.
    fn ticket(&self, Account { pid, key }: Account) -> Vec<u8> {
        let session_key: [u8; 16] = crypto::random();
        let expiry = unix_time() + TICKET_LIFETIME.as_secs() as u32;
        let internal = Writer::default().u32(pid).bytes(&session_key).u32(expiry);
        let internal = crypto::seal(&self.config.ticket_key, &internal.0);
        let ticket = Writer::default()
            .bytes(&session_key)
            .u32(SERVER_PID)
            .buffer(&internal);
        crypto::seal(&key, &ticket.0)
    }
}

/// Serves until asked to stop, then hands the server back.
pub(crate) fn serve(
    socket: UdpSocket,
    mut server: Server,
    stop: &AtomicBool,
) -> io::Result<Server> {
    let service = server.service;
    log_info!("LSTN {} {service:?}", socket.local_addr()?);
    // Log lines carry seconds since start; this ties them to a clock, to set
    // them against a game's own logs.
    let unix = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    log_debug!("LSTN at unix time {:.3}", unix.as_secs_f64());
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secret: [u8; 16] = crypto::random();
    // What the race tunnel answers an overlay, for `hello.rs`.
    let answered: &[[u8; 5]] = if switched_on("SPLITSECPC_MAP_FEED") {
        &[*b"SSMP\x01", *b"SSAI\x01"]
    } else {
        &[]
    };
    let mut buffer = [0; 65535];
    // Wake up for resends and timeouts even when nothing arrives.
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut ticked = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(server);
        }
        if ticked.elapsed() >= Duration::from_millis(500) {
            ticked = Instant::now();
            let datagrams = server.tick(ticked);
            server.report_gauges();
            for (peer, datagram) in datagrams {
                let result = socket.send_to(&datagram, peer);
                metrics::sent(service.path(), &result);
                if let Err(error) = result {
                    log_warn!("Send to {} failed: {error}", who(peer));
                }
            }
        }
        let (length, peer) = match socket.recv_from(&mut buffer) {
            Ok(received) => received,
            Err(error)
                if is_transient(&error)
                    || matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        let data = &buffer[..length];
        metrics::received(service.path(), length);
        let _timer = metrics::Timer::start("splitsecpc_request_seconds", service.label());
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(started)
            .as_secs_f32();
        log_debug!(
            "RECV <<< {at:.1}s {service:?} {peer} {} ({length} bytes)",
            hex(data)
        );
        // An overlay asking what this server answers (`hello.rs`).
        if let Some(reply) = crate::hello::reply(data, answered) {
            let result = socket.send_to(&reply, peer);
            metrics::sent(service.path(), &result);
            continue;
        }
        let packet = match Packet::parse(data) {
            Ok(packet) => packet,
            Err(error) => {
                log_warn!("DROP {error:?}");
                metrics::dropped(match error {
                    ParseError::BadChecksum { .. } => "reason=\"bad_checksum\"",
                    ParseError::TooShort => "reason=\"malformed\"",
                });
                continue;
            }
        };
        // Per address, so that a SYN needs no state.
        let signature = crypto::seal(&secret, peer.to_string().as_bytes());
        let signature = *signature.last_chunk().expect("longer than 4 bytes");
        let mut outgoing: Vec<_> = server
            .handle(peer, &packet, signature)
            .into_iter()
            .map(|response| (peer, response))
            .collect();
        outgoing.extend(server.take_outbox());
        for (peer, response) in outgoing {
            let result = socket.send_to(&response, peer);
            metrics::sent(service.path(), &result);
            match result {
                Ok(_) => log_debug!("SEND >>> {at:.1}s {service:?} {peer} {}", hex(&response)),
                Err(error) => log_warn!("Send to {} failed: {error}", who(peer)),
            }
        }
    }
}

pub fn switched_on(variable: &str) -> bool {
    std::env::var(variable).is_ok_and(|value| value == "1")
}

/// How many players the race tunnel can carry at once: one port for each other
/// player in a full eight-player lobby, so seven per player. The deployment
/// says how many ports it exposes; zero when it does not.
fn race_capacity(peering: bool) -> usize {
    // With peering each counted player also holds one uplink port for their
    // shadows, so the worst case is eight ports a player.
    let ports_per_player: usize = if peering { 8 } else { 7 };
    std::env::var("SPLITSECPC_RACE_PORTS")
        .ok()
        .and_then(|ports| ports.parse::<usize>().ok())
        .map_or(0, |ports| ports / ports_per_player)
}

/// The port Back on Air's patch tunnels through.
pub fn serve_tunnel(
    socket: UdpSocket,
    stop: &AtomicBool,
    tunnel_only: bool,
    together: &crate::tunnel::Together,
) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut tunnel = Tunnel::default();
    tunnel.tunnel_only = tunnel_only;
    let mut buffer = [0; 2048];
    while !stop.load(Ordering::Relaxed) {
        let received = socket.recv_from(&mut buffer);
        metrics::set(
            "splitsecpc_patched_tunnel_registrations",
            "",
            tunnel.registered(),
        );
        let (length, from) = match received {
            Ok(received) => received,
            Err(error) if is_quiet(&error) => continue,
            Err(error) => return Err(error),
        };
        metrics::received(metrics::PATCHED_TUNNEL, length);
        let started = Instant::now();
        let reply = tunnel.datagram(&buffer[..length], from, Instant::now(), together);
        if let Some((to, datagram)) = reply {
            let result = socket.send_to(&datagram, to);
            metrics::sent(metrics::PATCHED_TUNNEL, &result);
            metrics::observe(
                "splitsecpc_tunnel_forward_seconds",
                metrics::PATCHED_TUNNEL,
                started.elapsed(),
            );
            if let Err(error) = result {
                log_warn!("Tunnel: sending to {} failed: {error}", who(to));
            }
        }
    }
    Ok(())
}

/// Nothing to receive, or nothing worth stopping for.
fn is_quiet(error: &io::Error) -> bool {
    let waiting = [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut];
    is_transient(error) || waiting.contains(&error.kind())
}

/// `SPLITSECPC_RACE_TUNNEL`: the IPv4 address players send race traffic to.
pub fn race_tunnel_ip() -> io::Result<Option<std::net::Ipv4Addr>> {
    let Ok(ip) = std::env::var("SPLITSECPC_RACE_TUNNEL") else {
        return Ok(None);
    };
    ip.parse().map(Some).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "SPLITSECPC_RACE_TUNNEL must be an IPv4 address",
        )
    })
}

/// `SPLITSECPC_TUNNELS_TOKEN`, shared by the lobby and the tunnels process.
pub fn tunnels_token() -> io::Result<String> {
    std::env::var("SPLITSECPC_TUNNELS_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "SPLITSECPC_TUNNELS_TOKEN is needed with a tunnels process",
            )
        })
}

/// The optional pre-hosted public "seat warmer" lobbies
/// (`SPLITSECPC_SEAT_WARMER=1`), one per game mode by default (race,
/// elimination, survival), with track/difficulty/grace settings.
fn seat_warmer_configs() -> Vec<crate::matchmaking::SeatWarmerSettings> {
    if !switched_on("SPLITSECPC_SEAT_WARMER") {
        return Vec::new();
    }
    let mode = std::env::var("SPLITSECPC_SEAT_WARMER_MODE")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase());
    let modes: Vec<u8> = match mode.as_deref() {
        None | Some("") | Some("all") => vec![0, 3, 7],
        Some("race") | Some("0") => vec![0],
        Some("elimination") | Some("3") => vec![3],
        Some("survival") | Some("7") => vec![7],
        Some(other) => {
            log_warn!("SPLITSECPC_SEAT_WARMER_MODE={other:?} is not race/elimination/survival/all; using race");
            vec![0]
        }
    };
    let track_value = std::env::var("SPLITSECPC_SEAT_WARMER_TRACK")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let difficulty = std::env::var("SPLITSECPC_SEAT_WARMER_DIFFICULTY")
        .ok()
        .and_then(|value| value.trim().parse::<u8>().ok())
        .filter(|difficulty| *difficulty <= 2)
        .unwrap_or(1);
    let grace = std::env::var("SPLITSECPC_SEAT_WARMER_GRACE_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(4));
    let mut configs = Vec::with_capacity(modes.len());
    for &mode in &modes {
        let track = match track_value.as_deref() {
            Some(value) => value
                .parse::<u8>()
                .ok()
                .filter(|track| {
                    if mode == 7 {
                        (11..=14).contains(track)
                    } else {
                        *track <= 10
                    }
                })
                .or_else(|| {
                    log_warn!("SPLITSECPC_SEAT_WARMER_TRACK={value:?} is not a valid track for mode {mode}; choosing automatically");
                    None
                }),
            // Unset: pick the mode track with the fewest folded road-map
            // matches, re-checked on idle lobbies so it follows arriving data.
            None => None,
        };
        log_info!(
            "Seat warmer: pre-hosted public lobby enabled for mode {mode} (track {}, difficulty {difficulty}, grace {} s)",
            track.map_or_else(|| "auto (least road-map data per mode; rotates on change)".to_string(), |track| track.to_string()),
            grace.as_secs()
        );
        configs.push(crate::matchmaking::SeatWarmerSettings {
            mode,
            track,
            difficulty,
            grace,
        });
    }
    configs
}

/// Runs the authentication server on `listen` and the secure server one port up.
pub fn run(listen: &str, database: &str, public_address: &str) -> io::Result<()> {
    let accounts = Arc::new(Database::connect(database).map_err(io::Error::other)?);
    let authentication = UdpSocket::bind(listen)?;
    let mut address = authentication.local_addr()?;
    crate::health::set_target(address);
    address.set_port(
        address
            .port()
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no port above 65535"))?,
    );
    let secure = UdpSocket::bind(address)?;
    if let Ok(listen) = std::env::var("SPLITSECPC_METRICS") {
        let address = metrics::serve(listen.as_str())?;
        log_info!("Metrics on http://{address}/metrics");
    }
    let mut matchmaking = Matchmaking::default();
    matchmaking.accounts = Some(Arc::clone(&accounts) as Arc<dyn Accounts>);
    let mut notifications = switched_on("SPLITSECPC_NOTIFICATIONS");
    // With SPLITSECPC_STANDIN_PEER the stand-in is a real station: it gets a
    // dedicated account (so its PID fits the probe packets' 16-bit field)
    // and the race tunnel answers its ports itself. Without it the stand-in
    // is the older lobby-only listing pointed at the host.
    let standin_peer = switched_on("SPLITSECPC_STANDIN_PEER");
    // Stand-ins enable with SPLITSECPC_STANDIN=1 (or SPLITSECPC_STANDIN_PEER=1
    // alone) and always take their display names from the fixed AI driver
    // table, one surname per station.
    let standin_enabled = switched_on("SPLITSECPC_STANDIN") || standin_peer;
    // A server with stand-in stations keeps its peering observer online even
    // with no real player of its own, so the stand-ins can join the peers'
    // public lobbies.
    let hosting = standin_enabled;
    // SPLITSECPC_MAX_STANDIN_COUNT caps how many stand-in stations may
    // exist on the server in total; unset is unlimited.
    let standin_limit = || {
        std::env::var("SPLITSECPC_MAX_STANDIN_COUNT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .map(|count| count.max(1))
    };
    let log_standin_pool = |limit: Option<usize>, how: &str| match limit {
        Some(limit) => {
            log_info!("Public lobby stand-in pool: up to {limit} peer station(s), {how}")
        }
        None => log_info!("Public lobby stand-in pool: unlimited peer stations, {how}"),
    };
    if standin_enabled {
        if standin_peer {
            let limit = standin_limit();
            matchmaking.set_standin_pool(limit);
            log_standin_pool(limit, "names from the AI driver table");
        } else {
            matchmaking.set_standin();
            log_info!(
                "Public lobby stand-in, with join notifications on (names from the AI driver table)"
            );
        }
        // The game only learns about the stand-in from its join notification;
        // without notifications the host still sees one player and its launch
        // is refused.
        notifications = true;
    }
    // With SPLITSECPC_TUNNELS, both tunnels run in their own process
    // (`splitsecpclive tunnels`), so that races outlive a restart of this one.
    let remote = std::env::var("SPLITSECPC_TUNNELS")
        .ok()
        .filter(|address| !address.is_empty());
    // Where the API's live polls read their batches from: this process's
    // hub, or the tunnels process over its control connection.
    let mut live_source: Arc<dyn crate::live::LiveSource> =
        Arc::new(crate::live::LiveHub::default());
    if let Some(ip) = race_tunnel_ip()? {
        match &remote {
            Some(address) => {
                let token = tunnels_token()?;
                log_info!("Race tunnel on {ip}, in the tunnels process at {address}");
                let tunnels = RemoteTunnels::new(address.clone(), token.clone(), ip);
                live_source = Arc::new(crate::tunnelcontrol::LiveClient::new(
                    address.clone(),
                    token,
                ));
                matchmaking.race_tunnel = Some(Box::new(tunnels));
            }
            None => {
                log_info!("Race tunnel on {ip}, from port {}", race_tunnel_port());
                let mut tunnel = RaceTunnel::new(ip, race_tunnel_port());
                tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
                // Stand-in stations are allocated lazily by matchmaking
                // (which enables them on the tunnel as they are created).
                live_source = tunnel.live_hub();
                matchmaking.race_tunnel = Some(Box::new(tunnel));
            }
        }
    }
    if switched_on("SPLITSECPC_STANDIN_INVITES") {
        matchmaking.set_standin_invites(true);
        if matchmaking.standin_friend_enabled() {
            log_info!(
                "Virtual friend: Stand-in (PID {VIRTUAL_STANDIN_PID}) accepts private-lobby invites"
            );
        } else {
            log_warn!(
                "SPLITSECPC_STANDIN_INVITES=1 needs SPLITSECPC_STANDIN_PEER=1 and a race tunnel; the virtual friend is off"
            );
        }
    }
    // Peering needs the race tunnel (a peer's race traffic is carried by it,
    // which is how those matches are recorded) and join notices.
    let mut peering = false;
    if let Some(peers) = peer::PeerConfig::from_env() {
        if matchmaking.race_tunnel.is_none() {
            log_warn!("SPLITSECPC_PEERS needs SPLITSECPC_RACE_TUNNEL; peering is off");
        } else {
            log_info!("Peering with {} server(s)", peers.peers.len());
            if let Some(allowlist) = &peers.allowlist {
                log_info!(
                    "Peering allowlist: {allowlist} (only these accounts or lobbies holding them take part)"
                );
            }
            notifications = true;
            peering = true;
            let handle = peer::start_with_stats(
                peers,
                Some(Arc::clone(&accounts) as Arc<dyn Accounts>),
                hosting,
                Arc::new(std::sync::Mutex::new(Vec::new())),
            );
            matchmaking.set_peer_stats(Arc::clone(&handle.stats));
            matchmaking.set_peering(handle);
        }
    }
    matchmaking.blocks = accounts
        .blocks()
        .map_err(io::Error::other)?
        .into_iter()
        .collect();
    let saved = accounts.take_state().map_err(io::Error::other)?;
    // The ticket key stays the same, so that tickets survive a restart too.
    let saved = saved.as_deref().and_then(SavedState::read);
    let ticket_key = saved.as_ref().map_or_else(crypto::random, |s| s.ticket_key);
    let race_tunnel = matchmaking.race_tunnel.is_some();
    let stop = Arc::new(AtomicBool::new(false));
    let config = Arc::new(Config {
        accounts: Arc::clone(&accounts) as Arc<dyn Accounts>,
        secure_address: public_address.to_string(),
        secure_port: address.port(),
        ticket_key,
        matchmaking: Mutex::new(matchmaking),
        signed_out: Mutex::default(),
        closed: Mutex::default(),
        notifications,
        open_registration: switched_on("SPLITSECPC_OPEN_REGISTRATION"),
        capacity: race_capacity(peering),
        stop: Arc::clone(&stop),
    });
    if config.capacity > 0 {
        log_info!("Race tunnel capacity: {} players", config.capacity);
    }
    if let Ok(listen) = std::env::var("SPLITSECPC_API") {
        match std::env::var("SPLITSECPC_API_TOKEN") {
            Ok(token) if !token.is_empty() => {
                let state = api::State {
                    database: Arc::clone(&accounts),
                    config: Arc::clone(&config),
                    live: Arc::clone(&live_source),
                };
                let address = api::serve(listen.as_str(), token, state)?;
                log_info!("API on http://{address}");
            }
            _ => log_warn!("SPLITSECPC_API is set without SPLITSECPC_API_TOKEN; the API is off"),
        }
    }
    let (watched, url) = (Arc::clone(&config), database.to_string());
    thread::spawn(move || loop {
        let result = accounts::watch_passwords(&url, |pid| {
            watched.signed_out.lock().expect("sign-out lock").push(pid);
        });
        if let Err(error) = result {
            log_warn!("No longer watching the database for password changes: {error}");
        }
        // Only reached when the connection failed: wait before trying again.
        thread::sleep(Duration::from_secs(5));
    });
    let mut secure_server = Server::new(Service::Secure, Arc::clone(&config));
    if let Some(state) = saved {
        let lobbies = secure_server.lobbies().restore(&state.matchmaking);
        let restored = lobbies.and_then(|()| secure_server.restore(&state.connections));
        match restored {
            Some(()) => {
                log_info!(
                    "Restored {} connections (race tunnel: {race_tunnel})",
                    secure_server.connections.len()
                );
                // The connections are the record of who is signed in: tell
                // the race tunnel again, whatever its own saved part held.
                let signed_in: Vec<(u32, SocketAddr)> = secure_server
                    .connections
                    .iter()
                    .filter_map(|(&(peer, _), c)| Some((c.pid?, peer)))
                    .filter(|&(pid, _)| pid != GUEST_PID)
                    .collect();
                for (pid, peer) in signed_in {
                    secure_server.lobbies().signed_in_from(pid, peer);
                }
                // Only games still silent by then lost their poll.
                // `SPLITSECPC_NO_POLL_ANSWER=1` turns this off, for testing.
                if !switched_on("SPLITSECPC_NO_POLL_ANSWER") {
                    secure_server.answer_polls_at = Some(Instant::now() + SILENT_AFTER_RESTORE);
                }
            }
            None => {
                return Err(io::Error::other(
                    "the saved state is damaged; it is now discarded",
                ))
            }
        }
    }

    for seat_warmer in seat_warmer_configs() {
        config
            .matchmaking
            .lock()
            .expect("lobby lock")
            .ensure_seat_warmer(seat_warmer);
    }
    if let Some(tunnel) = config
        .matchmaking
        .lock()
        .expect("lobby lock")
        .race_tunnel
        .as_mut()
    {
        tunnel.connect();
    }

    let stop = Arc::clone(&config.stop);
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }
    if remote.is_some() {
        log_info!("The tunnel for patched games, if on, is the tunnels process's");
    } else if switched_on("SPLITSECPC_TUNNEL") {
        // The patch expects it two ports above the one the game dials.
        let mut address = address;
        address.set_port(address.port().saturating_add(1));
        let socket = UdpSocket::bind(address)?;
        let tunnel_only = switched_on("SPLITSECPC_TUNNEL_ONLY");
        let how = if tunnel_only { ", all traffic" } else { "" };
        log_info!("Tunnel for patched games on {address}{how}");
        let (config, stopping) = (Arc::clone(&config), Arc::clone(&stop));
        thread::spawn(move || {
            let together = |a, b| {
                let lobbies = config.matchmaking.lock().expect("matchmaking lock");
                lobbies.tunnel_pair(a, b)
            };
            if let Err(error) = serve_tunnel(socket, &stopping, tunnel_only, &together) {
                log_error!("Tunnel stopped: {error}");
            }
        });
    }
    // Lobbies restored from before the restart are not new ones.
    let last_lobby = config.matchmaking.lock().expect("lobby lock").totals().2;
    stats::start(database, last_lobby);
    let stopping = Arc::clone(&stop);
    let handle = thread::spawn(move || serve(secure, secure_server, &stopping));
    let authentication_server = Server::new(Service::Authentication, Arc::clone(&config));
    serve(authentication, authentication_server, &stop)?;
    let secure_server = handle.join().expect("secure server panicked")?;

    if let Some(tunnel) = config
        .matchmaking
        .lock()
        .expect("lobby lock")
        .race_tunnel
        .as_mut()
    {
        tunnel.lobby_stopping();
    }

    let state = SavedState {
        ticket_key,
        matchmaking: secure_server.lobbies().save(),
        connections: secure_server.save(),
    };
    accounts
        .save_state(&state.write())
        .map_err(io::Error::other)?;
    log_info!(
        "Stopped; saved {} connections",
        secure_server.connections.len()
    );
    Ok(())
}

const STATE_VERSION: u8 = 9; // 9: a stand-in's granted block per class

/// What is kept in the database between two runs.
struct SavedState {
    ticket_key: [u8; 16],
    matchmaking: Vec<u8>,
    connections: Vec<u8>,
}

impl SavedState {
    fn write(&self) -> Vec<u8> {
        Writer::default()
            .u8(STATE_VERSION)
            .bytes(&self.ticket_key)
            .buffer(&self.matchmaking)
            .buffer(&self.connections)
            .0
    }

    fn read(data: &[u8]) -> Option<Self> {
        let mut r = Reader(data);
        if r.u8()? != STATE_VERSION {
            return None;
        }
        Some(SavedState {
            ticket_key: r.bytes(16)?.try_into().ok()?,
            matchmaking: r.buffer()?.to_vec(),
            connections: r.buffer()?.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::derive_key;
    use crate::prudp::hex as unhex;

    struct OneAccount;

    impl Accounts for OneAccount {
        fn by_name(&self, name: &str) -> Result<Option<Account>, String> {
            Ok((name == "WentTheFox").then(|| Account::new(1000, "hunter2")))
        }

        fn by_pid(&self, pid: u32) -> Result<Option<Account>, String> {
            Ok((pid == 1000).then(|| Account::new(1000, "hunter2")))
        }
    }

    fn config() -> Arc<Config> {
        Arc::new(Config {
            accounts: Arc::new(OneAccount),
            secure_address: "127.0.0.1".into(),
            secure_port: 31121,
            ticket_key: [7; 16],
            matchmaking: Mutex::default(),
            signed_out: Mutex::default(),
            closed: Mutex::default(),
            notifications: false,
            open_registration: false,
            capacity: 0,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    fn peer() -> SocketAddr {
        "127.0.0.1:9103".parse().unwrap()
    }

    fn packet(kind: u8, sequence: u16, body: Vec<u8>) -> Packet {
        Packet {
            source: 0x3f,
            destination: 0x31,
            kind,
            flags: FLAG_RELIABLE | FLAG_NEED_ACK,
            session: 0xe5,
            signature: [0; 4],
            sequence,
            body,
        }
    }

    /// Splits a successful response into its data.
    fn response_data(datagram: &[u8]) -> Vec<u8> {
        let packet = Packet::parse(datagram).unwrap();
        let message = unpack(&payload_cipher(&packet.body[1..])).unwrap();
        let mut body = Reader(Reader(&message).buffer().unwrap());
        body.u8().unwrap();
        assert_eq!(body.u8(), Some(1), "error response");
        body.bytes(8).unwrap();
        body.0.to_vec()
    }

    #[test]
    fn a_connection_follows_its_player_to_a_new_address() {
        let mut server = Server::new(Service::Authentication, config());
        let signed = |kind, signature| Packet {
            signature,
            ..packet(kind, 2, Vec::new())
        };
        let connect = Packet {
            body: vec![9; 4],
            ..signed(TYPE_CONNECT, [5; 4])
        };
        server.handle(peer(), &connect, [5; 4]);
        server.service = Service::Secure;
        server.connections.values_mut().next().unwrap().pid = Some(1000);
        // CONNECT to the secure server needs a ticket, so it was set up above.
        let new: SocketAddr = "198.51.100.4:50000".parse().unwrap();
        let forged = server.handle(new, &signed(TYPE_PING, [6; 4]), [0; 4]);
        assert!(forged.is_empty());
        assert!(server.connections.contains_key(&(peer(), 0x3f)));
        let replies = server.handle(new, &signed(TYPE_PING, [5; 4]), [0; 4]);
        assert_eq!(replies.len(), 1);
        assert_eq!(
            server.connections.keys().collect::<Vec<_>>(),
            [&(new, 0x3f)]
        );
    }

    #[test]
    fn syn_gets_a_connection_signature() {
        let mut server = Server::new(Service::Authentication, config());
        let replies = server.handle(peer(), &packet(TYPE_SYN, 0, vec![0; 4]), [1, 2, 3, 4]);
        let reply = Packet::parse(&replies[0]).unwrap();
        assert_eq!((reply.source, reply.destination), (0x31, 0x3f));
        assert_eq!((reply.kind, reply.flags), (TYPE_SYN, FLAG_ACK));
        assert_eq!(reply.body, [1, 2, 3, 4]);
    }

    #[test]
    fn login_then_secure_register() {
        // The game's own Login request, captured after our handshake.
        let login = Packet::parse(&unhex(
            "3f3132e59b87714b0200000f9144db1375295005a260fd2a16f9b1a8338881c33ec75a3597b578",
        ))
        .unwrap();
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        // Connect with the signature the captured packet was made for.
        let connect = Packet {
            signature: login.signature,
            ..packet(TYPE_CONNECT, 1, vec![9; 4])
        };
        auth.handle(peer(), &connect, login.signature);
        let wrongly_signed = Packet {
            signature: [1; 4],
            ..login.clone()
        };
        assert!(auth.handle(peer(), &wrongly_signed, [0; 4]).is_empty());
        let replies = auth.handle(peer(), &login, [0; 4]);
        assert_eq!(replies.len(), 2, "acknowledgement and response");
        assert_eq!(auth.handle(peer(), &login, [0; 4]), replies);

        let data = response_data(&replies[1]);
        let mut data = Reader(&data);
        assert_eq!(data.u32(), Some(RESULT_OK));
        let pid = data.u32().unwrap();
        let ticket = crypto::open(&derive_key(b"hunter2", pid), data.buffer().unwrap()).unwrap();
        assert!(data.string().unwrap().contains("port=31121"));
        let mut ticket = Reader(&ticket);
        let session_key = ticket.bytes(16).unwrap();
        assert_eq!(ticket.u32(), Some(SERVER_PID));
        let internal = ticket.buffer().unwrap();

        let check = Writer::default().u32(pid).u32(1).u32(41);
        let payload = Writer::default()
            .bytes(&[9; 4])
            .buffer(internal)
            .buffer(&crypto::seal(session_key, &check.0));
        let mut secure = Server::new(Service::Secure, config);
        let replies = secure.handle(peer(), &packet(TYPE_CONNECT, 1, payload.0), [0; 4]);
        let reply = Packet::parse(&replies[0]).unwrap();
        assert_eq!(reply.body[4..], Writer::default().u32(4).u32(42).0);

        let call = Writer::default()
            .u8(PROTOCOL_SECURE | 0x80)
            .u32(1)
            .u32(1)
            .u32(1)
            .string("prudp:/address=10.0.0.1;port=1");
        let mut body = vec![0];
        body.extend(pack(&Writer::default().buffer(&call.0).0));
        let replies = secure.handle(peer(), &packet(TYPE_DATA, 2, body), [0; 4]);
        assert_eq!(response_data(&replies[1])[..4], RESULT_OK.to_le_bytes());
    }

    #[test]
    fn long_messages_are_split_and_resent_until_acknowledged() {
        let mut server = Server::new(Service::Authentication, config());
        server.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let connection = server.connections.values_mut().next().unwrap();
        let datagrams = connection.send(&[5; MAX_FRAGMENT + 1]);
        let packets: Vec<Packet> = datagrams
            .iter()
            .map(|d| Packet::parse(d).unwrap())
            .collect();
        assert_eq!(packets.len(), 2);
        assert!(packets.iter().all(|p| p.kind == TYPE_DATA));
        assert_eq!((packets[0].body[0], packets[1].body[0]), (1, 0));

        let ack = Packet {
            flags: FLAG_ACK,
            ..packet(TYPE_DATA, packets[0].sequence, vec![1])
        };
        server.handle(peer(), &ack, [0; 4]);
        let resent = server.tick(Instant::now() + RESEND_AFTER);
        assert_eq!(resent, [(peer(), datagrams[1].clone())]);

        server.tick(Instant::now() + IDLE_DROP);
        assert!(server.connections.is_empty());
    }

    #[test]
    fn a_guest_can_only_register_and_create_accounts() {
        let mut open = config();
        Arc::get_mut(&mut open).unwrap().open_registration = true;
        let mut secure = Server::new(Service::Secure, open);
        let call = |protocol, method, parameters: Writer| Request {
            protocol,
            call: 1,
            method,
            parameters: parameters.0,
        };
        let create = |name: &str| {
            let parameters = Writer::default().string(name).string(&"ab".repeat(16));
            call(PROTOCOL_ACCOUNTS, 1, parameters.u32(0).string(""))
        };
        let result = |response: Vec<u8>| response[response.len() - 4..].to_vec();

        let friends = call(PROTOCOL_FRIENDS, 10, Writer::default().u8(1).u8(0));
        let denied = secure.call(peer(), Some(GUEST_PID), &friends).unwrap();
        assert_eq!(denied, friends.error(ERROR_ACCESS_DENIED));
        let bad = secure.call(peer(), Some(GUEST_PID), &create("x.")).unwrap();
        assert_eq!(result(bad), ERROR_INVALID_USERNAME.to_le_bytes());
        // The test accounts accept no new names.
        let taken = secure
            .call(peer(), Some(GUEST_PID), &create("Fox"))
            .unwrap();
        assert_eq!(result(taken), ERROR_USERNAME_EXISTS.to_le_bytes());
        let player = secure.call(peer(), Some(1000), &create("Fox")).unwrap();
        assert_eq!(player, create("Fox").error(ERROR_ACCESS_DENIED));
        assert_eq!(parse_hash("0102"), None);
        assert_eq!(parse_hash(&"0a".repeat(16)), Some([10; 16]));
    }

    #[test]
    fn a_changed_password_ends_that_players_connection() {
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let mut secure = Server::new(Service::Secure, Arc::clone(&config));
        secure.connections = std::mem::take(&mut auth.connections);
        secure.connections.values_mut().next().unwrap().pid = Some(1000);

        config.signed_out.lock().unwrap().push(1001);
        secure.tick(Instant::now());
        assert_eq!(secure.connections.len(), 1, "somebody else's password");
        config.signed_out.lock().unwrap().push(1000);
        let sent = secure.tick(Instant::now());
        assert!(secure.connections.is_empty());
        let goodbye = Packet::parse(&sent[0].1).unwrap();
        assert_eq!(goodbye.kind, TYPE_DISCONNECT);
    }

    #[test]
    fn a_restart_keeps_connections_and_lobbies() {
        let register = unhex("0f0041545647616d6553657373696f6e00590000005500000000000000000000000000000002000800010000000000000000000000000000000b0057656e74546865466f780001000000000000000000000000000000000000000000000001000000000000000000000000000000");
        let old_config = config();
        let mut old = Server::new(Service::Secure, Arc::clone(&old_config));
        old.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        // A bare CONNECT is refused by the secure server, so add one by hand.
        let mut auth = Server::new(Service::Authentication, Arc::clone(&old_config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        old.connections = std::mem::take(&mut auth.connections);
        let connection = old.connections.values_mut().next().unwrap();
        connection.pid = Some(1000);
        let first = connection.send(b"before");
        old.lobbies().call(1000, 1, &register).unwrap().unwrap();
        old.lobbies().set_name(1000, "WentTheFox".into());

        let mut new = Server::new(Service::Secure, config());
        let matchmaking = old.lobbies().save();
        new.lobbies().restore(&matchmaking).unwrap();
        new.restore(&old.save()).unwrap();
        assert_eq!(new.lobbies().save().len(), matchmaking.len());

        // The old session's pings are answered and numbering continues.
        let pong = new.handle(peer(), &packet(TYPE_PING, 5, Vec::new()), [0; 4]);
        assert_eq!(Packet::parse(&pong[0]).unwrap().signature, [9; 4]);
        let connection = new.connections.values_mut().next().unwrap();
        assert_eq!(connection.unacked.len(), 1);
        let next = Packet::parse(&connection.send(b"after")[0]).unwrap();
        assert_eq!(
            next.sequence,
            Packet::parse(&first[0]).unwrap().sequence + 1
        );

        // Packet numbers lost while the server was down are not waited for,
        // but acknowledged, so they leave the game's send window.
        let expected = new.connections.values().next().unwrap().expected;
        let late = packet(TYPE_DATA, expected + 3, vec![0, 1, 2]);
        let replies = new.handle(peer(), &late, [0; 4]);
        let acknowledged: Vec<u16> = replies
            .iter()
            .filter_map(|datagram| Packet::parse(datagram).ok())
            .filter(|reply| reply.kind == TYPE_DATA && reply.flags & FLAG_ACK != 0)
            .map(|reply| reply.sequence)
            .collect();
        assert_eq!(
            acknowledged,
            [expected, expected + 1, expected + 2, expected + 3]
        );
        let connection = new.connections.values().next().unwrap();
        assert_eq!(
            (connection.expected, connection.ahead.len()),
            (expected + 4, 0)
        );
    }

    #[test]
    fn a_poll_missed_during_a_restart_is_answered_after_it() {
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let mut old = Server::new(Service::Secure, Arc::clone(&config));
        old.connections = std::mem::take(&mut auth.connections);
        old.connections.values_mut().next().unwrap().pid = Some(1000);
        // The lobby screen's friends-list poll (0x14/10, `02 01`), call 0x225.
        let poll = |call| {
            Request {
                protocol: PROTOCOL_FRIENDS,
                call,
                method: 10,
                parameters: vec![2, 1],
            }
            .encode()
        };
        let mut body = vec![0];
        body.extend(pack(&poll(0x225)));
        let replies = old.handle(peer(), &packet(TYPE_DATA, 2, body), [0; 4]);
        assert_eq!(replies.len(), 2, "acknowledgement and response");

        let mut new = Server::new(Service::Secure, config);
        new.restore(&old.save()).unwrap();
        assert_eq!(new.answer_open_polls(), 1);
        let sent = new.take_outbox();
        assert_eq!(sent.len(), 1);
        let packet = Packet::parse(&sent[0].1).unwrap();
        let message = unpack(&payload_cipher(&packet.body[1..])).unwrap();
        let mut body = Reader(Reader(&message).buffer().unwrap());
        assert_eq!(body.u8(), Some(PROTOCOL_FRIENDS));
        assert_eq!(body.u8(), Some(1), "a success");
        assert_eq!(body.u32(), Some(0x226), "the call after the last one seen");
        // Only once.
        assert_eq!(new.answer_open_polls(), 0);
    }

    #[test]
    fn every_poll_after_a_restart_is_answered() {
        // 2026-12-08: polls 724 to 729 were answered after a restore, 730 not.
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let mut old = Server::new(Service::Secure, Arc::clone(&config));
        old.connections = std::mem::take(&mut auth.connections);
        old.connections.values_mut().next().unwrap().pid = Some(1000);
        let poll = |sequence: u16, call: u32| {
            let mut body = vec![0];
            body.extend(pack(
                &Request {
                    protocol: PROTOCOL_FRIENDS,
                    call,
                    method: 10,
                    parameters: vec![2, 1],
                }
                .encode(),
            ));
            packet(TYPE_DATA, sequence, body)
        };
        for n in 2..=20u16 {
            let replies = old.handle(peer(), &poll(n, 0x200 + u32::from(n)), [0; 4]);
            assert_eq!(replies.len(), 2, "poll {n} before the restart");
        }
        // 21 was lost while the server was down.
        let mut new = Server::new(Service::Secure, config);
        new.restore(&old.save()).unwrap();
        assert_eq!(new.answer_open_polls(), 1);
        for n in 22..=40u16 {
            let replies = new.handle(peer(), &poll(n, 0x200 + u32::from(n)), [0; 4]);
            // The first also acknowledges 21, lost while the server was down.
            let expected = if n == 22 { 3 } else { 2 };
            assert_eq!(replies.len(), expected, "poll {n} after the restart");
        }
    }

    #[test]
    fn a_game_that_polls_again_after_a_restart_is_not_answered_ahead() {
        // 2026-12-08: the ThinkPad's poll was answered before the stop; it
        // polled again 50 ms after the restore. An answer to a call it had
        // not sent yet broke its calls.
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let mut old = Server::new(Service::Secure, Arc::clone(&config));
        old.connections = std::mem::take(&mut auth.connections);
        old.connections.values_mut().next().unwrap().pid = Some(1000);
        let poll = |sequence: u16, call: u32| {
            let mut body = vec![0];
            body.extend(pack(
                &Request {
                    protocol: PROTOCOL_FRIENDS,
                    call,
                    method: 10,
                    parameters: vec![2, 1],
                }
                .encode(),
            ));
            packet(TYPE_DATA, sequence, body)
        };
        old.handle(peer(), &poll(2, 0x202), [0; 4]);
        let mut new = Server::new(Service::Secure, config);
        new.restore(&old.save()).unwrap();
        let restored = Instant::now();
        new.answer_polls_at = Some(restored + SILENT_AFTER_RESTORE);
        new.handle(peer(), &poll(3, 0x203), [0; 4]);
        new.tick(restored + SILENT_AFTER_RESTORE);
        assert_eq!(new.answer_polls_at, None, "the check is done once");
        assert_eq!(new.answer_open_polls(), 0);
    }

    #[test]
    fn a_game_silent_after_a_restart_is_answered_once_the_wait_is_over() {
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let mut old = Server::new(Service::Secure, Arc::clone(&config));
        old.connections = std::mem::take(&mut auth.connections);
        let connection = old.connections.values_mut().next().unwrap();
        connection.pid = Some(1000);
        connection.last_call = Some(LastCall {
            protocol: PROTOCOL_FRIENDS,
            method: 10,
            call: 0x202,
            parameters: vec![2, 1],
            at: Instant::now(),
            restored: false,
        });
        let mut new = Server::new(Service::Secure, config);
        new.restore(&old.save()).unwrap();
        let restored = Instant::now();
        new.answer_polls_at = Some(restored + SILENT_AFTER_RESTORE);
        new.tick(restored);
        assert!(new.answer_polls_at.is_some(), "not before the wait is over");
        let sent = new.tick(restored + SILENT_AFTER_RESTORE);
        assert_eq!(new.answer_polls_at, None);
        let answers = sent
            .iter()
            .filter_map(|(_, datagram)| Packet::parse(datagram).ok())
            .filter(|packet| packet.kind == TYPE_DATA)
            .count();
        assert_eq!(answers, 1);
    }

    #[test]
    fn a_call_other_than_a_poll_is_not_answered_after_a_restart() {
        let config = config();
        let mut auth = Server::new(Service::Authentication, Arc::clone(&config));
        auth.handle(peer(), &packet(TYPE_CONNECT, 1, vec![9; 4]), [0; 4]);
        let mut old = Server::new(Service::Secure, Arc::clone(&config));
        old.connections = std::mem::take(&mut auth.connections);
        let connection = old.connections.values_mut().next().unwrap();
        connection.pid = Some(1000);
        connection.last_call = Some(LastCall {
            protocol: PROTOCOL_MATCHMAKING,
            method: 6,
            call: 7,
            parameters: Vec::new(),
            at: Instant::now(),
            restored: false,
        });
        let mut new = Server::new(Service::Secure, config);
        new.restore(&old.save()).unwrap();
        assert_eq!(new.answer_open_polls(), 0);
        assert!(new.take_outbox().is_empty());
    }

    #[test]
    fn rejects_forged_tickets_and_short_input() {
        let mut secure = Server::new(Service::Secure, config());
        for body in [vec![], vec![9; 4], vec![9; 80]] {
            assert!(secure
                .handle(peer(), &packet(TYPE_CONNECT, 1, body), [0; 4])
                .is_empty());
        }
        assert!(secure
            .handle(peer(), &packet(TYPE_DATA, 2, vec![0, 1, 2]), [0; 4])
            .is_empty());
    }

    #[test]
    fn the_virtual_standin_friend_is_resolved_and_always_listed() {
        let mut matchmaking = Matchmaking::default();
        matchmaking.set_standin_pool(Some(4));
        matchmaking.set_standin_invites(true);
        matchmaking.race_tunnel = Some(Box::new(RaceTunnel::new(
            "127.0.0.1".parse().unwrap(),
            49100,
        )));
        let config = Arc::new(Config {
            accounts: Arc::new(OneAccount),
            secure_address: "127.0.0.1".into(),
            secure_port: 31121,
            ticket_key: [7; 16],
            matchmaking: Mutex::new(matchmaking),
            signed_out: Mutex::default(),
            closed: Mutex::default(),
            notifications: false,
            open_registration: false,
            capacity: 0,
            stop: Arc::new(AtomicBool::new(false)),
        });
        let mut server = Server::new(Service::Secure, Arc::clone(&config));
        let call = |server: &mut Server, protocol, method, parameters: Vec<u8>| {
            server.call(
                peer(),
                Some(1000),
                &Request {
                    protocol,
                    call: 1,
                    method,
                    parameters,
                },
            )
        };
        let success = |response: Vec<u8>| {
            let mut outer = Reader(&response);
            let body = outer.buffer().expect("response body").to_vec();
            let mut body = Reader(&body);
            assert!(body.u8().is_some(), "protocol");
            assert_eq!(body.u8(), Some(1), "success");
            body.u32().expect("call");
            body.u32().expect("method");
            body.0.to_vec()
        };
        let friends = |server: &mut Server, relationship: u8| {
            let data = success(
                call(
                    server,
                    PROTOCOL_FRIENDS,
                    10,
                    Writer::default().u8(relationship).u8(0).0,
                )
                .unwrap(),
            );
            let mut r = Reader(&data);
            let count = r.u32().unwrap();
            (0..count)
                .map(|_| {
                    let pid = r.u32().unwrap();
                    let name = r.string().unwrap();
                    let rel = r.u8().unwrap();
                    r.u32().unwrap();
                    let status = r.string().unwrap();
                    (pid, name, rel, status)
                })
                .collect::<Vec<_>>()
        };

        let data = success(
            call(
                &mut server,
                PROTOCOL_AUTHENTICATION,
                4,
                Writer::default().string("Stand-in").0,
            )
            .unwrap(),
        );
        assert_eq!(Reader(&data).u32(), Some(VIRTUAL_STANDIN_PID));
        let data = success(
            call(
                &mut server,
                PROTOCOL_ACCOUNTS,
                18,
                Writer::default().u32(VIRTUAL_STANDIN_PID).0,
            )
            .unwrap(),
        );
        assert_eq!(Reader(&data).string().as_deref(), Some("Online"));
        assert!(friends(&mut server, 1)
            .iter()
            .any(|(pid, name, rel, status)| *pid == VIRTUAL_STANDIN_PID
                && name == VIRTUAL_STANDIN_NAME
                && *rel == 1
                && status == "Online"));
        assert!(!friends(&mut server, 2)
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));

        // Remove Friend (0x14/7) still answers with the game's error reply,
        // but the virtual friend stays listed and no block is stored.
        let removed = call(
            &mut server,
            PROTOCOL_FRIENDS,
            7,
            Writer::default().u32(VIRTUAL_STANDIN_PID).0,
        )
        .unwrap();
        assert_eq!(removed, {
            let request = Request {
                protocol: PROTOCOL_FRIENDS,
                call: 1,
                method: 7,
                parameters: Vec::new(),
            };
            request.error(ERROR_NOT_IMPLEMENTED)
        });
        assert!(friends(&mut server, 1)
            .iter()
            .any(|(pid, name, rel, status)| *pid == VIRTUAL_STANDIN_PID
                && name == VIRTUAL_STANDIN_NAME
                && *rel == 1
                && status == "Online"));
        assert!(!config
            .accounts
            .blocks()
            .unwrap()
            .iter()
            .any(|&(pid, other)| pid == 1000 && other == VIRTUAL_STANDIN_PID));

        // Add Friend By Name (0x14/2) also leaves it listed and unblocked.
        call(
            &mut server,
            PROTOCOL_FRIENDS,
            2,
            Writer::default().string("Stand-in").0,
        )
        .unwrap();
        assert!(friends(&mut server, 1)
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));
        let accepted = success(
            call(
                &mut server,
                PROTOCOL_FRIENDS,
                3,
                Writer::default().u32(VIRTUAL_STANDIN_PID).0,
            )
            .unwrap(),
        );
        assert_eq!(accepted, [1]);
    }

    #[test]
    fn stand_in_nat_probe_requests_are_spaced_apart() {
        let mut server = Server::new(Service::Secure, config());
        server.pending_standin_probes.push_back((
            1000,
            1024,
            "prudp:/address=127.0.0.1;port=1".into(),
        ));
        server.pending_standin_probes.push_back((
            1000,
            1025,
            "prudp:/address=127.0.0.1;port=2".into(),
        ));
        let now = Instant::now();
        server.send_pending_standin_probes(now);
        assert_eq!(server.pending_standin_probes.len(), 1, "one at a time");
        server.send_pending_standin_probes(now + Duration::from_millis(100));
        assert_eq!(server.pending_standin_probes.len(), 1, "still too soon");
        server.send_pending_standin_probes(now + STANDIN_PROBE_GAP);
        assert!(server.pending_standin_probes.is_empty());
    }
}
