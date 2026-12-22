//! Carries the traffic between two players, which they otherwise send each
//! other directly. For unmodified games; off by default.
//!
//! For each player looking at another there is one port: what the viewer sends
//! there is forwarded to the target, from the port on which the target knows the
//! viewer. Verified on a LAN only.
//!
//! Nothing is sent anywhere a player merely claims to be. A player is the IP
//! address of their signed-in connection to the secure server, which took a
//! ticket and a handshake to set up: only packets from it are taken, and only it
//! is sent to.
//!
//! What passes is watched (`raceprotocol.rs`), and forwarded as it is.

use std::collections::HashMap;
use std::fs::{create_dir_all, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::accounts::Accounts;
use crate::is_transient;
use crate::limits::Buckets;
use crate::metrics;
use crate::raceprotocol::{Anomaly, Event, Inspector};
use crate::rmc::{Reader, Writer};
use uuid::Uuid;

/// Ports from the first one up (31200 to 32767, the top of the default
/// Kubernetes nodePort range). A full lobby of eight takes 56, so this holds
/// 28 such lobbies or 784 one-against-one tunnels at once.
const MAX_PORTS: u16 = 1568;
/// So that one player cannot take them all.
const MAX_PORTS_EACH: usize = 32;
/// Per port and second, as the tunnel for patched games allows a player.
const PACKETS: f64 = 400.0;
const BYTES: f64 = 65536.0;
/// How often an idle port looks whether it is still wanted.
const CHECK: Duration = Duration::from_millis(500);
/// A gap this long with no car traffic starts a new race in the same match:
/// the game starts a rematch from the lobby without launching a new session,
/// so the tunnel itself is the only place a race boundary is visible.
const RACE_GAP: Duration = Duration::from_secs(12);
/// A race whose cars have been quiet this long is over, even while the games
/// still talk: they are back in the lobby, so the replay is finished and stored
/// then instead of waiting for the lobby to close.
const RACE_END_GAP: Duration = Duration::from_secs(20);

struct Port {
    socket: UdpSocket,
    number: u16,
    /// Where the viewer was last seen sending from, to this port.
    seen: Option<SocketAddr>,
    packets: u64,
    packet_limit: Buckets<()>,
    byte_limit: Buckets<()>,
}

#[derive(Default)]
struct Table {
    /// By (viewer, target).
    ports: HashMap<(u32, u32), Port>,
    /// Where each player's connection to the secure server comes from.
    players: HashMap<u32, SocketAddr>,
    /// Players of a peer server (`SPLITSECPC_PEERS`), by synthetic PID: no
    /// connection of ours, only the addresses their station URLs name. A
    /// stand-in's port is opened to one of these so the peer's game can
    /// reach the stand-in station.
    remote_players: HashMap<u32, Vec<SocketAddr>>,
    /// Peer players last heard on a shared port (see `ANY_PEER`), by (peer
    /// player, the stand-in or player of ours): where to answer them.
    entered: HashMap<(u32, u32), SocketAddr>,
    /// The PID each peer server knows our players by, by (player, peer).
    peer_ids: HashMap<(u32, usize), u32>,
    inspector: Inspector,
    anomalies: u64,
    /// For protocol work: every datagram, as `sender length hex`.
    capture: Option<File>,
    /// The private replay files, and the matches in progress.
    replay_dir: Option<PathBuf>,
    matches: HashMap<Uuid, ActiveMatch>,
    /// Which match a signed-in player is racing in.
    active: HashMap<u32, Uuid>,
    /// The last setup and car seen from a player, so a lobby choice made just
    /// before the launch is not lost.
    pending: HashMap<u32, PendingMatch>,
    accounts: Option<Arc<dyn Accounts>>,
    /// `SPLITSECPC_MAP_FEED`: answer an overlay's road map requests
    /// (`mapfeed.rs`), and when each player was last answered.
    map_feed: bool,
    map_sent: HashMap<u32, Instant>,
    /// The track links each player's game has closed, as its overlay says.
    closed: HashMap<u32, crate::mapfeed::Links>,
    /// The track of the server-hosted lobby a player is in: no game hosts
    /// it to say so.
    hosted_tracks: HashMap<u32, u8>,
    /// Guests a hosted lobby has given up on, until the lobby asks.
    gone_guests: Vec<u32>,
    /// What each game last sent another, by `(from, to)`.
    sessions: HashMap<(u32, u32), Option<crate::fakestation::SentSession>>,
    /// The stand-in stations, when `SPLITSECPC_STANDIN_PEER` is on, by
    /// their account PID: ports to or from one are answered by it instead
    /// of forwarded.
    fakes: HashMap<u32, crate::fakestation::FakeStation>,
    /// Decoded races under way, for whoever watches them live (`live.rs`).
    live: Arc<crate::live::LiveHub>,
    /// The address players are told, and the first tunnel port (from
    /// `RaceTunnel::new`): the forward path needs both to spot the local
    /// player's direct address in the station data it relays.
    ip: Option<Ipv4Addr>,
    first: u16,
}

/// The "viewer" of a shared port: the one address the shadow of a player or
/// stand-in of ours registers on the peers. Who will use it is not known
/// then, so any peer player may, and they are told apart by where they send
/// from.
const ANY_PEER: u32 = u32::MAX;

/// Where to first try a peer player: a public address their game listed,
/// else whichever came first.
fn reachable(addresses: &[SocketAddr]) -> Option<SocketAddr> {
    let public = addresses.iter().find(|address| match address.ip() {
        IpAddr::V4(ip) => !ip.is_private() && !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(ip) => !ip.is_loopback(),
    });
    public.or(addresses.first()).copied()
}

/// The datagram with the NAT probe at its end (on its own, or after the
/// packets of a DATA datagram) naming `sender`, if there is one.
fn rename_probe(datagram: &[u8], sender: u32) -> Option<Vec<u8>> {
    let start = datagram.len().checked_sub(24)?;
    let probe = &datagram[start..];
    if probe[..3] != [0x51, 0x51, 5] || probe[23] != crate::prudp::checksum_with(0, &probe[..23]) {
        return None;
    }
    let mut out = datagram.to_vec();
    out[start + 11..start + 13].copy_from_slice(&((sender & 0xFFFF) as u16).to_le_bytes());
    out[start + 23] = crate::prudp::checksum_with(0, &out[start..start + 23]);
    Some(out)
}

/// The peer player who sends from `from`: the one whose station URLs name
/// that address and port, else the only one naming its IP.
fn peer_sender(remote: &HashMap<u32, Vec<SocketAddr>>, from: SocketAddr) -> Option<u32> {
    if let Some((&pid, _)) = remote.iter().find(|(_, all)| all.contains(&from)) {
        return Some(pid);
    }
    let mut same_ip = remote
        .iter()
        .filter(|(_, all)| all.iter().any(|address| address.ip() == from.ip()));
    match (same_ip.next(), same_ip.next()) {
        (Some((&pid, _)), None) => Some(pid),
        _ => None,
    }
}

#[derive(Default)]
struct PendingMatch {
    setup: Option<(u8, u8)>,
    difficulty: Option<u8>,
    car: Option<String>,
}

/// How close before a race's first car update a new room-state stamp is the
/// race-start one: the host stamps the start 30 to 51 ms before its first car
/// update (matches 7, 12 and 16), after the drivers were picked, so the seed
/// is the stamp before it.
const START_STAMP: Duration = Duration::from_secs(1);

/// The host's room-state stamps, kept across the rematches of one lobby: the
/// stamp a rematch's drivers come from is sent when the players return to the
/// lobby, while the last race's row is still the current one.
#[derive(Default, Clone, Copy)]
struct Stamps {
    latest: Option<(u32, Instant)>,
    previous: Option<u32>,
}

impl Stamps {
    fn note(&mut self, stamp: u32, now: Instant) -> bool {
        if self.latest.map(|(latest, _)| latest) == Some(stamp) {
            return false;
        }
        self.previous = self.latest.map(|(latest, _)| latest);
        self.latest = Some((stamp, now));
        true
    }

    /// The seed of a race whose first car update is `now`.
    fn seed(&self, now: Instant) -> Option<u32> {
        let (latest, at) = self.latest?;
        if now.duration_since(at) < START_STAMP {
            self.previous
        } else {
            Some(latest)
        }
    }
}

/// The modes and tracks the game uses; anything else from a modified client is
/// ignored rather than stored.
pub fn valid_setup((mode, track): (u8, u8)) -> bool {
    matches!(mode, 0 | 3 | 7) && track <= 14
}

/// One race being recorded, from the host's launch to the lobby closing.
/// The lobby side of a match, fixed for every race played from that lobby.
#[derive(Clone, Copy)]
pub struct MatchInfo {
    pub lobby: u32,
    pub host: u32,
    pub mode: Option<u8>,
    pub visibility: Option<u8>,
}

struct ActiveMatch {
    /// The match row the lobby launched. Rematches get new rows, but they all
    /// belong to this session, which is what the lobby later ends.
    session: Uuid,
    info: Option<MatchInfo>,
    /// PIDs in the race, and the car each was seen in.
    players: HashMap<u32, Option<String>>,
    setup: Option<(u8, u8)>,
    /// A mode and track chosen in the lobby after this race was under way:
    /// the next race's, never this one's (the host changes the event between
    /// rematches, while this row is still the current one).
    next_setup: Option<(u8, u8)>,
    /// The AI difficulty, kept the same way as the setup.
    difficulty: Option<u8>,
    next_difficulty: Option<u8>,
    stamps: Stamps,
    /// When this race's replay file started, for its timestamps.
    started: Instant,
    /// The last datagram of this race, to spot the next one.
    last: Instant,
    /// The last datagram that carried a car update. A race whose cars have
    /// been quiet for `RACE_GAP` while the lobby still talks is over: the
    /// players are back in the lobby, so its replay file is finished and stored
    /// straight away instead of waiting for the lobby to close.
    last_cars: Instant,
    /// Whether the row has already been ended and its replay stored.
    ended: bool,
    /// Whether any car update was recorded; an empty "match" is not a race.
    cars: u64,
    replay: Option<ReplayFile>,
    /// Live decode of this race (`live.rs`): the frames and events so far,
    /// deduplicated and unwrapped as they arrive, and the state
    /// `replay::cars_in_race` answers from at the end of a recording.
    live_seen: std::collections::HashSet<(u32, u16, u32, u32, u32)>,
    live_last: HashMap<u32, [f32; 3]>,
    live_last_node: HashMap<u32, u16>,
    live_anchor: Option<u16>,
    frames_buf: Vec<crate::replay::Frame>,
    events_buf: Vec<crate::replay::Event>,
    event_keys: std::collections::HashSet<Vec<u8>>,
    /// The power plays fired so far: the roads open now follow from them.
    powers: std::collections::HashSet<crate::gates::Power>,
    senders: Vec<u32>,
    parity: HashMap<u32, [u32; 2]>,
    order: HashMap<u32, Vec<u32>>,
    local: HashMap<u32, u32>,
    room: Option<[u32; 8]>,
    slot_cars: HashMap<u32, (u32, bool)>,
    cars_cache: Vec<crate::replay::Car>,
    models: HashMap<u32, String>,
}

/// A private, append-only file of the datagrams a race carried.
///
/// The header holds the match and its PIDs; the DB has the names and cars.
/// Records are `u32 time_ms, u32 sender, u16 length, bytes`. There is no IP
/// address in it, and it is never served as it is.
const REPLAY_BYTES: &str = "splitsecpc_replay_bytes";

/// The size of the replay files already in `dir`, read once at start; after
/// that the gauge follows what is written and deleted.
fn replay_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "race"))
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

struct ReplayFile {
    writer: BufWriter<File>,
    hasher: Sha256,
    bytes: i64,
    name: String,
}

impl ReplayFile {
    fn create(dir: &Path, match_id: Uuid, players: &[u32]) -> io::Result<Self> {
        create_dir_all(dir)?;
        let name = format!("match-{match_id}.race");
        // A file of the same name is overwritten: it no longer counts.
        if let Ok(old) = std::fs::metadata(dir.join(&name)) {
            metrics::subtract(REPLAY_BYTES, "", old.len());
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dir.join(&name))?;
        let mut replay = ReplayFile {
            writer: BufWriter::new(file),
            hasher: Sha256::new(),
            bytes: 0,
            name,
        };
        replay.write(b"SSRACE1\0")?;
        replay.write(&crate::replay::VERSION.to_le_bytes())?;
        replay.write(match_id.as_bytes())?;
        replay.write(&(players.len() as u32).to_le_bytes())?;
        for pid in players {
            replay.write(&pid.to_le_bytes())?;
        }
        replay.writer.flush()?;
        Ok(replay)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.writer.write_all(data)?;
        self.hasher.update(data);
        self.bytes += data.len() as i64;
        metrics::add(REPLAY_BYTES, "", data.len() as u64);
        Ok(())
    }

    fn packet(
        &mut self,
        now: Instant,
        started: Instant,
        sender: u32,
        datagram: &[u8],
    ) -> io::Result<()> {
        let time = now.duration_since(started).as_millis() as u32;
        // Station announcements travel inside the race traffic and carry
        // players' addresses (LAN addresses too, when the game does not use
        // its tunnel). The recording is a private archive, but it must not
        // keep those addresses: redact them before writing, rebuilding the
        // checksums so the datagrams still parse.
        let sanitized = sanitize_replay_datagram(datagram);
        let length = u16::try_from(sanitized.len()).unwrap_or(u16::MAX);
        let mut header = [0u8; 10];
        header[..4].copy_from_slice(&time.to_le_bytes());
        header[4..8].copy_from_slice(&sender.to_le_bytes());
        header[8..].copy_from_slice(&length.to_le_bytes());
        self.write(&header)?;
        self.write(&sanitized[..usize::from(length)])?;
        // Put each packet on disk as it arrives. A match only ends when the
        // game leaves the lobby, so without this a crash, a hung match or a
        // long rematch can lose a whole recording that looked like it was
        // never written.
        self.writer.flush()
    }

    fn finish(mut self) -> io::Result<(String, i64, [u8; 32])> {
        self.writer.flush()?;
        let hash: [u8; 32] = self.hasher.finalize().into();
        Ok((self.name, self.bytes, hash))
    }
}

/// Redacts the value of every `address=` field in `data` (station URLs),
/// keeping its length so the message framing stays valid.
fn redact_address_values(data: &[u8]) -> Vec<u8> {
    const NEEDLE: &[u8] = b"address=";
    let mut out = data.to_vec();
    let mut cursor = 0;
    while let Some(found) = out[cursor..]
        .windows(NEEDLE.len())
        .position(|window| window == NEEDLE)
    {
        let start = cursor + found + NEEDLE.len();
        let mut end = start;
        while end < out.len()
            && (out[end].is_ascii_alphanumeric() || matches!(out[end], b'.' | b'-' | b'_' | b':'))
        {
            out[end] = b'x';
            end += 1;
        }
        cursor = end.max(start);
    }
    out
}

/// Redacts any dotted-quad IPv4 literal left in `data`, keeping the length.
fn redact_ipv4_literals(data: &mut [u8]) {
    let mut at = 0;
    while at < data.len() {
        if !data[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let mut end = at;
        while end < data.len() && (data[end].is_ascii_digit() || data[end] == b'.') {
            end += 1;
        }
        if std::str::from_utf8(&data[at..end])
            .ok()
            .and_then(|text| text.parse::<Ipv4Addr>().ok())
            .is_some()
        {
            data[at..end].fill(b'x');
        }
        at = end;
    }
}

fn sanitize_payload(payload: &[u8]) -> Vec<u8> {
    let mut out = redact_address_values(payload);
    redact_ipv4_literals(&mut out);
    out
}

/// Redacts addresses in one NetZ payload and rebuilds its size and checksum.
/// `None` when the payload is not whole NetZ framing.
fn sanitize_netz(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() < 6 {
        return None;
    }
    if u32::from_le_bytes(payload[..4].try_into().ok()?) as usize + 5 != payload.len() {
        return None;
    }
    if crate::prudp::checksum_with(0, &payload[..payload.len() - 1]) != payload[payload.len() - 1] {
        return None;
    }
    let body = if payload[4] == 0x0f {
        let mut messages: Vec<Vec<u8>> = Vec::new();
        let mut at = 5;
        loop {
            if at + 4 > payload.len() - 1 {
                return None;
            }
            let len = u32::from_le_bytes(payload[at..at + 4].try_into().ok()?) as usize;
            at += 4;
            if len == 0 {
                break;
            }
            if at + len > payload.len() - 1 {
                return None;
            }
            messages.push(sanitize_payload(&payload[at..at + len]));
            at += len;
        }
        if at != payload.len() - 1 {
            return None;
        }
        let mut rebuilt = Vec::new();
        for message in &messages {
            rebuilt.extend_from_slice(&(message.len() as u32).to_le_bytes());
            rebuilt.extend_from_slice(message);
        }
        rebuilt.extend_from_slice(&0u32.to_le_bytes());
        rebuilt
    } else {
        sanitize_payload(&payload[5..payload.len() - 1])
    };
    let mut out = Vec::with_capacity(body.len() + 6);
    out.extend_from_slice(&((body.len() + 1) as u32).to_le_bytes());
    out.push(payload[4]);
    out.extend_from_slice(&body);
    let sum = crate::prudp::checksum_with(0, &out);
    out.push(sum);
    Some(out)
}

/// Rebuilds one datagram with the addresses in its DATA payloads redacted.
/// `None` when the datagram is not whole PRUDP framing.
fn sanitize_packets(datagram: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(datagram.len() + 16);
    let mut at = 0;
    while at < datagram.len() {
        if at + 11 > datagram.len() || datagram[at] != 0x11 || datagram[at + 1] != 0x11 {
            return None;
        }
        let kind = datagram[at + 2] & 0x7;
        let flags = datagram[at + 2] >> 3;
        let mut head = at + 10;
        if kind == crate::prudp::TYPE_SYN || kind == crate::prudp::TYPE_CONNECT {
            head += 4;
        } else if kind == crate::prudp::TYPE_DATA {
            head += 1;
        }
        let fragment = if kind == crate::prudp::TYPE_DATA {
            datagram[head - 1]
        } else {
            0
        };
        let (size, sized) = if flags & 0x8 != 0 {
            if head + 2 > datagram.len() {
                return None;
            }
            (
                usize::from(u16::from_le_bytes(
                    datagram[head..head + 2].try_into().ok()?,
                )),
                true,
            )
        } else {
            (datagram.len().checked_sub(head + 1)?, false)
        };
        if sized {
            head += 2;
        }
        if head + size + 1 > datagram.len() {
            return None;
        }
        if crate::prudp::checksum_with(0, &datagram[at..head + size]) != datagram[head + size] {
            return None;
        }
        let payload = &datagram[head..head + size];
        let new_payload = if kind == crate::prudp::TYPE_DATA {
            if fragment == 0 {
                sanitize_netz(payload).unwrap_or_else(|| sanitize_payload(payload))
            } else {
                sanitize_payload(payload)
            }
        } else {
            payload.to_vec()
        };
        let start = out.len();
        if sized {
            out.extend_from_slice(&datagram[at..head - 2]);
            out.extend_from_slice(&(new_payload.len() as u16).to_le_bytes());
        } else {
            out.extend_from_slice(&datagram[at..head]);
        }
        out.extend_from_slice(&new_payload);
        let sum = crate::prudp::checksum_with(0, &out[start..]);
        out.push(sum);
        at = head + size + 1;
    }
    (at == datagram.len()).then_some(out)
}

/// Sanitizes a datagram before it is kept in a replay file: no station URL
/// address survives. An unparseable datagram is still redacted as raw bytes.
fn sanitize_replay_datagram(datagram: &[u8]) -> Vec<u8> {
    sanitize_packets(datagram).unwrap_or_else(|| sanitize_payload(datagram))
}

/// One change the tunnel found that the database should know about.
enum MatchUpdate {
    Track(Uuid, u8, u8),
    Car(Uuid, u32, String),
    Ai(Uuid, u32, Option<u8>),
}

impl Table {
    /// Counts what a datagram from `sender` holds. Nothing is held back.
    /// Tells the stand-ins of the power plays `sender`'s race has seen.
    fn tell_fired(&mut self, sender: u32) {
        let Some(active) = self.active.get(&sender).and_then(|id| self.matches.get(id)) else {
            return;
        };
        for fake in self.fakes.values_mut() {
            fake.set_fired(sender, &active.powers);
        }
    }

    fn watch(&mut self, sender: u32, datagram: &[u8], now: Instant) {
        if let Some(capture) = &mut self.capture {
            let _ = writeln!(
                capture,
                "{sender} {} {}",
                datagram.len(),
                crate::hex(datagram)
            );
        }
        let info = crate::raceprotocol::match_info(datagram);
        if info.setup.is_some() || info.car.is_some() {
            if self.pending.len() >= 4096 && !self.pending.contains_key(&sender) {
                self.pending.clear();
            }
            let pending = self.pending.entry(sender).or_default();
            // The latest event the host picked, not the first: it may change
            // its mind in the lobby before the launch.
            if let Some(setup) = info.setup.filter(|&setup| valid_setup(setup)) {
                pending.setup = Some(setup);
                pending.difficulty = info.difficulty.or(pending.difficulty);
            }
            if pending.car.is_none() {
                pending.car = info.car.clone();
            }
        }
        let cars = crate::raceprotocol::car_samples(datagram);
        let has_cars = !cars.is_empty();
        let mut next = None;
        let mut finish = None;
        if let Some(&match_id) = self.active.get(&sender) {
            if let Some(active) = self.matches.get(&match_id) {
                // A rematch starts when car updates resume after a gap. The
                // tunnel also carries lobby traffic, so the gap has to be
                // measured on car updates alone: the lobby is never quiet
                // between races. A row that never saw a car is still the race
                // being set up, not a stale one.
                if has_cars && active.cars > 0 && now.duration_since(active.last_cars) > RACE_GAP {
                    next = Some(match_id);
                } else if !active.ended
                    && active.cars > 0
                    && now.duration_since(active.last_cars) > RACE_END_GAP
                {
                    // The cars have gone quiet while the lobby is still talking,
                    // so the race is over and its replay is finished now.
                    finish = Some(match_id);
                }
            }
        }
        if let Some(old) = next {
            self.next_race(old, now);
        }
        if let Some(id) = finish {
            self.finish_race(id);
        }
        let mut updates = Vec::new();
        if let Some(&match_id) = self.active.get(&sender) {
            if let Some(active) = self.matches.get_mut(&match_id) {
                active.last = now;
                if let Some(stamp) = info.stamp {
                    if active.stamps.note(stamp, now) {
                        log_debug!("Race tunnel: match {match_id}: room-state stamp {stamp}");
                    }
                }
                if let Some((mode, track)) = info.setup.filter(|&setup| valid_setup(setup)) {
                    let difficulty = info.difficulty;
                    if active.cars > 0 || has_cars {
                        if active.next_setup != Some((mode, track))
                            || active.next_difficulty != difficulty
                        {
                            log_debug!(
                                "Race tunnel: match {match_id}: next race's event mode {mode}, track {track}, difficulty {difficulty:?}"
                            );
                        }
                        active.next_setup = Some((mode, track));
                        active.next_difficulty = difficulty.or(active.next_difficulty);
                    } else {
                        if active.setup != Some((mode, track)) || active.difficulty != difficulty {
                            log_debug!(
                                "Race tunnel: match {match_id}: event mode {mode}, track {track}, difficulty {difficulty:?}"
                            );
                        }
                        if active.setup != Some((mode, track)) {
                            active.setup = Some((mode, track));
                            updates.push(MatchUpdate::Track(match_id, mode, track));
                        }
                        active.difficulty = difficulty.or(active.difficulty);
                    }
                }
                if has_cars && active.cars == 0 {
                    // The race starts: its drivers were picked from the stamp in
                    // force before the start's own.
                    match active.stamps.seed(now) {
                        Some(seed) => {
                            log_info!(
                                "Match history: match {match_id} started racing, AI seed {seed}, difficulty {}",
                                active
                                    .difficulty
                                    .map_or("unknown".to_string(), |d| d.to_string())
                            );
                            updates.push(MatchUpdate::Ai(match_id, seed, active.difficulty));
                        }
                        None => log_info!(
                            "Match history: match {match_id} started racing, no room-state stamp seen"
                        ),
                    }
                }
                if has_cars {
                    active.cars += 1;
                    active.last_cars = now;
                }
                if let Some(car) = info.car {
                    if active.players.get(&sender).is_some_and(|car| car.is_none()) {
                        active.players.insert(sender, Some(car.clone()));
                        updates.push(MatchUpdate::Car(match_id, sender, car));
                    }
                }
                for model in crate::raceprotocol::car_models(datagram) {
                    active.models.entry(sender).or_insert(model);
                }
                let mut replay_broken = false;
                if let Some(replay) = &mut active.replay {
                    replay_broken = replay
                        .packet(now, active.started, sender, datagram)
                        .is_err();
                }
                if replay_broken {
                    log_warn!("Match history: writing the replay file failed");
                    active.replay = None;
                }
                // The live feed: decode this datagram's car updates and
                // events once, deduplicated and unwrapped as they arrive,
                // for whoever is watching (`live.rs`). It rides on the
                // samples already decoded above and must never hold traffic
                // back: publishing is a vec append and a notify, and the
                // road build runs on its own thread when one is due.
                let time_ms = now.duration_since(active.started).as_millis() as u32;
                if !active.senders.contains(&sender) {
                    active.senders.push(sender);
                }
                let mut live_frames = Vec::new();
                for sample in &cars {
                    if active.live_seen.len() > 50_000 {
                        active.live_seen.clear();
                    }
                    let key = (
                        sample.object,
                        sample.clock & 0x7fff,
                        sample.position[0].to_bits(),
                        sample.position[1].to_bits(),
                        sample.position[2].to_bits(),
                    );
                    if !active.live_seen.insert(key) {
                        continue;
                    }
                    let mut position = sample.position;
                    if let Some(previous) = active.live_last.get(&sample.object).copied() {
                        for (axis, previous) in position.iter_mut().zip(previous) {
                            let turns = ((previous - *axis) / crate::replay::DEFAULT_CELL).round();
                            *axis += turns * crate::replay::DEFAULT_CELL;
                        }
                    }
                    active.live_last.insert(sample.object, position);
                    let node = u16::from(sample.place) | u16::from(sample.extra) << 8;
                    if let Some(previous) = active.live_last_node.insert(sample.object, node) {
                        if previous != node && active.live_anchor.is_none() {
                            active.live_anchor = Some(previous);
                        }
                    }
                    if active.frames_buf.len() < 200_000 {
                        active.frames_buf.push(crate::replay::Frame {
                            time_ms,
                            sender,
                            object: sample.object,
                            position,
                            velocity: sample.velocity,
                            clock: sample.clock & 0x7fff,
                            steering: sample.steering,
                            place: sample.place,
                            extra: sample.extra,
                        });
                    }
                    let objects = active.order.entry(sender).or_default();
                    if objects.len() < 4 && !objects.contains(&sample.object) {
                        objects.push(sample.object);
                    }
                    live_frames.push(crate::live::LiveFrame {
                        t: time_ms,
                        sender,
                        car: sample.object,
                        x: position[0],
                        y: position[1],
                        z: position[2],
                        steering: sample.steering,
                        place: sample.place,
                        extra: sample.extra,
                    });
                }
                let mut live_events = Vec::new();
                for (event, key) in crate::raceprotocol::race_events(datagram) {
                    if let crate::raceprotocol::RaceEvent::PowerPlay { car, .. }
                    | crate::raceprotocol::RaceEvent::Wreck { car }
                    | crate::raceprotocol::RaceEvent::Reset { car } = event
                    {
                        active.parity.entry(sender).or_default()[usize::from(car % 2)] += 1;
                    }
                    if let crate::raceprotocol::RaceEvent::PowerPlay { id, stage, .. } = event {
                        if active.powers.insert((id, stage)) {
                            log_debug!("Power play {id:08x}/{stage} fired in match {match_id}");
                        }
                    }
                    if active.event_keys.insert(key) {
                        active
                            .events_buf
                            .push(crate::replay::Event { time_ms, event });
                        let (kind, car, by) = match event {
                            crate::raceprotocol::RaceEvent::PowerPlay { car, .. } => {
                                (crate::live::EVENT_POWERPLAY, car, None)
                            }
                            crate::raceprotocol::RaceEvent::Wreck { car } => {
                                (crate::live::EVENT_WRECK, car, None)
                            }
                            crate::raceprotocol::RaceEvent::Reset { car } => {
                                (crate::live::EVENT_RESET, car, None)
                            }
                            crate::raceprotocol::RaceEvent::Takedown { by, car } => {
                                (crate::live::EVENT_TAKEDOWN, car, Some(by))
                            }
                        };
                        live_events.push(crate::live::LiveEvent {
                            t: time_ms,
                            kind,
                            car,
                            by,
                        });
                    }
                }
                for slot in crate::raceprotocol::player_slots(datagram) {
                    if slot.local {
                        active.local.entry(slot.car).or_insert(sender);
                    }
                    active.slot_cars.insert(slot.slot, (slot.car, slot.human));
                }
                for state in crate::raceprotocol::room_states(datagram) {
                    if state.slots.iter().any(|&slot| slot != 0) {
                        active.room = Some(state.slots);
                    }
                }
                let cars_now = crate::replay::cars_in_race(
                    &active.senders,
                    &active.parity,
                    &active.order,
                    &active.local,
                    active.room,
                    &active.slot_cars,
                );
                let cars_changed = cars_now != active.cars_cache;
                if cars_changed {
                    active.cars_cache = cars_now.clone();
                }
                let (live_track, live_mode) = (
                    active.setup.map(|(_, track)| track),
                    active
                        .setup
                        .map(|(mode, _)| mode)
                        .or(active.info.and_then(|info| info.mode)),
                );
                if cars_changed {
                    self.live.set_cars(
                        match_id,
                        cars_now
                            .iter()
                            .map(|car| crate::live::LiveCar {
                                number: car.number,
                                object: car.object,
                                sender: car.sender,
                                driver: car.driver,
                                ai: car.ai,
                            })
                            .collect(),
                    );
                }
                if !live_frames.is_empty() || !live_events.is_empty() {
                    self.live
                        .append(match_id, live_frames, live_events, live_track, live_mode);
                    if let (Some(accounts), Some((_, track))) = (&self.accounts, active.setup) {
                        if let Some(at_seq) = self.live.take_roads_job(match_id) {
                            let partial = crate::replay::Replay {
                                match_id,
                                players: active.players.keys().copied().collect(),
                                cell: crate::replay::DEFAULT_CELL,
                                frames: active.frames_buf.clone(),
                                events: active.events_buf.clone(),
                                cars: active.cars_cache.clone(),
                                models: active.models.clone(),
                            };
                            crate::roads::live_after_frames(
                                Arc::clone(accounts),
                                Arc::clone(&self.live),
                                match_id,
                                i16::from(track),
                                partial,
                                active.live_anchor,
                                at_seq,
                            );
                        }
                    }
                }
            }
        }
        for update in updates {
            let Some(accounts) = &self.accounts else {
                continue;
            };
            let result = match update {
                MatchUpdate::Track(id, mode, track) => accounts.match_track(id, mode, track),
                MatchUpdate::Car(id, pid, car) => accounts.match_car(id, pid, &car),
                MatchUpdate::Ai(id, seed, difficulty) => accounts.match_ai(id, seed, difficulty),
            };
            if let Err(error) = result {
                log_warn!("Match history: {error}");
            }
        }
        let found = self.inspector.inspect(sender, datagram, now);
        for event in found.events {
            let label = match event {
                Event::PowerPlay { .. } => "event=\"power_play\"",
                Event::Wreck { .. } => "event=\"wreck\"",
                Event::Takedown { .. } => "event=\"takedown\"",
            };
            metrics::count("splitsecpc_race_events_total", label);
            log_debug!("Race tunnel: PID {sender} reports {event:?}");
        }
        for anomaly in found.anomalies {
            let label = match anomaly {
                Anomaly::Packet => "kind=\"packet\"",
                Anomaly::Bundle => "kind=\"bundle\"",
                Anomaly::EventLength => "kind=\"event_length\"",
                Anomaly::CarNumber => "kind=\"car_number\"",
                Anomaly::Steering => "kind=\"steering\"",
            };
            metrics::count("splitsecpc_race_anomalies_total", label);
            // Not every one, or a game that always does it would fill the log.
            self.anomalies += 1;
            if self.anomalies.is_power_of_two() || self.anomalies.is_multiple_of(1000) {
                log_warn!(
                    "Race tunnel: unexpected {anomaly:?} from PID {sender}, {} in all (forwarded)",
                    self.anomalies
                );
            }
        }
    }
}

impl Table {
    /// Ends one race row, or discards it when nothing was raced.
    fn end_race(&mut self, id: Uuid) {
        self.finish_race(id);
        self.matches.remove(&id);
        self.active.retain(|_, match_id| *match_id != id);
    }

    /// Finishes a race as soon as it is over: the replay file is closed and the
    /// row gets its name, size and hash, without waiting for the lobby to close.
    /// The match is kept so a rematch can start a new row from the same session;
    /// ending it again does nothing.
    fn finish_race(&mut self, id: Uuid) {
        let Some(active) = self.matches.get_mut(&id) else {
            return;
        };
        if active.ended {
            return;
        }
        active.ended = true;
        let replay = active.replay.take().and_then(|file| match file.finish() {
            Ok(replay) => Some(replay),
            Err(error) => {
                log_warn!("Match history: finishing the replay file failed: {error}");
                None
            }
        });
        let raced = active.cars > 0;
        if let Some(accounts) = &self.accounts {
            if raced {
                let replay = replay
                    .as_ref()
                    .map(|(name, bytes, hash)| (name.as_str(), *bytes, *hash));
                if let Err(error) = accounts.match_ended(id, replay) {
                    log_warn!("Match history: ending match {id} failed: {error}");
                } else if let (Some(_), Some(dir)) = (replay, self.replay_dir.as_ref()) {
                    // Fold the race into the road map, off this thread.
                    crate::roads::after_match(Arc::clone(accounts), dir.clone());
                }
            } else if let Err(error) = accounts.match_discarded(id) {
                log_warn!("Match history: dropping match {id} failed: {error}");
            }
        }
        if !raced {
            // No race was played, but the recording holds the
            // lobby traffic that led here (joins, syncs, failed
            // setups) - often the only evidence of why. Keep it
            // as a lobby capture instead of deleting it: the
            // match row is discarded, the file is not a replay
            // (`lobby-<id>.race`, same format, never folded).
            let kept = match (replay.as_ref(), self.replay_dir.as_deref()) {
                (Some((name, _, _)), Some(dir)) => {
                    let kept_name = format!("lobby-{id}.race");
                    match std::fs::rename(dir.join(name), dir.join(&kept_name)) {
                        Ok(()) => Some(kept_name),
                        Err(error) => {
                            log_warn!("Match history: keeping the lobby capture failed: {error}");
                            None
                        }
                    }
                }
                _ => None,
            };
            log_info!(
                "Match history: dropped match {id}: no race was played{}",
                kept.map(|name| format!(" (lobby capture {name} kept)"))
                    .unwrap_or_default()
            );
            self.live.finish(id);
            return;
        }
        log_info!(
            "Match history: ended match {id}{}",
            replay
                .as_ref()
                .map(|(name, bytes, _)| format!(", replay {name} ({bytes} bytes)"))
                .unwrap_or_default()
        );
        // The replay file is closed and the row ended above, so a viewer
        // following live can switch to the replay from here.
        self.live.finish(id);
    }

    /// The track a player is racing on, or has just chosen.
    fn track_of(&self, pid: u32) -> Option<u8> {
        let active = self.active.get(&pid).and_then(|id| self.matches.get(id));
        active
            .and_then(|active| active.next_setup.or(active.setup))
            .or_else(|| self.pending.get(&pid).and_then(|pending| pending.setup))
            .map(|(_, track)| track)
            .or_else(|| self.hosted_tracks.get(&pid).copied())
    }

    /// Starts the next race of the same session. The game begins a rematch from
    /// the lobby without launching a new session, so the tunnel ends the last
    /// row and opens a new one when car traffic resumes after a long gap.
    fn next_race(&mut self, old_id: Uuid, now: Instant) {
        let Some(active) = self.matches.get(&old_id) else {
            return;
        };
        let (info, players, setup, difficulty, stamps, session) = (
            active.info,
            active.players.clone(),
            active.next_setup.or(active.setup),
            active.next_difficulty.or(active.difficulty),
            active.stamps,
            active.session,
        );
        self.end_race(old_id);
        let Some(info) = info else {
            return;
        };
        let Some(accounts) = self.accounts.clone() else {
            return;
        };
        // Host first, as the lobby lists them for the first race: the replay
        // reader falls back on that order to tell whose cars are even.
        let mut participants: Vec<u32> = players.keys().copied().collect();
        participants.sort_by_key(|&pid| (pid != info.host, pid));
        let id = match accounts.match_started(
            info.lobby,
            info.host,
            info.mode,
            info.visibility,
            &participants,
        ) {
            Ok(id) if id != Uuid::nil() => id,
            Ok(_) => return,
            Err(error) => {
                log_error!("Match history: starting the next race failed: {error}");
                return;
            }
        };
        let replay = self.replay_dir.as_deref().and_then(|dir| {
            match ReplayFile::create(dir, id, &participants) {
                Ok(file) => Some(file),
                Err(error) => {
                    log_warn!("Match history: cannot create the replay file: {error}");
                    None
                }
            }
        });
        let replay_name = replay.as_ref().map(|file| file.name.clone());
        for &pid in &participants {
            self.active.insert(pid, id);
        }
        self.matches.insert(
            id,
            ActiveMatch {
                session,
                info: Some(info),
                players: players.clone(),
                setup,
                next_setup: None,
                difficulty,
                next_difficulty: None,
                stamps,
                started: now,
                last: now,
                last_cars: now,
                ended: false,
                cars: 0,
                replay,
                live_seen: Default::default(),
                live_last: Default::default(),
                live_last_node: Default::default(),
                live_anchor: None,
                frames_buf: Vec::new(),
                events_buf: Vec::new(),
                event_keys: Default::default(),
                powers: Default::default(),
                senders: participants.clone(),
                parity: Default::default(),
                order: Default::default(),
                local: Default::default(),
                room: None,
                slot_cars: Default::default(),
                cars_cache: Vec::new(),
                models: Default::default(),
            },
        );
        self.live.begin(
            id,
            setup.map(|(_, track)| track),
            info.mode.or(setup.map(|(mode, _)| mode)),
            info.visibility,
        );
        self.live.set_next(old_id, id);
        if let Some((mode, track)) = setup {
            if let Err(error) = accounts.match_track(id, mode, track) {
                log_warn!("Match history: {error}");
            }
        }
        for (pid, car) in players {
            if let Some(car) = car {
                if let Err(error) = accounts.match_car(id, pid, &car) {
                    log_warn!("Match history: {error}");
                }
            }
        }
        log_info!(
            "Match history: started match {id} for a rematch{}",
            replay_name
                .map(|name| format!(", replay {name}"))
                .unwrap_or_default()
        );
    }
}

pub struct RaceTunnel {
    /// The address players are told, and the first port to use.
    ip: Ipv4Addr,
    first: u16,
    table: Arc<Mutex<Table>>,
}

impl RaceTunnel {
    pub fn new(ip: Ipv4Addr, first_port: u16) -> Self {
        let capture = std::env::var("SPLITSECPC_CAPTURE_RACE")
            .ok()
            .and_then(|path| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .ok()
            });
        let replay_dir = std::env::var("SPLITSECPC_REPLAY_DIR")
            .ok()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        if let Some(dir) = &replay_dir {
            metrics::set(REPLAY_BYTES, "", replay_bytes(dir) as usize);
        }
        RaceTunnel {
            ip,
            first: first_port,
            table: Arc::new(Mutex::new(Table {
                capture,
                replay_dir,
                map_feed: crate::server::switched_on("SPLITSECPC_MAP_FEED"),
                hosted_tracks: HashMap::new(),
                ip: Some(ip),
                first: first_port,
                ..Table::default()
            })),
        }
    }

    /// The live hub this tunnel publishes decoded races into.
    pub fn live_hub(&self) -> Arc<crate::live::LiveHub> {
        Arc::clone(&self.table.lock().expect("tunnel lock").live)
    }

    /// The accounts store, for recording matches and their replay files.
    pub fn set_accounts(&mut self, accounts: Arc<dyn Accounts>) {
        let mut table = self.table.lock().expect("tunnel lock");
        table.accounts = Some(Arc::clone(&accounts));
        for fake in table.fakes.values_mut() {
            fake.set_accounts(Some(Arc::clone(&accounts)));
        }
    }

    /// Answers ports to and from `pid` with the stand-in station instead of
    /// forwarding them (`SPLITSECPC_STANDIN_PEER`).
    pub fn enable_fake_station(&mut self, pid: u32, name: &str) {
        let mut table = self.table.lock().expect("tunnel lock");
        let mut fake = crate::fakestation::FakeStation::new(pid, name);
        fake.set_accounts(table.accounts.clone());
        table.fakes.insert(pid, fake);
        log_info!("Race tunnel: stand-in station PID {pid} ({name}) answering its ports");
    }

    /// Answers ports with a seat-warmer host station: it pre-hosts a public
    /// lobby and leaves after a real guest has synced and stayed.
    pub fn enable_seat_warmer(
        &mut self,
        pid: u32,
        name: &str,
        config: crate::fakestation::SeatWarmerConfig,
    ) {
        let mut table = self.table.lock().expect("tunnel lock");
        table.fakes.insert(
            pid,
            crate::fakestation::FakeStation::new_seat_warmer(pid, name, config),
        );
        log_info!(
            "Race tunnel: seat-warmer station PID {pid} ({name}) hosting mode {} track {}",
            config.mode,
            config.track
        );
    }

    pub fn is_seat_warmer(&self, pid: u32) -> bool {
        let table = self.table.lock().expect("tunnel lock");
        table
            .fakes
            .get(&pid)
            .is_some_and(|fake| fake.is_seat_warmer())
    }

    /// The seat-warmer station that has finished its stay and is ready to
    /// leave its lobby, if any.
    pub fn seat_warmer_ready(&self) -> Option<u32> {
        let table = self.table.lock().expect("tunnel lock");
        table
            .fakes
            .values()
            .find(|fake| fake.is_seat_warmer() && fake.seat_warmer_ready())
            .map(|fake| fake.pid())
    }

    /// Retires a seat-warmer station: sends PRUDP DISCONNECT to its guest(s),
    /// drops its fake station and frees its tunnel ports.
    pub fn retire_seat_warmer(&mut self, pid: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        let outs = table
            .fakes
            .get_mut(&pid)
            .map(|fake| fake.leave_seat_warmer(Instant::now()))
            .unwrap_or_default();
        if !outs.is_empty() {
            send_fake_outs(&mut table, pid, outs);
        }
        table.fakes.remove(&pid);
        table.players.remove(&pid);
        table.remote_players.remove(&pid);
        table.active.remove(&pid);
        table.ports.retain(|key, _| key.0 != pid && key.1 != pid);
        log_info!("Race tunnel: retired seat-warmer station PID {pid}");
    }

    /// Starts recording a race whose DB row was just created.
    pub fn start_match(&mut self, id: Uuid, participants: &[u32], info: MatchInfo) {
        let accounts = self.table.lock().expect("tunnel lock").accounts.clone();
        let mut table = self.table.lock().expect("tunnel lock");
        let replay = table.replay_dir.as_deref().and_then(|dir| {
            match ReplayFile::create(dir, id, participants) {
                Ok(file) => Some(file),
                Err(error) => {
                    log_warn!("Match history: cannot create the replay file: {error}");
                    None
                }
            }
        });
        let mut setup = None;
        let mut difficulty = None;
        let mut players = HashMap::new();
        for &pid in participants {
            let pending = table.pending.remove(&pid).unwrap_or_default();
            if setup.is_none() {
                setup = pending.setup.filter(|&setup| valid_setup(setup));
                difficulty = pending.difficulty;
            }
            players.insert(pid, pending.car);
            table.active.insert(pid, id);
        }
        let mut updates = Vec::new();
        if let Some((mode, track)) = setup {
            updates.push(MatchUpdate::Track(id, mode, track));
        }
        for (&pid, car) in &players {
            if let Some(car) = car {
                updates.push(MatchUpdate::Car(id, pid, car.clone()));
            }
        }
        let replay_name = replay.as_ref().map(|file| file.name.clone());
        let now = Instant::now();
        table.matches.insert(
            id,
            ActiveMatch {
                session: id,
                info: Some(info),
                players,
                setup,
                next_setup: None,
                difficulty,
                next_difficulty: None,
                stamps: Stamps::default(),
                started: now,
                last: now,
                last_cars: now,
                ended: false,
                cars: 0,
                replay,
                live_seen: Default::default(),
                live_last: Default::default(),
                live_last_node: Default::default(),
                live_anchor: None,
                frames_buf: Vec::new(),
                events_buf: Vec::new(),
                event_keys: Default::default(),
                powers: Default::default(),
                senders: participants.to_vec(),
                parity: Default::default(),
                order: Default::default(),
                local: Default::default(),
                room: None,
                slot_cars: Default::default(),
                cars_cache: Vec::new(),
                models: Default::default(),
            },
        );
        table.live.begin(
            id,
            setup.map(|(_, track)| track),
            info.mode.or(setup.map(|(mode, _)| mode)),
            info.visibility,
        );
        drop(table);
        if let Some(accounts) = accounts {
            for update in updates {
                let result = match update {
                    MatchUpdate::Track(id, mode, track) => accounts.match_track(id, mode, track),
                    MatchUpdate::Car(id, pid, car) => accounts.match_car(id, pid, &car),
                    MatchUpdate::Ai(id, seed, difficulty) => {
                        accounts.match_ai(id, seed, difficulty)
                    }
                };
                if let Err(error) = result {
                    log_warn!("Match history: {error}");
                }
            }
        }
        log_info!(
            "Match history: started match {id} with {} players{}",
            participants.len(),
            replay_name
                .map(|name| format!(", replay {name}"))
                .unwrap_or_default()
        );
    }

    /// Adds a player who joined the lobby after the launch.
    pub fn add_player(&mut self, session: Uuid, pid: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        let id = table
            .matches
            .iter()
            .find(|(_, active)| active.session == session)
            .map(|(&id, _)| id);
        if let Some(id) = id {
            if let Some(active) = table.matches.get_mut(&id) {
                active.players.entry(pid).or_insert(None);
                table.active.insert(pid, id);
            }
        }
    }

    /// Ends a session: flushes every race it started and stores its hash. A
    /// race that never carried a car update is dropped instead of being kept
    /// as an empty match; opening a lobby is not a race.
    pub fn end_match(&mut self, session: Uuid) {
        let mut table = self.table.lock().expect("tunnel lock");
        let ids: Vec<Uuid> = table
            .matches
            .iter()
            .filter(|(_, active)| active.session == session)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            table.end_race(id);
        }
    }

    pub fn ip(&self) -> Ipv4Addr {
        self.ip
    }

    pub fn ports(&self) -> usize {
        self.table.lock().expect("tunnel lock").ports.len()
    }

    /// Where `pid` is signed in from. Without it they have no tunnel.
    pub fn set_player(&mut self, pid: u32, address: SocketAddr) {
        let mut table = self.table.lock().expect("tunnel lock");
        if table.players.insert(pid, address) == Some(address) {
            return;
        }
        log_debug!("Race tunnel: PID {pid} is at {address}");
        // They have moved.
        for (key, port) in &mut table.ports {
            if key.0 == pid {
                port.seen = None;
            }
        }
    }

    /// The stand-in stations now in one lobby: pair them so they hold the
    /// guest-guest session a room with three or more stations has, and
    /// drop the sessions of any that left. The tunnel's ports also tell
    /// each fake whom it serves (the URL it is announced by).
    pub fn set_standin_peers(&mut self, present: &[u32]) {
        {
            let mut table = self.table.lock().expect("tunnel lock");
            let fakes: Vec<u32> = table.fakes.keys().copied().collect();
            for &pid in present {
                if let Some(fake) = table.fakes.get_mut(&pid) {
                    for other in &fakes {
                        if *other != pid && !present.contains(other) {
                            fake.forget_peer(*other);
                        }
                    }
                }
            }
        }
        for (index, &a) in present.iter().enumerate() {
            for &b in &present[index + 1..] {
                if let Err(error) = self.port(a, b) {
                    log_warn!("Race tunnel: pairing stand-ins {a} and {b} failed: {error}");
                }
                if let Err(error) = self.port(b, a) {
                    log_warn!("Race tunnel: pairing stand-ins {b} and {a} failed: {error}");
                }
            }
        }
    }

    /// Opens the ports between a hosted lobby's guest and its stand-in, and
    /// tells the fake host the URL the guest reaches the stand-in on.
    pub fn host_standin(&mut self, seat: u32, standin: u32, guest: u32) {
        {
            let mut table = self.table.lock().expect("tunnel lock");
            if let Some(track) = table.fakes.get(&seat).and_then(|fake| fake.seat_track()) {
                table.hosted_tracks.insert(guest, track);
                if let Some(fake) = table.fakes.get_mut(&standin) {
                    fake.set_hosted_track(track);
                }
            }
        }
        // A session the stand-in still holds with this player is from an
        // earlier join: it would go on pinging that and never greet them.
        if let Some(fake) = self
            .table
            .lock()
            .expect("tunnel lock")
            .fakes
            .get_mut(&standin)
        {
            fake.forget_peer(guest);
        }
        match self.port(guest, standin) {
            Ok(port) => {
                let url = format!("prudp:/address={};port={port}", self.ip);
                let mut table = self.table.lock().expect("tunnel lock");
                if let Some(fake) = table.fakes.get_mut(&seat) {
                    fake.host_link(guest, standin, url.clone());
                    fake.host_other(standin, url);
                }
            }
            Err(error) => {
                log_warn!(
                    "Race tunnel: pairing PID {guest} with stand-in {standin} failed: {error}"
                );
            }
        }
    }

    /// Whether the lobby `seat` hosts is between races.
    pub fn host_in_lobby(&self, seat: u32) -> bool {
        let table = self.table.lock().expect("tunnel lock");
        table
            .fakes
            .get(&seat)
            .is_none_or(|fake| fake.host_in_lobby())
    }

    /// The stand-in leaves a hosted lobby that has real players enough.
    pub fn host_standin_left(&mut self, seat: u32, standin: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        let outs = table
            .fakes
            .get_mut(&standin)
            .map(|fake| fake.leave_lobby(Instant::now()))
            .unwrap_or_default();
        if !outs.is_empty() {
            send_fake_outs(&mut table, standin, outs);
        }
        if let Some(fake) = table.fakes.get_mut(&seat) {
            fake.forget_peer(standin);
        }
        table
            .entered
            .retain(|key, _| key.0 != standin && key.1 != standin);
    }

    /// Opens the ports between two real guests of a hosted lobby, and tells
    /// the fake host the URL each reaches the other on.
    pub fn host_guest(&mut self, seat: u32, other: u32, guest: u32) {
        for (viewer, to) in [(guest, other), (other, guest)] {
            match self.port(viewer, to) {
                Ok(port) => {
                    let url = format!("prudp:/address={};port={port}", self.ip);
                    let mut table = self.table.lock().expect("tunnel lock");
                    if let Some(fake) = table.fakes.get_mut(&seat) {
                        fake.host_link(viewer, to, url);
                    }
                }
                Err(error) => {
                    log_warn!("Race tunnel: pairing PID {viewer} with PID {to} failed: {error}");
                }
            }
        }
    }

    pub fn take_gone_guests(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.table.lock().expect("tunnel lock").gone_guests)
    }

    /// Drops the sessions a hosted lobby's stations had with a guest.
    pub fn host_guest_left(&mut self, stations: &[u32], guest: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        table.hosted_tracks.remove(&guest);
        for station in stations {
            if let Some(fake) = table.fakes.get_mut(station) {
                fake.forget_peer(guest);
            }
            table.entered.remove(&(guest, *station));
        }
    }

    /// Drops a stand-in station's peer sessions (its ports stay
    /// open, answering probes: see `matchmaking`).
    pub fn forget_standin(&mut self, pid: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        if let Some(fake) = table.fakes.get_mut(&pid) {
            fake.clear_peers();
        }
        table.entered.retain(|key, _| key.1 != pid);
    }

    /// Frees every port to or from a player who has gone.
    pub fn forget(&mut self, pid: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        table.players.remove(&pid);
        table.remote_players.remove(&pid);
        table.active.remove(&pid);
        // Each port's thread then closes it.
        table.ports.retain(|key, _| key.0 != pid && key.1 != pid);
        table.entered.retain(|key, _| key.0 != pid && key.1 != pid);
        table.peer_ids.retain(|key, _| key.0 != pid);
        for fake in table.fakes.values_mut() {
            fake.forget_peer(pid);
        }
    }

    /// Tells the tunnel about a peer server's player (`SPLITSECPC_PEERS`)
    /// and where its station URLs say its game is, so that a stand-in
    /// station can be opened to it.
    pub fn add_peer_player(&mut self, pid: u32, urls: &[String]) {
        let mut table = self.table.lock().expect("tunnel lock");
        let addresses: Vec<SocketAddr> = urls.iter().filter_map(|url| url_address(url)).collect();
        if table
            .remote_players
            .get(&pid)
            .is_some_and(|old| *old != addresses)
        {
            // The game moved to another UDP port (or another lobby on the
            // same account): forget where the old socket sent from, so the
            // next datagram goes to the freshly registered station URL.
            for (key, port) in table.ports.iter_mut() {
                if key.0 == pid || key.1 == pid {
                    port.seen = None;
                }
            }
        }
        table.remote_players.insert(pid, addresses);
    }

    /// The station URL on which a peer server's game (`viewer`) reaches the
    /// stand-in station `target`: a tunnel port the stand-in answers, the
    /// address its shadow registers on the peer.
    pub fn peer_station(&mut self, viewer: u32, target: u32) -> io::Result<String> {
        let port = self.port(viewer, target)?;
        Ok(format!(
            "prudp:/address={};port={port};sid=15;type=3",
            self.ip
        ))
    }

    /// Records the PID a peer server knows a player or stand-in of ours by.
    pub fn set_peer_id(&mut self, pid: u32, peer: usize, remote: u32) {
        let mut table = self.table.lock().expect("tunnel lock");
        table.peer_ids.insert((pid, peer), remote);
        if let Some(fake) = table.fakes.get_mut(&pid) {
            fake.set_peer_id(peer, remote);
        }
    }

    /// The station URL of the shared port of `target`, a player or stand-in
    /// of ours, which any peer player may reach.
    pub fn peer_entry(&mut self, target: u32) -> io::Result<String> {
        let port = self.open(ANY_PEER, target)?;
        Ok(format!(
            "prudp:/address={};port={port};sid=15;type=3",
            self.ip
        ))
    }

    /// Ends every match still in progress, so a graceful stop flushes its
    /// replay files and records their hashes.
    pub fn finish_matches(&mut self) {
        let mut table = self.table.lock().expect("tunnel lock");
        let ids: Vec<Uuid> = table.matches.keys().copied().collect();
        for id in ids {
            table.end_race(id);
        }
    }

    /// The players and the ports in use, to reopen after a restart.
    pub fn save(&self) -> Vec<u8> {
        let table = self.table.lock().expect("tunnel lock");
        let mut w = Writer::default().u32(table.players.len() as u32);
        for (&pid, address) in &table.players {
            w = w.u32(pid).string(&address.to_string());
        }
        w = w.u32(table.ports.len() as u32);
        for (&(viewer, target), port) in &table.ports {
            let seen = port.seen.map(|a| a.to_string()).unwrap_or_default();
            w = w.u32(viewer).u32(target).u16(port.number).string(&seen);
        }
        // The stand-in stations: their whole sessions, since the games
        // that were talking to them keep their side of the handshake
        // across a restart (see `FakeStation::save`).
        let now = Instant::now();
        w = w.u32(table.fakes.len() as u32);
        for fake in table.fakes.values() {
            w = w.buffer(&fake.save(now));
        }
        w.0
    }

    pub fn restore(&mut self, data: &[u8]) -> Option<()> {
        let mut r = Reader(data);
        for _ in 0..r.u32()? {
            let (pid, address) = (r.u32()?, r.string()?.parse().ok()?);
            self.set_player(pid, address);
        }
        for _ in 0..r.u32()? {
            let (viewer, target, number) = (r.u32()?, r.u32()?, r.u16()?);
            let seen = r.string()?.parse().ok();
            let mut table = self.table.lock().expect("tunnel lock");
            if let Err(error) = self.bind(&mut table, (viewer, target), number) {
                log_warn!("Race tunnel: reopening port {number} failed: {error}");
                continue;
            }
            table.ports.get_mut(&(viewer, target))?.seen = seen;
        }
        for _ in 0..r.u32()? {
            let saved = r.buffer()?;
            let mut fake = crate::fakestation::FakeStation::restore(saved)?;
            let pid = fake.pid();
            let mut table = self.table.lock().expect("tunnel lock");
            fake.set_accounts(table.accounts.clone());
            table.fakes.insert(pid, fake);
        }
        Some(())
    }

    /// The port on which `viewer` reaches `target`, opening both directions.
    pub fn port(&mut self, viewer: u32, target: u32) -> io::Result<u16> {
        self.open(target, viewer)?;
        let number = self.open(viewer, target)?;
        // A port to the stand-in station: tell it whom it serves, with the
        // URL the real player was given for it.
        let mut table = self.table.lock().expect("tunnel lock");
        let fake_pid = [viewer, target]
            .into_iter()
            .find(|pid| table.fakes.contains_key(pid));
        if let Some(fake_pid) = fake_pid {
            let real = if viewer == fake_pid { target } else { viewer };
            // A stand-in's peer may be another stand-in in the same room:
            // there is no socket behind it, so any address will do (its
            // traffic is delivered in this process).
            let addr = table
                .players
                .get(&real)
                .copied()
                .or_else(|| {
                    table
                        .remote_players
                        .get(&real)
                        .and_then(|addresses| addresses.first().copied())
                })
                .or_else(|| {
                    table
                        .fakes
                        .contains_key(&real)
                        .then_some(SocketAddr::from(([0, 0, 0, 0], 0)))
                });
            let url = table
                .ports
                .get(&(real, fake_pid))
                .map(|port| format!("prudp:/address={};port={}", self.ip, port.number))
                .unwrap_or_default();
            let is_standin = table.fakes.contains_key(&real);
            let to_seat_warmer = table
                .fakes
                .get(&real)
                .is_some_and(|fake| fake.is_seat_warmer());
            let host = table
                .fakes
                .get(&fake_pid)
                .is_some_and(|fake| fake.is_seat_warmer());
            if let Some(fake) = table.fakes.get_mut(&fake_pid) {
                if host {
                    fake.want_guest(real, addr, url);
                } else if is_standin && !to_seat_warmer {
                    fake.want_station_peer(real, addr, url);
                } else {
                    fake.want_peer(real, addr, url);
                }
            }
        }
        Ok(number)
    }

    /// Whom `viewer` means by one of our ports.
    pub fn target(&self, viewer: u32, number: u16) -> Option<u32> {
        let table = self.table.lock().expect("tunnel lock");
        table
            .ports
            .iter()
            .find(|(key, port)| key.0 == viewer && port.number == number)
            .map(|(key, _)| key.1)
    }

    fn open(&mut self, viewer: u32, target: u32) -> io::Result<u16> {
        let mut table = self.table.lock().expect("tunnel lock");
        if let Some(port) = table.ports.get(&(viewer, target)) {
            return Ok(port.number);
        }
        let known = |pid: u32| {
            table.players.contains_key(&pid)
                || table.fakes.contains_key(&pid)
                || table.remote_players.contains_key(&pid)
        };
        let shared = viewer == ANY_PEER;
        // A shared port is registered before its player is known here.
        if !(shared || known(viewer) && known(target)) {
            return Err(io::Error::other("a player is not signed in"));
        }
        // The shared ports are one per player, not one viewer's.
        if !shared && table.ports.keys().filter(|key| key.0 == viewer).count() >= MAX_PORTS_EACH {
            return Err(io::Error::other("a player has too many tunnel ports"));
        }
        // A port just freed may not be closed yet: then the next one will do.
        let end = self.first.saturating_add(MAX_PORTS);
        for number in self.first..end {
            if table.ports.values().all(|port| port.number != number)
                && self.bind(&mut table, (viewer, target), number).is_ok()
            {
                log_info!("Race tunnel: port {number} carries PID {viewer} to PID {target}");
                return Ok(number);
            }
        }
        Err(io::Error::other("no tunnel port left"))
    }

    fn bind(&self, table: &mut Table, key: (u32, u32), number: u16) -> io::Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, number))?;
        socket.set_read_timeout(Some(CHECK))?;
        let receiver = socket.try_clone()?;
        table.ports.insert(
            key,
            Port {
                socket,
                number,
                seen: None,
                packets: 0,
                packet_limit: Buckets::new(PACKETS, PACKETS),
                byte_limit: Buckets::new(BYTES, BYTES),
            },
        );
        let shared = Arc::clone(&self.table);
        thread::spawn(move || forward(receiver, shared, key, number));
        Ok(())
    }
}

impl RaceTunnel {
    /// The signed-in players it knows, and where from.
    pub fn players(&self) -> Vec<(u32, SocketAddr)> {
        let table = self.table.lock().expect("tunnel lock");
        let mut players: Vec<_> = table.players.iter().map(|(&pid, &a)| (pid, a)).collect();
        players.sort_unstable();
        players
    }

    /// The sessions (lobby launches) it is recording.
    pub fn sessions(&self) -> Vec<Uuid> {
        let table = self.table.lock().expect("tunnel lock");
        let mut sessions: Vec<Uuid> = table.matches.values().map(|m| m.session).collect();
        sessions.sort_unstable();
        sessions.dedup();
        sessions
    }

    /// The stand-in stations it answers for (account PIDs).
    /// The peer servers' players the tunnel currently knows.
    pub fn remote_players(&self) -> Vec<u32> {
        let table = self.table.lock().expect("tunnel lock");
        let mut pids: Vec<u32> = table.remote_players.keys().copied().collect();
        pids.sort_unstable();
        pids
    }

    pub fn fakes(&self) -> Vec<u32> {
        let table = self.table.lock().expect("tunnel lock");
        let mut fakes: Vec<u32> = table.fakes.keys().copied().collect();
        fakes.sort_unstable();
        fakes
    }

    /// When the race still under way will count as over (`RACE_END_GAP`
    /// after its last car update, if nothing more comes); `None` when no car
    /// is racing. For a stop that waits for races to finish.
    pub fn racing_until(&self) -> Option<Instant> {
        let table = self.table.lock().expect("tunnel lock");
        let now = Instant::now();
        table
            .matches
            .values()
            .filter(|m| m.cars > 0 && !m.ended)
            .map(|m| m.last_cars + RACE_END_GAP)
            .filter(|&until| until > now)
            .max()
    }
}

/// What the lobby asks of a race tunnel: the one in this process, or the
/// tunnels process over its control connection (`tunnelcontrol.rs`).
pub trait RaceTunnels: Send {
    fn ip(&self) -> Ipv4Addr;
    fn set_player(&mut self, pid: u32, address: SocketAddr);
    fn forget(&mut self, pid: u32);
    fn port(&mut self, viewer: u32, target: u32) -> io::Result<u16>;
    fn target(&mut self, viewer: u32, number: u16) -> Option<u32>;
    fn start_match(&mut self, id: Uuid, participants: &[u32], info: MatchInfo);
    fn add_player(&mut self, session: Uuid, pid: u32);
    /// Answers ports to and from `pid` with a stand-in station instead of
    /// forwarding them (in this process, or in the tunnels process over its
    /// control connection).
    fn enable_fake_station(&mut self, _pid: u32, _name: &str) {}
    /// A seat-warmer host station: it owns a pre-hosted public lobby.
    fn enable_seat_warmer(
        &mut self,
        _pid: u32,
        _name: &str,
        _config: crate::fakestation::SeatWarmerConfig,
    ) {
    }
    /// The seat-warmer station ready to leave its lobby, if any.
    fn seat_warmer_ready(&mut self) -> Option<u32> {
        None
    }
    /// Sends DISCONNECT from a seat-warmer station and removes its fake
    /// station and ports.
    fn retire_seat_warmer(&mut self, _pid: u32) {}
    /// Drops a stand-in station's peer sessions, for when it leaves
    /// its last lobby.
    fn forget_standin(&mut self, _pid: u32) {}
    /// The stand-in stations now in one lobby: they are stations to
    /// each other, so they hold the guest-guest session a room with
    /// three or more stations has. Stand-ins no longer listed have
    /// their sessions dropped.
    fn set_standin_peers(&mut self, _present: &[u32]) {}
    /// `guest` joined the lobby `seat` hosts, where `standin` already is.
    fn host_standin(&mut self, _seat: u32, _standin: u32, _guest: u32) {}
    /// Whether the lobby `seat` hosts is between races.
    fn host_in_lobby(&self, _seat: u32) -> bool {
        true
    }
    /// `standin` leaves the lobby `seat` hosts.
    fn host_standin_left(&mut self, _seat: u32, _standin: u32) {}
    /// Two real guests, `guest` the newcomer, are in a lobby `seat` hosts.
    fn host_guest(&mut self, _seat: u32, _other: u32, _guest: u32) {}
    /// `guest` left a hosted lobby; `stations` are the ones still in it.
    fn host_guest_left(&mut self, _stations: &[u32], _guest: u32) {}
    /// Guests a hosted lobby's host has given up on since the last call.
    fn take_gone_guests(&mut self) -> Vec<u32> {
        Vec::new()
    }
    /// A peer server's player and where its station URLs say its game is.
    fn add_peer_player(&mut self, _pid: u32, _urls: &[String]) {}
    /// The station URL on which a peer server's game reaches a stand-in.
    /// The PID a peer server knows the stand-in `standin` by.
    fn set_peer_id(&mut self, _standin: u32, _peer: usize, _remote: u32) {}
    /// The URL of the stand-in `target`'s port for any peer player.
    fn peer_entry(&mut self, _target: u32) -> io::Result<String> {
        Err(io::Error::other("no tunnel port for peers"))
    }
    fn peer_station(&mut self, _viewer: u32, _target: u32) -> io::Result<String> {
        Err(io::Error::other("this tunnel has no peer stations"))
    }
    fn end_match(&mut self, session: Uuid);
    /// Ports in use, when this process can count them.
    fn ports(&self) -> Option<usize>;
    /// What to keep in the lobby's saved state across its restart.
    fn save(&self) -> Vec<u8>;
    fn restore(&mut self, data: &[u8]) -> Option<()>;
    /// Called when the lobby stops: a tunnel in this process ends its matches
    /// with it; a separate one goes on.
    fn lobby_stopping(&mut self);
    /// Called once the lobby has restored its state, to bring a separate
    /// tunnels process in step at once.
    fn connect(&mut self) {}
}

impl RaceTunnels for RaceTunnel {
    fn ip(&self) -> Ipv4Addr {
        RaceTunnel::ip(self)
    }
    fn set_player(&mut self, pid: u32, address: SocketAddr) {
        RaceTunnel::set_player(self, pid, address);
    }
    fn forget(&mut self, pid: u32) {
        RaceTunnel::forget(self, pid);
    }
    fn port(&mut self, viewer: u32, target: u32) -> io::Result<u16> {
        RaceTunnel::port(self, viewer, target)
    }
    fn target(&mut self, viewer: u32, number: u16) -> Option<u32> {
        RaceTunnel::target(self, viewer, number)
    }
    fn start_match(&mut self, id: Uuid, participants: &[u32], info: MatchInfo) {
        RaceTunnel::start_match(self, id, participants, info);
    }
    fn add_player(&mut self, session: Uuid, pid: u32) {
        RaceTunnel::add_player(self, session, pid);
    }
    fn enable_fake_station(&mut self, pid: u32, name: &str) {
        RaceTunnel::enable_fake_station(self, pid, name);
    }
    fn enable_seat_warmer(
        &mut self,
        pid: u32,
        name: &str,
        config: crate::fakestation::SeatWarmerConfig,
    ) {
        RaceTunnel::enable_seat_warmer(self, pid, name, config);
    }
    fn seat_warmer_ready(&mut self) -> Option<u32> {
        RaceTunnel::seat_warmer_ready(self)
    }
    fn retire_seat_warmer(&mut self, pid: u32) {
        RaceTunnel::retire_seat_warmer(self, pid);
    }
    fn forget_standin(&mut self, pid: u32) {
        RaceTunnel::forget_standin(self, pid);
    }
    fn set_standin_peers(&mut self, present: &[u32]) {
        RaceTunnel::set_standin_peers(self, present);
    }
    fn host_standin(&mut self, seat: u32, standin: u32, guest: u32) {
        RaceTunnel::host_standin(self, seat, standin, guest);
    }
    fn host_in_lobby(&self, seat: u32) -> bool {
        RaceTunnel::host_in_lobby(self, seat)
    }
    fn host_standin_left(&mut self, seat: u32, standin: u32) {
        RaceTunnel::host_standin_left(self, seat, standin);
    }
    fn host_guest(&mut self, seat: u32, other: u32, guest: u32) {
        RaceTunnel::host_guest(self, seat, other, guest);
    }
    fn host_guest_left(&mut self, stations: &[u32], guest: u32) {
        RaceTunnel::host_guest_left(self, stations, guest);
    }
    fn take_gone_guests(&mut self) -> Vec<u32> {
        RaceTunnel::take_gone_guests(self)
    }
    fn add_peer_player(&mut self, pid: u32, urls: &[String]) {
        RaceTunnel::add_peer_player(self, pid, urls);
    }
    fn set_peer_id(&mut self, standin: u32, peer: usize, remote: u32) {
        RaceTunnel::set_peer_id(self, standin, peer, remote);
    }
    fn peer_entry(&mut self, target: u32) -> io::Result<String> {
        RaceTunnel::peer_entry(self, target)
    }
    fn peer_station(&mut self, viewer: u32, target: u32) -> io::Result<String> {
        RaceTunnel::peer_station(self, viewer, target)
    }
    fn end_match(&mut self, session: Uuid) {
        RaceTunnel::end_match(self, session);
    }
    fn ports(&self) -> Option<usize> {
        Some(RaceTunnel::ports(self))
    }
    fn save(&self) -> Vec<u8> {
        RaceTunnel::save(self)
    }
    fn restore(&mut self, data: &[u8]) -> Option<()> {
        RaceTunnel::restore(self, data)
    }
    fn lobby_stopping(&mut self) {
        self.finish_matches();
    }
}

/// A hosted lobby counts down the moment its stand-in, which the game
/// connects to last, sends a player the lobby: with three in it and no start
/// time the game shows 1004.
fn start_shown_lobbies(table: &mut Table) {
    let shown: Vec<u32> = table
        .fakes
        .values()
        .filter(|fake| !fake.is_seat_warmer())
        .flat_map(|fake| fake.lobbies_shown())
        .collect();
    let mut started = Vec::new();
    for (&seat, fake) in table.fakes.iter_mut().filter(|(_, f)| f.is_seat_warmer()) {
        for &player in &shown {
            if fake.lobby_shown(player) {
                started.push(seat);
            }
        }
    }
    for seat in started {
        if let Some(fake) = table.fakes.get_mut(&seat) {
            let outs = fake.tick(Instant::now());
            send_fake_outs(table, seat, outs);
        }
    }
}

/// Sends what the stand-in station produced, each datagram through the
/// port it shares with its destination player.
fn send_fake_outs(table: &mut Table, fake_pid: u32, outs: Vec<crate::fakestation::Out>) {
    // Two stand-ins in one room are stations to each other, but neither
    // has a socket the other could reach: deliver inside this process,
    // then carry what the receiver produced (bounded, in case two fakes
    // talk each other into a loop).
    // Whatever a station produces goes out from its own port, not from that
    // of the station whose datagram set it off: a game ignores a car sent by
    // a station that does not own it.
    let mut pending = vec![(fake_pid, outs)];
    let mut delivered = 0usize;
    while let Some((from_pid, outs)) = pending.pop() {
        for (dest, datagram) in outs {
            if table.fakes.contains_key(&dest) {
                if delivered >= 512 {
                    log_warn!("Stand-in: dropping fake-to-fake traffic after 512 datagrams");
                    continue;
                }
                delivered += 1;
                let mut reply = Vec::new();
                if let Some(fake) = table.fakes.get_mut(&dest) {
                    log_debug!(
                        "Stand-in in to PID {dest} from {}: {} bytes",
                        from_pid,
                        datagram.len()
                    );
                    reply = fake.on_datagram(
                        from_pid,
                        SocketAddr::from(([0, 0, 0, 0], 0)),
                        &datagram,
                        Instant::now(),
                    );
                }
                pending.push((dest, reply));
                continue;
            }
            // Send from the port whose number the destination was given as the
            // stand-in's address (as forwarded traffic between real players
            // does): a probe reply from any other source port is not accepted
            // as an answer to the probe that was sent to the stand-in's port.
            // The destination is the peer socket the player sent its probes
            // and SYNs from to that same port, not its secure-connection
            // address (a different UDP port of the same game, which discards
            // what arrives there).
            if let (Some(&address), Some(port)) = (
                table.entered.get(&(dest, from_pid)),
                table.ports.get(&(ANY_PEER, from_pid)),
            ) {
                let result = port.socket.send_to(&datagram, address);
                if let Err(error) = &result {
                    log_warn!("Stand-in: sending to PID {dest} failed: {error}");
                }
                metrics::sent(metrics::RACE_TUNNEL, &result);
                continue;
            }
            let own = table.ports.get(&(dest, from_pid));
            let back = table.ports.get(&(from_pid, dest));
            let (Some(port), destination) = (own.or(back), {
                let peer = own.and_then(|port| port.seen);
                peer.or_else(|| back.and_then(|port| port.seen))
                    .or_else(|| table.players.get(&dest).copied())
                    .or_else(|| {
                        table
                            .remote_players
                            .get(&dest)
                            .and_then(|a| a.first().copied())
                    })
            }) else {
                log_debug!(
                    "Stand-in: no tunnel port to PID {dest}; dropping {} bytes",
                    datagram.len()
                );
                continue;
            };
            match destination {
                Some(address) => {
                    // Byte-level record of what the stand-in sends (debug log
                    // only), for diffing against a real joiner's packets.
                    log_debug!(
                        "Stand-in out to PID {dest} via port {} to {address}: {}",
                        port.number,
                        datagram
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>()
                    );
                    let result = port.socket.send_to(&datagram, address);
                    if let Err(error) = &result {
                        log_warn!("Stand-in: sending to PID {dest} failed: {error}");
                    }
                    metrics::sent(metrics::RACE_TUNNEL, &result);
                }
                None => log_debug!("Stand-in: PID {dest} has no known address; dropping datagram"),
            }
        }
    }
}

/// Runs until the port is freed, which closes the socket.
/// The port on which `viewer` reaches `target`, opening it (and spawning its
/// forward thread) if needed. Mirrors `RaceTunnel::open` for the forward
/// path, which has only the table; `None` when either player is not signed
/// in or no port is left.
fn ensure_pair_port(
    table: &mut Table,
    shared: &Arc<Mutex<Table>>,
    viewer: u32,
    target: u32,
) -> Option<u16> {
    if let Some(port) = table.ports.get(&(viewer, target)) {
        return Some(port.number);
    }
    let known = |pid: u32| {
        table.players.contains_key(&pid)
            || table.fakes.contains_key(&pid)
            || table.remote_players.contains_key(&pid)
    };
    if !known(viewer) || !known(target) {
        return None;
    }
    if table.ports.keys().filter(|key| key.0 == viewer).count() >= MAX_PORTS_EACH {
        return None;
    }
    let end = table.first.saturating_add(MAX_PORTS);
    for number in table.first..end {
        if table.ports.values().all(|port| port.number != number) {
            let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, number)) else {
                continue;
            };
            if socket.set_read_timeout(Some(CHECK)).is_err() {
                continue;
            }
            let Ok(receiver) = socket.try_clone() else {
                continue;
            };
            table.ports.insert(
                (viewer, target),
                Port {
                    socket,
                    number,
                    seen: None,
                    packets: 0,
                    packet_limit: Buckets::new(PACKETS, PACKETS),
                    byte_limit: Buckets::new(BYTES, BYTES),
                },
            );
            let shared = Arc::clone(shared);
            thread::spawn(move || forward(receiver, shared, (viewer, target), number));
            return Some(number);
        }
    }
    None
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn replace_all(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut at = 0;
    while at + needle.len() <= haystack.len() {
        if &haystack[at..at + needle.len()] == needle {
            out.extend_from_slice(replacement);
            at += needle.len();
        } else {
            out.push(haystack[at]);
            at += 1;
        }
    }
    out.extend_from_slice(&haystack[at..]);
    out
}

/// One NetZ payload with `needle` retargeted, rebuilt with the same framing,
/// or `None` (leave the datagram alone) when it is not whole: a rewrite must
/// never corrupt framing. Bundles retarget inside each message; single
/// packets (the address relays of type 0x15 carry station addresses too)
/// retarget in the body as a whole.
fn rewrite_netz(payload: &[u8], needle: &[u8], replacement: &[u8]) -> Option<Vec<u8>> {
    if payload.len() < 6 {
        return None;
    }
    if u32::from_le_bytes(payload[..4].try_into().ok()?) as usize + 5 != payload.len() {
        return None;
    }
    if crate::prudp::checksum_with(0, &payload[..payload.len() - 1]) != payload[payload.len() - 1] {
        return None;
    }
    let body = &payload[5..payload.len() - 1];
    let body = if payload[4] == 0x0F {
        let mut messages: Vec<Vec<u8>> = Vec::new();
        let mut at = 0;
        loop {
            if at + 4 > body.len() {
                return None;
            }
            let len = u32::from_le_bytes(body[at..at + 4].try_into().ok()?) as usize;
            at += 4;
            if len == 0 {
                break;
            }
            if at + len > body.len() {
                return None;
            }
            messages.push(replace_all(&body[at..at + len], needle, replacement));
            at += len;
        }
        if at != body.len() {
            return None;
        }
        let mut rebuilt = Vec::new();
        for message in &messages {
            rebuilt.extend_from_slice(&(message.len() as u32).to_le_bytes());
            rebuilt.extend_from_slice(message);
        }
        rebuilt.extend_from_slice(&0u32.to_le_bytes());
        rebuilt
    } else {
        replace_all(body, needle, replacement)
    };
    let mut out = Vec::with_capacity(body.len() + 6);
    out.extend_from_slice(&((body.len() + 1) as u32).to_le_bytes());
    out.push(payload[4]);
    out.extend_from_slice(&body);
    let sum = crate::prudp::checksum_with(0, &out);
    out.push(sum);
    Some(out)
}

/// Station data naming the player on this host (their signed-in address is
/// this tunnel's own IP, port 9103) by that direct address is retargeted to
/// the tunnel port the receiver reaches them on, so the receiver's game
/// opens the session through the tunnel instead of directly: games ignore
/// direct sessions from peers they have no station for yet, and this player
/// never gets a station for the sender that way (seen 2026-12-13: a local
/// game never named its two guests, who duly never sent their setup bundles
/// and no race with them started). Datagrams to or from that player are left
/// alone (their own streams name the others), as is anything not a whole
/// unfragmented bundle.
fn rewrite_local_direct(
    datagram: &[u8],
    table: &mut Table,
    shared: &Arc<Mutex<Table>>,
    viewer: u32,
    target: u32,
) -> Option<Vec<u8>> {
    // Station data is the only traffic this large that carries addresses;
    // skip the scan on the flood of car packets.
    if datagram.len() < 80 {
        return None;
    }
    let ip = table.ip?;
    let pc = table
        .players
        .iter()
        .find(|(_, addr)| addr.ip() == ip && addr.port() == 9103)
        .map(|(&pid, _)| pid)?;
    if viewer == pc || target == pc {
        return None;
    }
    let needle = format!("address={ip};port=9103").into_bytes();
    if !contains(datagram, &needle) {
        return None;
    }
    let pair = ensure_pair_port(table, shared, target, pc)?;
    let replacement = format!("address={ip};port={pair}").into_bytes();
    let mut out = Vec::with_capacity(datagram.len() + 16);
    let mut at = 0;
    while at < datagram.len() {
        if at + 11 > datagram.len() || datagram[at] != 0x11 || datagram[at + 1] != 0x11 {
            return None;
        }
        let kind = datagram[at + 2] & 0x7;
        let flags = datagram[at + 2] >> 3;
        let mut head = at + 10;
        if kind == crate::prudp::TYPE_SYN || kind == crate::prudp::TYPE_CONNECT {
            head += 4;
        } else if kind == crate::prudp::TYPE_DATA {
            head += 1;
        }
        let fragment = if kind == crate::prudp::TYPE_DATA {
            datagram[head - 1]
        } else {
            0
        };
        let (size, sized) = if flags & 0x8 != 0 {
            if head + 2 > datagram.len() {
                return None;
            }
            (
                usize::from(u16::from_le_bytes(
                    datagram[head..head + 2].try_into().ok()?,
                )),
                true,
            )
        } else {
            (datagram.len().checked_sub(head + 1)?, false)
        };
        if sized {
            head += 2;
        }
        if head + size + 1 > datagram.len() {
            return None;
        }
        if crate::prudp::checksum_with(0, &datagram[at..head + size]) != datagram[head + size] {
            return None;
        }
        let payload = &datagram[head..head + size];
        let new_payload = if kind == crate::prudp::TYPE_DATA {
            if fragment != 0 {
                return None;
            }
            if contains(payload, &needle) {
                rewrite_netz(payload, &needle, &replacement)?
            } else {
                payload.to_vec()
            }
        } else {
            payload.to_vec()
        };
        let start = out.len();
        if sized {
            out.extend_from_slice(&datagram[at..head - 2]);
            out.extend_from_slice(&(new_payload.len() as u16).to_le_bytes());
        } else {
            out.extend_from_slice(&datagram[at..head]);
        }
        out.extend_from_slice(&new_payload);
        let sum = crate::prudp::checksum_with(0, &out[start..]);
        out.push(sum);
        at = head + size + 1;
    }
    if at != datagram.len() {
        return None;
    }
    Some(out)
}

/// Station data relayed between two real players carries the station URLs
/// each sender learned for its other peers, each on the tunnel port the
/// *sender* uses to reach that station. Both games behind one NAT have the
/// same public address, so the race tunnel cannot tell a stray connection to
/// another viewer's port apart by source address; the guest would dial the
/// host's stand-in port, the stand-in would take that CONNECT for the host's
/// session and overwrite its signature, and the host's countdown would abort
/// (seen live on production 2026-12-16, when both games shared a home NAT).
/// Retarget every tunnel URL in the forwarded datagram to the port the
/// receiver uses for that station. Ports stay five digits in the configured
/// range, so the replacement keeps lengths, framing and checksums intact.
fn rewrite_tunnel_urls(
    datagram: &[u8],
    table: &mut Table,
    shared: &Arc<Mutex<Table>>,
    target: u32,
) -> Option<Vec<u8>> {
    let ip = table.ip?;
    let prefix = format!("address={ip};port=");
    if !contains(datagram, prefix.as_bytes()) {
        return None;
    }
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let ports: Vec<(u16, u32)> = table
        .ports
        .iter()
        .map(|(&(_, station), port)| (port.number, station))
        .collect();
    for (old, station) in ports {
        if station == target {
            continue;
        }
        let old = old.to_string();
        if !contains(datagram, old.as_bytes()) {
            continue;
        }
        let new = match table.ports.get(&(target, station)) {
            Some(port) => port.number,
            None => match ensure_pair_port(table, shared, target, station) {
                Some(number) => number,
                None => continue,
            },
        };
        if old == new.to_string() {
            continue;
        }
        let new = new.to_string();
        // Lengths are baked into the station data (u16 URL lengths, blob
        // lengths and the NetZ framing), so only same-length ports can be
        // swapped without rebuilding all of them.
        if old.len() != new.len() {
            continue;
        }
        pairs.push((old.into_bytes(), new.into_bytes()));
    }
    if pairs.is_empty() {
        return None;
    }
    let mut out = datagram.to_vec();
    let mut changed = false;
    let mut at = 0;
    while at < datagram.len() {
        if at + 11 > datagram.len() || datagram[at] != 0x11 || datagram[at + 1] != 0x11 {
            return None;
        }
        let kind = datagram[at + 2] & 0x7;
        let flags = datagram[at + 2] >> 3;
        let mut head = at + 10;
        if kind == crate::prudp::TYPE_SYN || kind == crate::prudp::TYPE_CONNECT {
            head += 4;
        } else if kind == crate::prudp::TYPE_DATA {
            head += 1;
        }
        let fragment = if kind == crate::prudp::TYPE_DATA {
            datagram[head - 1]
        } else {
            0
        };
        let (size, sized) = if flags & 0x8 != 0 {
            if head + 2 > datagram.len() {
                return None;
            }
            (
                usize::from(u16::from_le_bytes(
                    datagram[head..head + 2].try_into().ok()?,
                )),
                true,
            )
        } else {
            (datagram.len().checked_sub(head + 1)?, false)
        };
        if sized {
            head += 2;
        }
        if head + size + 1 > datagram.len() {
            return None;
        }
        if crate::prudp::checksum_with(0, &datagram[at..head + size]) != datagram[head + size] {
            return None;
        }
        let payload_start = head;
        let payload_end = head + size;
        if kind == crate::prudp::TYPE_DATA && fragment == 0 && size >= 6 {
            let payload = &datagram[payload_start..payload_end];
            if u32::from_le_bytes(payload[..4].try_into().ok()?) as usize + 5 == payload.len()
                && crate::prudp::checksum_with(0, &payload[..payload.len() - 1])
                    == payload[payload.len() - 1]
                && rewrite_url_ports(
                    &mut out[payload_start + 5..payload_end - 1],
                    prefix.as_bytes(),
                    &pairs,
                )
            {
                let sum = crate::prudp::checksum_with(0, &out[payload_start..payload_end - 1]);
                out[payload_end - 1] = sum;
                let sum = crate::prudp::checksum_with(0, &out[at..head + size]);
                out[head + size] = sum;
                changed = true;
            }
        }
        at = head + size + 1;
    }
    (at == datagram.len() && changed).then_some(out)
}

fn rewrite_url_ports(body: &mut [u8], prefix: &[u8], pairs: &[(Vec<u8>, Vec<u8>)]) -> bool {
    let mut changed = false;
    let mut at = 0;
    while at + prefix.len() < body.len() {
        if &body[at..at + prefix.len()] == prefix {
            let start = at + prefix.len();
            let mut end = start;
            while end < body.len() && body[end].is_ascii_digit() {
                end += 1;
            }
            if let Some((_, new)) = pairs
                .iter()
                .find(|(old, _)| old.as_slice() == &body[start..end])
            {
                body[start..end].copy_from_slice(new);
                changed = true;
            }
            at = end.max(at + 1);
        } else {
            at += 1;
        }
    }
    changed
}

/// The address a `prudp:` station URL names, if it is a numeric IPv4 one.
fn url_address(url: &str) -> Option<SocketAddr> {
    let field = |name: &str| {
        url.split([':', ';'])
            .find_map(|part| part.strip_prefix(name))
            .map(|value| value.trim_start_matches('/'))
    };
    let address: Ipv4Addr = field("/address=")?.parse().ok()?;
    let port: u16 = field("port=")?.parse().ok()?;
    Some(SocketAddr::from((address, port)))
}

/// Closes a crashed game's connections to the other games in its name, so
/// that they take it as having left.
fn disconnect_games(table: &mut Table, left: &crate::fakestation::Gone) {
    let gone = left.pid;
    let theirs: Vec<(u32, crate::fakestation::SentSession)> = table
        .sessions
        .iter()
        .filter(|((from, _), _)| *from == gone)
        .filter_map(|(&(_, to), sent)| Some((to, (*sent)?)))
        .collect();
    table
        .sessions
        .retain(|&(from, to), _| from != gone && to != gone);
    for (to, sent) in theirs {
        // From the port the other game knows the gone one by.
        let Some(port) = table.ports.get(&(to, gone)) else {
            continue;
        };
        let Some(destination) = port.seen.or_else(|| table.players.get(&to).copied()) else {
            continue;
        };
        for datagram in crate::fakestation::leave_datagrams(sent, left.station, &left.owned) {
            let result = port.socket.send_to(&datagram, destination);
            metrics::sent(metrics::RACE_TUNNEL, &result);
        }
        log_info!("Race tunnel: left PID {to} in the name of PID {gone}");
    }
}

fn forward(socket: UdpSocket, table: Arc<Mutex<Table>>, key: (u32, u32), number: u16) {
    let (viewer, target) = key;
    let mut buffer = [0; 65535];
    loop {
        let received = socket.recv_from(&mut buffer);
        let shared = Arc::clone(&table);
        let mut table = table.lock().expect("tunnel lock");
        if table
            .ports
            .get(&key)
            .is_none_or(|port| port.number != number)
        {
            return;
        }
        let (length, from) = match received {
            Ok(received) => received,
            Err(error)
                if is_transient(&error)
                    || matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                // An idle port is also the stand-in stations' chance to
                // ping, resend and send their clock and car updates.
                let fake_pids: Vec<u32> = table.fakes.keys().copied().collect();
                for fake_pid in fake_pids {
                    let outs = table
                        .fakes
                        .get_mut(&fake_pid)
                        .expect("fake")
                        .tick(Instant::now());
                    send_fake_outs(&mut table, fake_pid, outs);
                }
                let standings: Vec<(Uuid, (u8, u8), String)> = table
                    .fakes
                    .values_mut()
                    .filter_map(|fake| {
                        let (player, json) = fake.take_standings()?;
                        Some((player, fake.seat_setup()?, json))
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .filter_map(|(player, setup, json)| {
                        Some((*table.active.get(&player)?, setup, json))
                    })
                    .collect();
                let gone: Vec<crate::fakestation::Gone> = table
                    .fakes
                    .values_mut()
                    .flat_map(|fake| fake.take_gone())
                    .collect();
                for gone in &gone {
                    disconnect_games(&mut table, gone);
                }
                table.gone_guests.extend(gone.iter().map(|gone| gone.pid));
                // Only now: the standings above are the last track's.
                let rotations: Vec<(Vec<u32>, u8)> = table
                    .fakes
                    .values_mut()
                    .filter_map(|fake| fake.take_rotation())
                    .collect();
                for (pids, track) in rotations {
                    for pid in pids {
                        if let Some(fake) = table.fakes.get_mut(&pid) {
                            fake.set_hosted_track(track);
                        } else {
                            table.hosted_tracks.insert(pid, track);
                        }
                    }
                }
                let accounts = table.accounts.clone();
                drop(table);
                for (id, (mode, track), json) in standings {
                    let Some(accounts) = &accounts else {
                        continue;
                    };
                    // No game hosts the lobby to say what it raced.
                    if let Err(error) = accounts.match_track(id, mode, track) {
                        log_warn!("Match history: {error}");
                    }
                    match accounts.match_standings(id, &json) {
                        Ok(()) => log_info!("Match history: match {id} standings {json}"),
                        Err(error) => log_warn!("Match history: {error}"),
                    }
                }
                continue;
            }
            Err(error) => return log_error!("Race tunnel: receiving failed: {error}"),
        };
        metrics::received(metrics::RACE_TUNNEL, length);
        if viewer == ANY_PEER {
            let now = Instant::now();
            let Some(port) = table.ports.get_mut(&key) else {
                return;
            };
            if !port.packet_limit.allow(&(), now) || !port.byte_limit.spend(&(), length as f64, now)
            {
                metrics::dropped("reason=\"rate_limit\"");
                continue;
            }
            port.packets += 1;
            let packets = port.packets;
            let Some(real) = peer_sender(&table.remote_players, from) else {
                metrics::dropped("reason=\"unknown_source\"");
                continue;
            };
            if packets.is_power_of_two() || packets % 1000 == 0 {
                log_info!("Race tunnel: {packets} packets on the shared port of PID {target}, the last from the peer's PID {real}");
            }
            if !table.fakes.contains_key(&target) {
                // A player of ours: hand it on from the port their game was
                // given for this peer player.
                table.entered.insert((real, target), from);
                let Some(pair) = ensure_pair_port(&mut table, &shared, target, real) else {
                    metrics::dropped("reason=\"no_destination\"");
                    continue;
                };
                let renamed = rename_probe(&buffer[..length], real);
                let data = renamed.as_deref().unwrap_or(&buffer[..length]);
                let rewritten = rewrite_tunnel_urls(data, &mut table, &shared, target);
                let data = rewritten.as_deref().unwrap_or(data);
                let player = table.players.get(&target).copied();
                let Some((back, destination)) = table
                    .ports
                    .get(&(target, real))
                    .filter(|back| back.number == pair)
                    .and_then(|back| Some((back, back.seen.or(player)?)))
                else {
                    metrics::dropped("reason=\"no_destination\"");
                    continue;
                };
                let result = back.socket.send_to(data, destination);
                metrics::sent(metrics::RACE_TUNNEL, &result);
                if let Err(error) = result {
                    log_warn!("Race tunnel: sending to PID {target} failed: {error}");
                }
                continue;
            }
            let url = table
                .ip
                .map(|ip| format!("prudp:/address={ip};port={number}"))
                .unwrap_or_default();
            let first = table.entered.insert((real, target), from).is_none();
            let data = buffer[..length].to_vec();
            let Some(fake) = table.fakes.get_mut(&target) else {
                continue;
            };
            if first {
                fake.want_station_peer(real, Some(from), url);
            }
            let outs = fake.on_datagram(real, from, &data, now);
            send_fake_outs(&mut table, target, outs);
            start_shown_lobbies(&mut table);
            continue;
        }
        // Datagrams arriving on a port whose viewer is the stand-in come
        // from the real peer it initiated a session to; its signed-in
        // address check does not apply (no such connection exists).
        let from_fake_port = table.fakes.contains_key(&viewer);
        // A peer player has no signed-in connection of ours: its port is the
        // station address it was given, so anyone may reach it (the game
        // sends from its station socket, which need not be the address the
        // lobby listed). The stand-in validates the protocol itself.
        let remote_viewer = table.remote_players.contains_key(&viewer);
        if !from_fake_port
            && !remote_viewer
            && table.players.get(&viewer).map(SocketAddr::ip) != Some(from.ip())
        {
            metrics::dropped("reason=\"unknown_source\"");
            continue;
        }
        let now = Instant::now();
        let Some(port) = table.ports.get_mut(&key) else {
            return;
        };
        if !port.packet_limit.allow(&(), now) || !port.byte_limit.spend(&(), length as f64, now) {
            metrics::dropped("reason=\"rate_limit\"");
            continue;
        }
        // An overlay asking for the road map: answered here, never forwarded
        // or recorded. It comes from the overlay's own socket, so it must not
        // change where this player's game is answered. The answer is far larger
        // than the request, so only to a signed-in player's own address, and
        // not often.
        if let Some(closed) = crate::mapfeed::closed_report(&buffer[..length]) {
            let signed_in = table.players.get(&viewer).map(SocketAddr::ip) == Some(from.ip());
            if table.map_feed && signed_in {
                for (pid, fake) in &mut table.fakes {
                    if let Some((a, b)) = fake.on_closed_road(viewer, &closed) {
                        log_info!("Route check: stand-in {pid} is on closed road {a}->{b}");
                    }
                }
                table.closed.insert(viewer, closed);
            }
            continue;
        }
        if let Some(seen) = crate::mapfeed::cars_request(&buffer[..length]) {
            let signed_in = table.players.get(&viewer).map(SocketAddr::ip) == Some(from.ip());
            if table.map_feed && signed_in {
                let stations: Vec<u32> = table.fakes.keys().copied().collect();
                for pid in stations {
                    let outs = match table.fakes.get_mut(&pid) {
                        Some(fake) => fake.observed(viewer, &seen, now),
                        None => Vec::new(),
                    };
                    if !outs.is_empty() {
                        send_fake_outs(&mut table, pid, outs);
                    }
                }
                let cars: Vec<_> = table
                    .fakes
                    .iter()
                    .filter_map(|(&pid, fake)| Some((pid, fake.intent(viewer)?)))
                    .collect();
                // Never more than a few dozen bytes per car, to the address
                // the player signed in from.
                let result = socket.send_to(&crate::mapfeed::cars(&cars), from);
                metrics::sent(metrics::RACE_TUNNEL, &result);
            }
            continue;
        }
        if let Some(have) = crate::mapfeed::request(&buffer[..length]) {
            let signed_in = table.players.get(&viewer).map(SocketAddr::ip) == Some(from.ip());
            let due = table
                .map_sent
                .get(&viewer)
                .is_none_or(|at| now.duration_since(*at) >= Duration::from_secs(1));
            if !(table.map_feed && signed_in && due) {
                continue;
            }
            table.map_sent.insert(viewer, now);
            let track = table.track_of(viewer);
            let closed = table.closed.get(&viewer).cloned().unwrap_or_default();
            let accounts = table.accounts.clone();
            let fired = table
                .active
                .get(&viewer)
                .and_then(|id| table.matches.get(id))
                .map(|active| active.powers.clone())
                .unwrap_or_default();
            let live = table
                .active
                .get(&viewer)
                .and_then(|&id| table.live.roads(id));
            // The database is read without holding the tunnel up.
            drop(table);
            let stored = || {
                let (accounts, track) = accounts.as_ref().zip(track)?;
                accounts
                    .road_map(i16::from(track))
                    .map_err(|error| log_warn!("Map feed: {error}"))
                    .ok()
                    .flatten()
            };
            let mut map = crate::mapfeed::fuller(live, stored());
            // Only the roads we hold to be open: what has been learned of the
            // track's power plays, and those fired in this race.
            if let Some((accounts, track)) = accounts.as_ref().zip(track) {
                let gates = accounts
                    .drive_profile(i16::from(track))
                    .ok()
                    .flatten()
                    .and_then(|json| {
                        serde_json::from_str::<crate::standin_drive::DriveProfile>(&json).ok()
                    })
                    .map_or_else(Vec::new, |profile| profile.gates);
                let ours = crate::gates::closed(&gates, &fired);
                map = map.and_then(|map| crate::mapfeed::open_only(&map, &ours));
            }
            let check = map
                .as_deref()
                .and_then(|map| crate::mapfeed::closed_in(map, &closed));
            let replies = crate::mapfeed::replies(track, map.as_deref(), have);
            if let Some((shut, of)) = check.filter(|c| c.0 > 0 && !replies.is_empty()) {
                log_info!(
                    "Route check: {shut} of {of} links sent are closed in PID {viewer}'s game"
                );
            }
            if !replies.is_empty() {
                log_info!(
                    "Map feed: map of track {track:?} to PID {viewer}, {} datagrams",
                    replies.len()
                );
            }
            for reply in replies {
                let result = socket.send_to(&reply, from);
                metrics::sent(metrics::RACE_TUNNEL, &result);
            }
            continue;
        }
        // Where their game sends from, which need not be the port the server sees.
        port.seen = Some(from);
        port.packets += 1;
        let packets = port.packets;
        // Match recording and anomaly checks cover our own players only: a
        // peer's player is not in a match of ours.
        if !table.fakes.contains_key(&viewer) && !table.remote_players.contains_key(&viewer) {
            table.watch(viewer, &buffer[..length], now);
            table.tell_fired(viewer);
        }
        // Stand-in clock tap: let each stand-in station learn the
        // room host's clock in its session with the guest (the
        // frame the guest pools its offset from); see
        // FakeStation::note_host_guest_clock. Real->real only.
        if !table.fakes.contains_key(&viewer) && !table.fakes.contains_key(&target) {
            for fake in table.fakes.values_mut() {
                fake.note_host_guest_clock(viewer, target, &buffer[..length], now);
            }
        }
        // Ports to or from a stand-in station are answered by it, not
        // forwarded: the real peer sees a station on the other end.
        let fake_pid = [key.0, key.1]
            .into_iter()
            .find(|pid| table.fakes.contains_key(pid));
        if let Some(fake_pid) = fake_pid {
            let real = if key.0 == fake_pid { key.1 } else { key.0 };
            if viewer != fake_pid {
                // Capture for stand-in sync debugging: what a real
                // peer sends the fake station, on which port (a
                // late-joining guest's session to a stand-in never
                // arriving was invisible here - fake-pair packets
                // are neither counted nor recorded in replays).
                log_debug!(
                    "Race tunnel capture: port {number} PID {viewer} -> PID {fake_pid} len={length} {}",
                    crate::hex(&buffer[..length])
                );
            }
            // Heard on a port of their own: answer there again.
            if viewer != fake_pid {
                table.entered.remove(&(real, fake_pid));
            }
            let data = buffer[..length].to_vec();
            let outs = table
                .fakes
                .get_mut(&fake_pid)
                .expect("fake")
                .on_datagram(real, from, &data, now);
            send_fake_outs(&mut table, fake_pid, outs);
            start_shown_lobbies(&mut table);
            continue;
        }
        crate::fakestation::note_session(
            &buffer[..length],
            table.sessions.entry((viewer, target)).or_default(),
        );
        // Station data naming the local player by their direct address is
        // retargeted to the tunnel port the receiver reaches them on (see
        // `rewrite_local_direct`); tunnel URLs from another viewer are
        // retargeted to the receiver's own port for the same station (see
        // `rewrite_tunnel_urls`). Everything else passes as it is.
        let local = rewrite_local_direct(&buffer[..length], &mut table, &shared, viewer, target);
        let base = local.as_deref().unwrap_or(&buffer[..length]);
        let tunnel_urls = rewrite_tunnel_urls(base, &mut table, &shared, target);
        let outgoing: &[u8] = tunnel_urls.as_deref().unwrap_or(base);
        if table.remote_players.contains_key(&viewer) {
            // A peer's player on a port of their own: they are answered
            // there again, and named as we know them.
            table.entered.remove(&(viewer, target));
        }
        let renamed = if table.remote_players.contains_key(&viewer) {
            rename_probe(outgoing, viewer)
        } else {
            crate::peer::peer_of(target)
                .and_then(|peer| table.peer_ids.get(&(viewer, peer)))
                .and_then(|&id| rename_probe(outgoing, id))
        };
        let outgoing: &[u8] = renamed.as_deref().unwrap_or(outgoing);
        // To a peer's player who has not used a port of their own: from our
        // player's shared port, the address they were given.
        if table.remote_players.contains_key(&target) {
            let entered = table.entered.get(&(target, viewer)).copied();
            let own_port = table
                .ports
                .get(&(target, viewer))
                .is_some_and(|port| port.seen.is_some());
            let destination = entered.or_else(|| {
                (!own_port)
                    .then(|| reachable(table.remote_players.get(&target)?))
                    .flatten()
            });
            if let (Some(entry), Some(destination)) =
                (table.ports.get(&(ANY_PEER, viewer)), destination)
            {
                let result = entry.socket.send_to(outgoing, destination);
                metrics::sent(metrics::RACE_TUNNEL, &result);
                if let Err(error) = result {
                    log_warn!("Race tunnel: sending to PID {target} failed: {error}");
                }
                continue;
            }
        }
        let fallback = table.players.get(&target).copied().or_else(|| {
            table
                .remote_players
                .get(&target)
                .and_then(|a| a.first().copied())
        });
        let back = table.ports.get(&(target, viewer));
        let Some((back, destination)) = back.and_then(|b| Some((b, b.seen.or(fallback)?))) else {
            metrics::dropped("reason=\"no_destination\"");
            continue;
        };
        let result = back.socket.send_to(outgoing, destination);
        metrics::sent(metrics::RACE_TUNNEL, &result);
        metrics::observe(
            "splitsecpc_tunnel_forward_seconds",
            metrics::RACE_TUNNEL,
            now.elapsed(),
        );
        if let Err(error) = result {
            log_warn!("Race tunnel: sending to PID {target} failed: {error}");
        }
        if packets.is_power_of_two() || packets % 1000 == 0 {
            log_info!("Race tunnel: {packets} packets from PID {viewer} to PID {target}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    use crate::accounts::{Account, Accounts};

    #[derive(Default)]
    struct MockAccounts(Mutex<Vec<String>>);

    impl Accounts for MockAccounts {
        fn by_name(&self, _name: &str) -> Result<Option<Account>, String> {
            Ok(None)
        }

        fn by_pid(&self, _pid: u32) -> Result<Option<Account>, String> {
            Ok(None)
        }

        fn match_track(&self, id: Uuid, mode: u8, track: u8) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(format!("track {id} {mode} {track}"));
            Ok(())
        }

        fn match_car(&self, id: Uuid, pid: u32, car: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("car {id} {pid} {car}"));
            Ok(())
        }

        fn match_ai(&self, id: Uuid, seed: u32, difficulty: Option<u8>) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(format!("ai {id} {seed} {difficulty:?}"));
            Ok(())
        }

        fn match_ended(
            &self,
            id: Uuid,
            replay: Option<(&str, i64, [u8; 32])>,
        ) -> Result<(), String> {
            self.0.lock().unwrap().push(format!(
                "end {id} {}",
                replay.map(|r| r.0).unwrap_or("none")
            ));
            Ok(())
        }

        fn match_started(
            &self,
            lobby: u32,
            host: u32,
            _mode: Option<u8>,
            _visibility: Option<u8>,
            _participants: &[u32],
        ) -> Result<Uuid, String> {
            let mut log = self.0.lock().unwrap();
            log.push(format!("start {lobby} {host}"));
            Ok(Uuid::from_u128(200 + log.len() as u128))
        }

        fn match_discarded(&self, id: Uuid) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("discard {id}"));
            Ok(())
        }
    }

    fn mid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// A data packet shaped like the games', with a good zero-key checksum.
    fn packet(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![
            0x11,
            0x11,
            crate::prudp::TYPE_DATA | (0x8 << 3),
            1,
            0,
            0,
            0,
            0,
            1,
            0,
            0,
        ];
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(payload);
        out.push(crate::prudp::checksum_with(0, &out));
        out
    }

    fn bundle(messages: &[&[u8]]) -> Vec<u8> {
        let mut list = Vec::new();
        for message in messages {
            list.extend_from_slice(&(message.len() as u32).to_le_bytes());
            list.extend_from_slice(message);
        }
        list.extend_from_slice(&0u32.to_le_bytes());
        let mut out = (list.len() as u32 + 1).to_le_bytes().to_vec();
        out.push(0x0f);
        out.extend(list);
        out.push(0);
        out
    }

    /// Station data naming the player on this host by their direct address
    /// is retargeted to the receiver's tunnel port, with both checksums
    /// still good; streams to or from that player are left alone.
    #[test]
    fn local_direct_address_in_station_data_is_retargeted_to_the_tunnel() {
        let ip = Ipv4Addr::new(192, 0, 2, 30);
        let mut table = Table {
            ip: Some(ip),
            first: 31200,
            ..Table::default()
        };
        // PID 1 is the game on this host, PID 2 a guest, PID 3 the host.
        table.players.insert(1, SocketAddr::from((ip, 9103)));
        table
            .players
            .insert(2, SocketAddr::from((Ipv4Addr::new(192, 0, 2, 2), 9103)));
        table
            .players
            .insert(3, SocketAddr::from((Ipv4Addr::new(192, 0, 2, 3), 9103)));
        let shared = Arc::new(Mutex::new(Table::default()));
        // A station-data update for PID 1, as a guest's game sends it: a
        // tunnel address, then the direct one on this host.
        let tunnel_url = format!("prudp:/address={ip};port=31200;sid=1");
        let direct_url = format!("prudp:/address={ip};port=9103");
        let mut body = vec![0x01u8];
        for url in [&tunnel_url, &direct_url] {
            body.extend_from_slice(&(url.len() as u16).to_le_bytes());
            body.extend_from_slice(url.as_bytes());
        }
        body.extend_from_slice(&[0, 1, 0, 0, 0]);
        let mut message = vec![0x02u8, 2, 0, 0, 0, 1];
        message.extend_from_slice(&body);
        let mut list = Vec::new();
        list.extend_from_slice(&(message.len() as u32).to_le_bytes());
        list.extend_from_slice(&message);
        list.extend_from_slice(&0u32.to_le_bytes());
        let mut payload = (list.len() as u32 + 1).to_le_bytes().to_vec();
        payload.push(0x0f);
        payload.extend_from_slice(&list);
        let sum = crate::prudp::checksum_with(0, &payload);
        payload.push(sum);
        let datagram = packet(&payload);
        assert!(datagram.len() >= 80);

        let out = rewrite_local_direct(&datagram, &mut table, &shared, 3, 2)
            .expect("station data should be retargeted");
        let pair = table.ports[&(2, 1)].number;
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains(&format!("address={ip};port={pair}")),
            "retargeted tunnel url in: {text}"
        );
        assert!(!text.contains(&format!("address={ip};port=9103")));
        // Both checksums still good: the PRUDP packet's (last byte) and the
        // NetZ payload's (the byte before it).
        assert_eq!(
            crate::prudp::checksum_with(0, &out[..out.len() - 1]),
            out[out.len() - 1]
        );
        let plen = u16::from_le_bytes(out[11..13].try_into().unwrap()) as usize;
        let netz = &out[13..13 + plen];
        assert_eq!(
            crate::prudp::checksum_with(0, &netz[..netz.len() - 1]),
            netz[netz.len() - 1]
        );
        // The local player's own streams are left alone.
        assert!(rewrite_local_direct(&datagram, &mut table, &shared, 1, 2).is_none());
        assert!(rewrite_local_direct(&datagram, &mut table, &shared, 3, 1).is_none());

        // A single (non-bundle) packet carrying the address, as the type
        // 0x15 address relays do, is retargeted the same way.
        let relay_url = format!("prudp:/address={ip};port=9103;RVCID=42");
        let mut body = vec![0x01u8, 2, 0, 0, 0];
        body.extend_from_slice(relay_url.as_bytes());
        while body.len() < 90 {
            body.push(0);
        }
        let mut single = ((body.len() + 1) as u32).to_le_bytes().to_vec();
        single.push(0x15);
        single.extend_from_slice(&body);
        let sum = crate::prudp::checksum_with(0, &single);
        single.push(sum);
        let datagram = packet(&single);
        let out = rewrite_local_direct(&datagram, &mut table, &shared, 3, 2)
            .expect("single packet should be retargeted");
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains(&format!("address={ip};port={pair}")),
            "{text}"
        );
        assert!(!text.contains(&format!("address={ip};port=9103")));
        assert_eq!(
            crate::prudp::checksum_with(0, &out[..out.len() - 1]),
            out[out.len() - 1]
        );
        let plen = u16::from_le_bytes(out[11..13].try_into().unwrap()) as usize;
        let netz = &out[13..13 + plen];
        assert_eq!(netz[4], 0x15);
        assert_eq!(
            crate::prudp::checksum_with(0, &netz[..netz.len() - 1]),
            netz[netz.len() - 1]
        );
    }

    #[test]
    fn relayed_tunnel_urls_are_retargeted_for_the_receiver() {
        // The host's station data names its stand-in on the host's own
        // tunnel port. Forwarded to the guest, that URL must name the
        // guest's port for the stand-in instead; otherwise a guest behind
        // the same NAT would dial the host's port and the stand-in would
        // merge its CONNECT into the host's session.
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41600);
        tunnel.set_player(1000, "127.0.0.1:9103".parse().unwrap());
        tunnel.set_player(1005, "127.0.0.1:9103".parse().unwrap());
        tunnel.enable_fake_station(1008, "Stand-in");
        let host_to_fake = tunnel.port(1000, 1008).unwrap();
        let guest_to_fake = tunnel.port(1005, 1008).unwrap();
        assert_ne!(host_to_fake, guest_to_fake);
        assert_eq!(
            host_to_fake.to_string().len(),
            guest_to_fake.to_string().len()
        );

        let url = format!("prudp:/address=127.0.0.1;port={host_to_fake};sid=1");
        let mut netz = bundle(&[url.as_bytes()]);
        let sum = crate::prudp::checksum_with(0, &netz[..netz.len() - 1]);
        *netz.last_mut().unwrap() = sum;
        let datagram = packet(&netz);

        let shared = Arc::clone(&tunnel.table);
        let mut table = shared.lock().unwrap();
        let out = rewrite_tunnel_urls(&datagram, &mut table, &shared, 1005)
            .expect("the host's tunnel URL should be retargeted");
        drop(table);
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains(&format!("address=127.0.0.1;port={guest_to_fake}")),
            "retargeted URL in: {text}"
        );
        assert!(!text.contains(&format!("address=127.0.0.1;port={host_to_fake}")));
        assert_eq!(
            crate::prudp::checksum_with(0, &out[..out.len() - 1]),
            out[out.len() - 1]
        );
        let plen = usize::from(u16::from_le_bytes(out[11..13].try_into().unwrap()));
        let netz = &out[13..13 + plen];
        assert_eq!(
            crate::prudp::checksum_with(0, &netz[..netz.len() - 1]),
            netz[netz.len() - 1]
        );

        // The other direction: the guest's URL for the stand-in becomes
        // the host's port when forwarded to the host.
        let url = format!("prudp:/address=127.0.0.1;port={guest_to_fake};sid=1");
        let mut netz = bundle(&[url.as_bytes()]);
        let sum = crate::prudp::checksum_with(0, &netz[..netz.len() - 1]);
        *netz.last_mut().unwrap() = sum;
        let datagram = packet(&netz);
        let shared = Arc::clone(&tunnel.table);
        let mut table = shared.lock().unwrap();
        let out = rewrite_tunnel_urls(&datagram, &mut table, &shared, 1000)
            .expect("the guest's tunnel URL should be retargeted");
        drop(table);
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains(&format!("address=127.0.0.1;port={host_to_fake}")),
            "retargeted URL in: {text}"
        );
        tunnel.forget(1000);
        tunnel.forget(1005);
    }

    #[test]
    fn a_match_uses_the_lobby_choice_and_records_its_replay() {
        let dir = std::env::temp_dir().join(format!("ssr-match-{}", std::process::id()));
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41300);
        tunnel.table.lock().unwrap().replay_dir = Some(dir.clone());
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);

        // The host chose mode 0 and track 4, and player 1 chose Musclecar_01,
        // just before the launch; both are in the tunnel already.
        let setup = [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x20, 0, 4];
        let car = b"..\0Musclecar_01\0..";
        let datagram = packet(&bundle(&[&setup, car]));
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &datagram, Instant::now());
        tunnel.start_match(
            mid(7),
            &[1, 2],
            MatchInfo {
                lobby: 1,
                host: 1,
                mode: Some(0),
                visibility: Some(2),
            },
        );

        // A race is only worth a row once it carries a car update.
        let mut update = vec![0u8; 29];
        update[0] = 0x02;
        update[1..5].copy_from_slice(&7u32.to_le_bytes());
        update[5] = 0x01;
        let car_update = packet(&bundle(&[&update]));
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &car_update, Instant::now());

        assert_eq!(
            *accounts.0.lock().unwrap(),
            [
                format!("track {} 0 4", mid(7)),
                format!("car {} 1 Musclecar_01", mid(7))
            ]
        );
        tunnel.end_match(mid(7));
        assert!(dir.join(format!("match-{}.race", mid(7))).exists());
        assert!(accounts.0.lock().unwrap().contains(&format!(
            "end {} match-{}.race",
            mid(7),
            mid(7)
        )));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_guest_who_joins_after_the_launch_still_gives_the_match_its_track() {
        // The game launches as soon as the host opens the lobby, so the match
        // starts with the host alone, before anyone could be told the event.
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41310);
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
        let info = MatchInfo {
            lobby: 1,
            host: 1,
            mode: Some(0),
            visibility: Some(2),
        };
        tunnel.start_match(mid(8), &[1], info);
        assert!(accounts.0.lock().unwrap().is_empty());

        // The guest joins; the host sends it the event reliably (match 155's
        // message, Downtown Central).
        let joined = [
            0x10, 0x41, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x06, 0x01,
            0x00, 0xc0, 0x00, 0x02, 0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01, 0x21,
            0x00, 0x04,
        ];
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &packet(&bundle(&[&joined])), Instant::now());
        assert_eq!(
            *accounts.0.lock().unwrap(),
            [format!("track {} 0 4", mid(8))]
        );
    }

    #[test]
    fn the_latest_event_before_the_launch_is_the_one_raced() {
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41320);
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
        let setup = |track: u8| {
            packet(&bundle(&[&[
                0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x00, 0, track,
            ]]))
        };
        // Not a match yet: the host picks track 4, then track 0.
        let now = Instant::now();
        tunnel.table.lock().unwrap().watch(1, &setup(4), now);
        tunnel.table.lock().unwrap().watch(1, &setup(0), now);
        tunnel.start_match(
            mid(9),
            &[1, 2],
            MatchInfo {
                lobby: 1,
                host: 1,
                mode: Some(0),
                visibility: Some(2),
            },
        );
        assert_eq!(
            *accounts.0.lock().unwrap(),
            [format!("track {} 0 0", mid(9))]
        );
    }

    #[test]
    fn a_race_is_stored_as_soon_as_its_cars_go_quiet() {
        let dir = std::env::temp_dir().join(format!("ssr-match-end-{}", std::process::id()));
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41301);
        tunnel.table.lock().unwrap().replay_dir = Some(dir.clone());
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);

        tunnel.start_match(
            mid(7),
            &[1, 2],
            MatchInfo {
                lobby: 1,
                host: 1,
                mode: Some(0),
                visibility: Some(2),
            },
        );

        let mut update = vec![0u8; 29];
        update[0] = 0x02;
        update[1..5].copy_from_slice(&7u32.to_le_bytes());
        update[5] = 0x01;
        let car_update = packet(&bundle(&[&update]));
        let now = Instant::now();
        tunnel.table.lock().unwrap().watch(1, &car_update, now);

        // The lobby keeps talking, but no car has moved for 21 s: the players
        // are back in the lobby, so the race is over and its replay is stored
        // without waiting for the lobby itself to close.
        let talk = packet(&bundle(&[b"lobby"]));
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &talk, now + Duration::from_secs(21));
        assert!(accounts.0.lock().unwrap().contains(&format!(
            "end {} match-{}.race",
            mid(7),
            mid(7)
        )));
        assert!(dir.join(format!("match-{}.race", mid(7))).exists());

        // A rematch in the same lobby starts its own row. The lobby is talking
        // right up to the first car update, which must not stop the split: it
        // is car traffic that marks the boundary, not tunnel silence.
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &talk, now + Duration::from_secs(44));
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &car_update, now + Duration::from_secs(45));
        let log = accounts.0.lock().unwrap().clone();
        assert_eq!(
            log.iter()
                .filter(|line| line.starts_with(&format!("end {}", mid(7))))
                .count(),
            1
        );
        assert!(log.iter().any(|line| line.starts_with("start 1 1")));
        tunnel.end_match(mid(7));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn each_race_keeps_the_stamp_its_drivers_were_picked_from() {
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41340);
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
        // The host's room state in the lobby of match 12 (2026-12-08), with
        // its stamp (331 there) replaced.
        let room = |stamp: u32| {
            let hex = "020700c006014b0100000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000efbeadde0000000000000000000000000288e8000000000000";
            let mut message: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect();
            message[6..10].copy_from_slice(&stamp.to_le_bytes());
            packet(&bundle(&[&message]))
        };
        let setup = |b6: u8| packet(&bundle(&[&[0x02, 0x05, 0x00, 0x00, 0x06, 0x01, b6, 0, 4]]));
        let mut update = vec![0u8; 29];
        update[0] = 0x02;
        update[1..5].copy_from_slice(&7u32.to_le_bytes());
        update[5] = 0x01;
        let car_update = packet(&bundle(&[&update]));
        let now = Instant::now();
        let watch = |tunnel: &RaceTunnel, datagram: &[u8], ms: u64| {
            tunnel
                .table
                .lock()
                .unwrap()
                .watch(1, datagram, now + Duration::from_millis(ms));
        };
        tunnel.start_match(
            mid(7),
            &[1, 2],
            MatchInfo {
                lobby: 1,
                host: 1,
                mode: Some(0),
                visibility: Some(2),
            },
        );
        watch(&tunnel, &setup(0x21), 100);
        watch(&tunnel, &room(331), 300);
        // The start's own stamp comes just before the first car update; the
        // drivers were picked from the lobby's.
        watch(&tunnel, &room(77_204), 50_000);
        watch(&tunnel, &car_update, 50_031);
        watch(&tunnel, &car_update, 60_000);
        // Back in the lobby: a finish stamp, the return stamp, then the host
        // picks easy, and the rematch starts with its own start stamp.
        watch(&tunnel, &room(108_000), 59_000);
        watch(&tunnel, &room(134_192), 74_000);
        watch(&tunnel, &setup(0x01), 80_000);
        watch(&tunnel, &room(150_000), 90_000);
        watch(&tunnel, &car_update, 90_040);
        let log = accounts.0.lock().unwrap().clone();
        let ai: Vec<&String> = log.iter().filter(|line| line.starts_with("ai")).collect();
        let rematch = mid(log
            .iter()
            .position(|line| line.starts_with("start"))
            .unwrap() as u128
            + 201);
        assert_eq!(
            ai,
            [
                &format!("ai {} 331 Some(2)", mid(7)),
                &format!("ai {rematch} 134192 Some(0)")
            ]
        );
        tunnel.end_match(mid(7));
    }

    #[test]
    fn an_event_changed_between_rematches_belongs_to_the_next_race() {
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41302);
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
        let setup = |track: u8| {
            packet(&bundle(&[&[
                0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x20, 0, track,
            ]]))
        };
        let now = Instant::now();
        let watch = |tunnel: &RaceTunnel, datagram: &[u8], at: u64| {
            tunnel
                .table
                .lock()
                .unwrap()
                .watch(1, datagram, now + Duration::from_secs(at));
        };
        watch(&tunnel, &setup(4), 0);
        tunnel.start_match(
            mid(7),
            &[1, 2],
            MatchInfo {
                lobby: 1,
                host: 1,
                mode: Some(0),
                visibility: Some(2),
            },
        );
        let mut update = vec![0u8; 29];
        update[0] = 0x02;
        update[1..5].copy_from_slice(&7u32.to_le_bytes());
        update[5] = 0x01;
        let car_update = packet(&bundle(&[&update]));
        watch(&tunnel, &car_update, 1);

        // Back in the lobby, the host switches the event to track 0, and the
        // rematch is raced there: the race just run stays on track 4.
        watch(&tunnel, &setup(0), 30);
        watch(&tunnel, &car_update, 45);
        let log = accounts.0.lock().unwrap().clone();
        assert_eq!(
            log.iter()
                .filter(|line| line.starts_with("track"))
                .collect::<Vec<_>>(),
            [
                &format!("track {} 0 4", mid(7)),
                &format!(
                    "track {} 0 0",
                    mid(200
                        + log
                            .iter()
                            .position(|line| line.starts_with("start"))
                            .unwrap() as u128
                        + 1)
                )
            ]
        );
        tunnel.end_match(mid(7));
    }

    #[test]
    fn each_side_hears_the_other_from_the_port_it_sends_to() {
        let client = || {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            let timeout = Some(Duration::from_secs(5));
            socket.set_read_timeout(timeout).unwrap();
            socket
        };
        let (a, b) = (client(), client());
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41200);
        tunnel.set_player(1, a.local_addr().unwrap());
        tunnel.set_player(2, b.local_addr().unwrap());
        let to_b = tunnel.port(1, 2).unwrap();
        let to_a = tunnel.port(2, 1).unwrap();
        assert_ne!(to_a, to_b);
        assert_eq!(tunnel.target(1, to_b), Some(2));

        let mut buffer = [0; 16];
        a.send_to(b"hello", ("127.0.0.1", to_b)).unwrap();
        let (length, from) = b.recv_from(&mut buffer).unwrap();
        assert_eq!((&buffer[..length], from.port()), (&b"hello"[..], to_a));
        b.send_to(b"back", from).unwrap();
        let (length, from) = a.recv_from(&mut buffer).unwrap();
        assert_eq!((&buffer[..length], from.port()), (&b"back"[..], to_b));
    }

    #[test]
    fn the_replay_folder_is_counted_by_its_race_files() {
        let dir = std::env::temp_dir().join(format!("ssr-replay-bytes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("match-1.race"), [0; 100]).unwrap();
        std::fs::write(dir.join("match-2.race"), [0; 23]).unwrap();
        std::fs::write(dir.join("notes.txt"), [0; 1000]).unwrap();
        assert_eq!(replay_bytes(&dir), 123);
        assert_eq!(replay_bytes(&dir.join("missing")), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_files_redact_station_addresses_and_keep_framing_valid() {
        let dir = std::env::temp_dir().join(format!("ssr-replay-redact-{}", std::process::id()));
        let mut file = ReplayFile::create(&dir, mid(7), &[1, 2]).unwrap();
        let setup = [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x20, 0, 4];
        let station = b"prudp:/address=192.168.1.50;port=9103;PID=1;RVCID=1";
        let mut netz = bundle(&[&setup, station]);
        let sum = crate::prudp::checksum_with(0, &netz[..netz.len() - 1]);
        *netz.last_mut().unwrap() = sum;
        let datagram = packet(&netz);
        assert!(datagram
            .windows(b"192.168.1.50".len())
            .any(|w| w == b"192.168.1.50"));
        let now = Instant::now();
        file.packet(now, now, 1, &datagram).unwrap();
        let (name, _, _) = file.finish().unwrap();
        let data = std::fs::read(dir.join(&name)).unwrap();
        assert!(!data
            .windows(b"192.168.1.50".len())
            .any(|w| w == b"192.168.1.50"));
        assert!(data
            .windows(b"address=xxxxxxxxxxxx;port=9103".len())
            .any(|w| w == b"address=xxxxxxxxxxxx;port=9103"));

        // Header: magic 8 + version 4 + UUID 16 + count 4 + two PIDs 8.
        let mut at = 8 + 4 + 16 + 4 + 8;
        at += 8; // time and sender
        let length = usize::from(u16::from_le_bytes(data[at..at + 2].try_into().unwrap()));
        at += 2;
        let recorded = &data[at..at + length];
        assert_eq!(
            crate::raceprotocol::match_info(recorded).setup,
            Some((0, 4))
        );
        // The PRUDP packet and its NetZ payload still checksum correctly.
        assert_eq!(
            crate::prudp::checksum_with(0, &recorded[..recorded.len() - 1]),
            recorded[recorded.len() - 1]
        );
        let plen = usize::from(u16::from_le_bytes(recorded[11..13].try_into().unwrap()));
        let netz = &recorded[13..13 + plen];
        assert_eq!(
            crate::prudp::checksum_with(0, &netz[..netz.len() - 1]),
            netz[netz.len() - 1]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_replay_file_keeps_the_packets_and_hashes_them() {
        let dir = std::env::temp_dir().join(format!("ssr-replay-{}", std::process::id()));
        let mut file = ReplayFile::create(&dir, mid(7), &[1, 2]).unwrap();
        let now = Instant::now();
        file.packet(now, now, 1, b"hello").unwrap();
        // The packet is on disk before the match ends, so an interrupted
        // recording is still readable.
        let partial = std::fs::read(dir.join(format!("match-{}.race", mid(7)))).unwrap();
        assert!(partial.ends_with(b"hello"), "packet was not flushed");
        let (name, bytes, hash) = file.finish().unwrap();
        assert_eq!(name, format!("match-{}.race", mid(7)));
        let data = std::fs::read(dir.join(&name)).unwrap();
        assert_eq!(bytes, data.len() as i64);
        assert!(data.starts_with(b"SSRACE1\0"));
        assert_eq!(hash, <[u8; 32]>::from(Sha256::digest(&data)));
        // No address in the file, only the PID and the datagram.
        assert!(!data.windows(9).any(|window| window == b"127.0.0.1"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_race_appears_in_the_live_hub_as_its_datagrams_arrive() {
        use crate::live::{LivePoll, LiveSource};

        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41350);
        let accounts = Arc::new(MockAccounts::default());
        tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
        tunnel.start_match(
            mid(7),
            &[1, 2],
            MatchInfo {
                lobby: 1,
                host: 1,
                mode: Some(0),
                visibility: Some(1),
            },
        );
        let mut update = vec![0u8; 29];
        update[0] = 0x02;
        update[1..5].copy_from_slice(&7u32.to_le_bytes());
        update[5] = 0x01;
        update[6..8].copy_from_slice(&0x3c00u16.to_le_bytes());
        update[8..10].copy_from_slice(&0x4000u16.to_le_bytes());
        update[10..12].copy_from_slice(&0x4200u16.to_le_bytes());
        let datagram = packet(&bundle(&[&update]));
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(1, &datagram, Instant::now());
        let hub = tunnel.live_hub();
        let LivePoll::Reset(snapshot) = hub.live_poll(mid(7), 0, Duration::ZERO) else {
            panic!("expected a live snapshot");
        };
        assert_eq!(snapshot.frames.len(), 1);
        assert_eq!(snapshot.frames[0].car, 7);
        assert_eq!(snapshot.frames[0].sender, 1);
        assert_eq!(snapshot.frames[0].x, 1.0);
        assert_eq!(snapshot.cars.len(), 1);
        assert_eq!(snapshot.cars[0].object, 7);
        assert_eq!(snapshot.cars[0].number, 0);
        assert_eq!(hub.live_list().len(), 1);
        // The same update again (a retransmission, or relayed by the other
        // game) is not published twice.
        tunnel
            .table
            .lock()
            .unwrap()
            .watch(2, &datagram, Instant::now());
        let LivePoll::Batches { batches, .. } = hub.live_poll(mid(7), snapshot.seq, Duration::ZERO)
        else {
            panic!("expected batches");
        };
        assert!(batches.iter().all(|batch| batch.frames.is_empty()));
    }

    #[test]
    fn serves_only_signed_in_players_and_frees_their_ports() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41400);
        tunnel.set_player(1, "192.0.2.1:9103".parse().unwrap());
        assert!(tunnel.port(1, 2).is_err());
        tunnel.set_player(2, socket.local_addr().unwrap());
        let to_b = tunnel.port(1, 2).unwrap();
        // This sender is not player 1, so player 2 hears nothing.
        socket.send_to(b"forged", ("127.0.0.1", to_b)).unwrap();
        assert!(socket.recv_from(&mut [0; 16]).is_err());

        tunnel.forget(1);
        assert_eq!(tunnel.target(1, to_b), None);
        // Closed by its thread, the port can be had again.
        thread::sleep(CHECK * 3);
        UdpSocket::bind(("0.0.0.0", to_b)).unwrap();
    }

    #[test]
    fn a_peer_station_port_is_answered_by_the_stand_in() {
        // A peer server's player (synthetic PID, station URL) reaches a
        // stand-in on a port the tunnel opens for it, and the stand-in
        // answers there as a station of its own.
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41500);
        tunnel.enable_fake_station(1024, "Stand-in");
        let remote = 0x2000_0001;
        tunnel.add_peer_player(
            remote,
            &["prudp:/address=127.0.0.1;port=9103;sid=15;type=3".to_string()],
        );
        let url = tunnel.peer_station(remote, 1024).unwrap();
        assert!(url.starts_with("prudp:/address=127.0.0.1;port="), "{url}");
        let port: u16 = url
            .split([';', '='])
            .skip_while(|part| *part != "port")
            .nth(1)
            .and_then(|port| port.parse().ok())
            .expect("port in the URL");

        // A 24-byte NAT probe, as the game sends one (see fakestation).
        let mut probe = vec![
            0x51, 0x51, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
        ];
        probe.push(crate::prudp::checksum_with(0, &probe));
        socket.send_to(&probe, ("127.0.0.1", port)).unwrap();
        let mut buffer = [0; 64];
        let (length, from) = socket.recv_from(&mut buffer).expect("the stand-in answers");
        assert_eq!(from.port(), port);
        assert_eq!(length, 24, "the probe answer: {:?}", &buffer[..length]);
        assert_eq!(buffer[10], 1, "the answer's direction byte");
        assert_eq!(
            u16::from_le_bytes([buffer[11], buffer[12]]),
            (1024 & 0xFFFF) as u16
        );

        tunnel.forget(remote);
        assert!(tunnel.remote_players().is_empty());
    }

    #[test]
    fn a_stand_ins_shared_port_serves_whichever_peer_player_reaches_it() {
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41600);
        tunnel.enable_fake_station(1024, "Stand-in");
        // No peer player is known yet when the address is registered.
        let url = tunnel.peer_entry(1024).unwrap();
        let port = url_address(&url).expect("an address").port();

        let mut probe = vec![
            0x51, 0x51, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
        ];
        probe.push(crate::prudp::checksum_with(0, &probe));
        for remote in [0x2000_0001, 0x2000_0002] {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let own = socket.local_addr().unwrap().port();
            tunnel.add_peer_player(
                remote,
                &[format!("prudp:/address=127.0.0.1;port={own};sid=15;type=3")],
            );
            // Both are the first peer's players, which knows the stand-in as
            // 1010.
            tunnel.set_peer_id(1024, 0, 1010);
            socket.send_to(&probe, ("127.0.0.1", port)).unwrap();
            let mut buffer = [0; 64];
            let (length, from) = socket.recv_from(&mut buffer).expect("the stand-in answers");
            assert_eq!((from.port(), length), (port, 24));
            assert_eq!(u16::from_le_bytes([buffer[11], buffer[12]]), 1010);
        }
    }

    /// A 24-byte NAT probe naming `sender`.
    fn probe_from(sender: u16) -> Vec<u8> {
        let mut probe = vec![0x51, 0x51, 5, 0, 0, 0, 0, 0, 0, 0, 0];
        probe.extend_from_slice(&sender.to_le_bytes());
        probe.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        probe.push(crate::prudp::checksum_with(0, &probe));
        probe
    }

    #[test]
    fn our_player_and_a_peers_reach_each_other_only_through_the_relay() {
        let socket = || {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            socket
        };
        let (ours, theirs) = (socket(), socket());
        let receive = |socket: &UdpSocket| {
            let mut buffer = [0; 64];
            let (length, from) = socket.recv_from(&mut buffer).expect("relayed");
            (buffer[..length].to_vec(), from.port())
        };
        let (player, remote) = (1000, 0x2000_0003);
        let mut tunnel = RaceTunnel::new(Ipv4Addr::LOCALHOST, 41800);
        tunnel.set_player(player, ours.local_addr().unwrap());
        // What their game is told our player is at, and what ours is told
        // theirs is at.
        let entry = url_address(&tunnel.peer_entry(player).unwrap()).unwrap();
        let address = theirs.local_addr().unwrap().port();
        tunnel.add_peer_player(
            remote,
            &[format!("prudp:/address=127.0.0.1;port={address};sid=15")],
        );
        let port = tunnel.port(player, remote).unwrap();
        // They know our player as 1010; we know theirs as `remote`.
        tunnel.set_peer_id(player, 0, 1010);

        // Ours may speak first.
        ours.send_to(&probe_from(1000), ("127.0.0.1", port))
            .unwrap();
        assert_eq!(receive(&theirs), (probe_from(1010), entry.port()));
        // Theirs, naming itself by its own server's PID.
        theirs.send_to(&probe_from(1008), entry).unwrap();
        assert_eq!(receive(&ours), (probe_from(3), port));
        // Anything else passes as it is.
        theirs.send_to(b"car data", entry).unwrap();
        assert_eq!(receive(&ours), (b"car data".to_vec(), port));
        ours.send_to(b"our car", ("127.0.0.1", port)).unwrap();
        assert_eq!(receive(&theirs), (b"our car".to_vec(), entry.port()));
    }
}
