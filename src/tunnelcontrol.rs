//! The control connection between the lobby server and a tunnels process
//! (`tunnels.rs`), so that the tunnels, and the races they carry, outlive a
//! restart of the lobby server.
//!
//! One TCP connection, opened by the lobby. Every frame is a little-endian
//! `u32` length and that many bytes. The lobby first sends a greeting with
//! the shared token, then a snapshot of what it knows (who is signed in from
//! where, which sessions are recording); after that, one request frame gets
//! one answer frame.
//!
//! The lobby keeps that snapshot itself and sends it again on every new
//! connection, so whichever side restarted, the tunnels end up agreeing with
//! the lobby: a player it no longer knows loses their ports, a session it no
//! longer knows is ended. The snapshot is part of the lobby's saved state, so
//! a lobby restart keeps it. A session the tunnels do not know is never
//! started from a snapshot: it may be one they already finished, and starting
//! it again would overwrite its replay file.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::live::{LiveListEntry, LivePoll, LiveSource};
use crate::racetunnel::{MatchInfo, RaceTunnel, RaceTunnels};
use crate::rmc::{Reader, Writer};
use uuid::Uuid;

// Version 4 adds the seat-warmer host frames (17-19) and its snapshot config,
// version 5 the peer entry port (20) and our PIDs on peers (21).
const GREETING: &[u8] = b"SSTC\x05";
const MAX_FRAME: usize = 1 << 20;
/// The lobby holds its lock while it asks, so it never waits long.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// After a failed connection, calls fail at once for this long.
const RETRY_AFTER: Duration = Duration::from_secs(1);

const SYNC: u8 = 1;
const SET_PLAYER: u8 = 2;
const FORGET: u8 = 3;
const PORT: u8 = 4;
const TARGET: u8 = 5;
const START_MATCH: u8 = 6;
const ADD_PLAYER: u8 = 7;
const END_MATCH: u8 = 8;
const SHUTDOWN: u8 = 9;
/// Ask for a live match's batches after a sequence number, waiting at most
/// the given milliseconds for new ones. Answered without holding the
/// tunnel's lock (see `answer`), on its own short-lived connection: the
/// lobby's shared connection and the tunnel's forwarding must never wait
/// on a viewer.
const LIVE_POLL: u8 = 10;
/// The matches under way with car traffic.
const LIST_LIVE: u8 = 11;
/// A stand-in station to answer for: its account PID and display name.
const ENABLE_FAKE: u8 = 12;
/// Drop a stand-in station's peer sessions (it left its last lobby).
const FORGET_STANDIN: u8 = 13;
/// The stand-in stations now in one lobby: pair them with each other.
const SET_STANDIN_PEERS: u8 = 14;
/// A peer server's player and the station URLs its game is reached at.
const ADD_PEER_PLAYER: u8 = 15;
/// The station URL on which that player's game reaches a stand-in station.
const PEER_STATION: u8 = 16;
/// A seat-warmer host station: PID, name, mode, track, difficulty, grace ms.
const ENABLE_SEAT_WARMER: u8 = 17;
/// Ask whether a seat-warmer station has finished its stay.
const SEAT_WARMER_READY: u8 = 18;
/// Retire a seat-warmer station (sends DISCONNECT and frees its ports).
const RETIRE_SEAT_WARMER: u8 = 19;
/// The URL of a stand-in's port for any peer player.
const PEER_ENTRY: u8 = 20;
/// The PID a peer server knows a player or stand-in of ours by.
const SET_PEER_ID: u8 = 21;

fn read_frame(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too long"));
    }
    let mut frame = vec![0; length];
    stream.read_exact(&mut frame)?;
    Ok(frame)
}

fn write_frame(stream: &mut TcpStream, frame: &[u8]) -> io::Result<()> {
    let mut out = (frame.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(frame);
    stream.write_all(&out)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "malformed control frame")
}

fn write_uuid(w: Writer, value: Uuid) -> Writer {
    w.bytes(value.as_bytes())
}

fn read_uuid(r: &mut Reader) -> Option<Uuid> {
    Some(Uuid::from_bytes(r.bytes(16)?.try_into().ok()?))
}

fn write_info(w: Writer, info: &MatchInfo) -> Writer {
    w.u32(info.lobby)
        .u32(info.host)
        .u8(info.mode.unwrap_or(u8::MAX))
        .u8(info.visibility.unwrap_or(u8::MAX))
}

fn read_info(r: &mut Reader) -> Option<MatchInfo> {
    Some(MatchInfo {
        lobby: r.u32()?,
        host: r.u32()?,
        mode: Some(r.u8()?).filter(|&mode| mode != u8::MAX),
        visibility: Some(r.u8()?).filter(|&visibility| visibility != u8::MAX),
    })
}

fn write_pids(w: Writer, pids: &[u32]) -> Writer {
    pids.iter()
        .fold(w.u32(pids.len() as u32), |w, &pid| w.u32(pid))
}

fn read_pids(r: &mut Reader) -> Option<Vec<u32>> {
    let count = r.u32()?.min(64);
    (0..count).map(|_| r.u32()).collect()
}

/// What the lobby has told the tunnels, to tell them again.
#[derive(Default)]
struct Snapshot {
    players: BTreeMap<u32, SocketAddr>,
    /// Sessions being recorded, with their players and lobby.
    sessions: BTreeMap<Uuid, (Vec<u32>, MatchInfo)>,
    /// The stand-in stations the lobby allocated, by account PID.
    fakes: BTreeMap<u32, String>,
    /// The stand-in groups per lobby (the pairing lists last sent), so a
    /// restarted tunnels process pairs them again.
    standin_peers: Vec<Vec<u32>>,
    /// Peer servers' players whose games reach a stand-in station, by
    /// synthetic PID, with the station URLs their game is at.
    peer_players: BTreeMap<u32, Vec<String>>,
    /// The PIDs peer servers know stand-ins by, by (stand-in, peer).
    peer_ids: BTreeMap<(u32, u32), u32>,
    /// Seat-warmer host stations, by account PID.
    seat_warmers: BTreeMap<u32, crate::fakestation::SeatWarmerConfig>,
}

impl Snapshot {
    fn write(&self, w: Writer) -> Writer {
        let mut w = w.u32(self.players.len() as u32);
        for (&pid, address) in &self.players {
            w = w.u32(pid).string(&address.to_string());
        }
        w = w.u32(self.sessions.len() as u32);
        for (&id, (pids, info)) in &self.sessions {
            w = write_info(write_pids(write_uuid(w, id), pids), info);
        }
        w = w.u32(self.fakes.len() as u32);
        for (&pid, name) in &self.fakes {
            w = w.u32(pid).string(name);
        }
        w = w.u32(self.standin_peers.len() as u32);
        for group in &self.standin_peers {
            w = write_pids(w, group);
        }
        w = w.u32(self.peer_players.len() as u32);
        for (&pid, urls) in &self.peer_players {
            w = urls
                .iter()
                .fold(w.u32(pid).u32(urls.len() as u32), |w, url| w.string(url));
        }
        w = w.u32(self.peer_ids.len() as u32);
        for (&(standin, peer), &remote) in &self.peer_ids {
            w = w.u32(standin).u32(peer).u32(remote);
        }
        w = w.u32(self.seat_warmers.len() as u32);
        for (&pid, config) in &self.seat_warmers {
            w = w
                .u32(pid)
                .u8(config.mode)
                .u8(config.track)
                .u8(config.difficulty)
                .u32(config.grace.as_millis().min(u128::from(u32::MAX)) as u32);
        }
        w
    }

    fn read(r: &mut Reader) -> Option<Self> {
        let mut snapshot = Snapshot::default();
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            snapshot.players.insert(pid, r.string()?.parse().ok()?);
        }
        for _ in 0..r.u32()? {
            let id = read_uuid(r)?;
            let pids = read_pids(r)?;
            snapshot.sessions.insert(id, (pids, read_info(r)?));
        }
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            snapshot.fakes.insert(pid, r.string()?);
        }
        for _ in 0..r.u32()? {
            snapshot.standin_peers.push(read_pids(r)?);
        }
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            let count = r.u32()?.min(16);
            let urls = (0..count).map(|_| r.string()).collect::<Option<Vec<_>>>()?;
            snapshot.peer_players.insert(pid, urls);
        }
        for _ in 0..r.u32()? {
            let key = (r.u32()?, r.u32()?);
            snapshot.peer_ids.insert(key, r.u32()?);
        }
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            let mode = r.u8()?;
            let track = r.u8()?;
            let difficulty = r.u8()?;
            let grace = Duration::from_millis(u64::from(r.u32()?));
            snapshot.seat_warmers.insert(
                pid,
                crate::fakestation::SeatWarmerConfig {
                    mode,
                    track,
                    difficulty,
                    grace,
                },
            );
        }
        Some(snapshot)
    }
}

/// The lobby's side: a race tunnel in another process.
pub struct RemoteTunnels {
    address: String,
    token: String,
    ip: Ipv4Addr,
    stream: Option<TcpStream>,
    failed_at: Option<Instant>,
    snapshot: Snapshot,
    /// Not before `connect_now`: while the lobby restores itself, what it
    /// tells only goes into the snapshot, so the first one sent is whole.
    ready: bool,
}

impl RemoteTunnels {
    /// `address` is the tunnels' control listener (`host:port`); `ip` the
    /// address players are told to send their race traffic to.
    pub fn new(address: String, token: String, ip: Ipv4Addr) -> Self {
        RemoteTunnels {
            address,
            token,
            ip,
            stream: None,
            failed_at: None,
            snapshot: Snapshot::default(),
            ready: false,
        }
    }

    /// Connects and syncs now rather than on the first call, so that what a
    /// restart changed reaches the tunnels at once.
    pub fn connect_now(&mut self) {
        self.ready = true;
        if self.call(&[]).is_some() {
            log_info!("Tunnels: connected to {}", self.address);
        }
    }

    /// Connects and greets; with `sync`, also sends the snapshot, which is
    /// what the tunnels will then believe. Only the lobby may sync.
    fn open(&self, sync: bool) -> io::Result<TcpStream> {
        let address = self
            .address
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::other("the tunnels address does not resolve"))?;
        let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
        stream.set_write_timeout(Some(ANSWER_TIMEOUT))?;
        let greeting = Writer::default().bytes(GREETING).string(&self.token).0;
        write_frame(&mut stream, &greeting)?;
        if read_frame(&mut stream)? != [1] {
            return Err(io::Error::other("the tunnels refused the token"));
        }
        if sync {
            let snapshot = self.snapshot.write(Writer::default().u8(SYNC)).0;
            write_frame(&mut stream, &snapshot)?;
            read_frame(&mut stream)?;
        }
        Ok(stream)
    }

    /// Sends one request and returns its answer; `None` while the tunnels
    /// cannot be reached. An empty request only connects.
    fn call(&mut self, request: &[u8]) -> Option<Vec<u8>> {
        if !self.ready {
            return None;
        }
        if self.stream.is_none() {
            if self.failed_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
                return None;
            }
            match self.open(true) {
                Ok(stream) => {
                    if self.failed_at.take().is_some() {
                        log_info!("Tunnels: reconnected");
                    }
                    self.stream = Some(stream);
                }
                Err(error) => {
                    if self.failed_at.is_none() {
                        log_warn!("Tunnels: cannot reach {}: {error}", self.address);
                    }
                    self.failed_at = Some(Instant::now());
                    return None;
                }
            }
        }
        if request.is_empty() {
            return Some(Vec::new());
        }
        let stream = self.stream.as_mut()?;
        match write_frame(stream, request).and_then(|()| read_frame(stream)) {
            Ok(answer) => Some(answer),
            Err(error) => {
                log_warn!("Tunnels: connection lost: {error}");
                self.stream = None;
                self.failed_at = Some(Instant::now());
                None
            }
        }
    }
}

impl RaceTunnels for RemoteTunnels {
    fn ip(&self) -> Ipv4Addr {
        self.ip
    }

    fn set_player(&mut self, pid: u32, address: SocketAddr) {
        self.snapshot.players.insert(pid, address);
        let request = Writer::default()
            .u8(SET_PLAYER)
            .u32(pid)
            .string(&address.to_string());
        self.call(&request.0);
    }

    fn forget(&mut self, pid: u32) {
        self.snapshot.players.remove(&pid);
        self.snapshot.peer_players.remove(&pid);
        self.snapshot.peer_ids.retain(|key, _| key.0 != pid);
        self.call(&Writer::default().u8(FORGET).u32(pid).0);
    }

    fn port(&mut self, viewer: u32, target: u32) -> io::Result<u16> {
        let request = Writer::default().u8(PORT).u32(viewer).u32(target);
        let answer = self
            .call(&request.0)
            .ok_or_else(|| io::Error::other("the tunnels cannot be reached"))?;
        let mut r = Reader(&answer);
        match r.u8() {
            Some(1) => r.u16().ok_or_else(invalid),
            Some(0) => Err(io::Error::other(r.string().unwrap_or_default())),
            _ => Err(invalid()),
        }
    }

    fn target(&mut self, viewer: u32, number: u16) -> Option<u32> {
        let request = Writer::default().u8(TARGET).u32(viewer).u16(number);
        let answer = self.call(&request.0)?;
        let mut r = Reader(&answer);
        (r.u8()? == 1).then(|| r.u32())?
    }

    fn start_match(&mut self, id: Uuid, participants: &[u32], info: MatchInfo) {
        self.snapshot
            .sessions
            .insert(id, (participants.to_vec(), info));
        let w = write_uuid(Writer::default().u8(START_MATCH), id);
        self.call(&write_info(write_pids(w, participants), &info).0);
    }

    fn add_player(&mut self, session: Uuid, pid: u32) {
        if let Some((pids, _)) = self.snapshot.sessions.get_mut(&session) {
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        self.call(
            &write_uuid(Writer::default().u8(ADD_PLAYER), session)
                .u32(pid)
                .0,
        );
    }

    fn end_match(&mut self, session: Uuid) {
        self.snapshot.sessions.remove(&session);
        self.call(&write_uuid(Writer::default().u8(END_MATCH), session).0);
    }

    fn enable_fake_station(&mut self, pid: u32, name: &str) {
        self.snapshot.fakes.insert(pid, name.to_string());
        self.snapshot.seat_warmers.remove(&pid);
        let request = Writer::default().u8(ENABLE_FAKE).u32(pid).string(name);
        self.call(&request.0);
    }

    fn enable_seat_warmer(
        &mut self,
        pid: u32,
        name: &str,
        config: crate::fakestation::SeatWarmerConfig,
    ) {
        self.snapshot.fakes.insert(pid, name.to_string());
        self.snapshot.seat_warmers.insert(pid, config);
        let request = Writer::default()
            .u8(ENABLE_SEAT_WARMER)
            .u32(pid)
            .string(name)
            .u8(config.mode)
            .u8(config.track)
            .u8(config.difficulty)
            .u32(config.grace.as_millis().min(u128::from(u32::MAX)) as u32);
        self.call(&request.0);
    }

    fn seat_warmer_ready(&mut self) -> Option<u32> {
        let request = Writer::default().u8(SEAT_WARMER_READY).0;
        let answer = self.call(&request)?;
        let mut r = Reader(&answer);
        (r.u8()? == 1).then(|| r.u32())?
    }

    fn retire_seat_warmer(&mut self, pid: u32) {
        self.snapshot.fakes.remove(&pid);
        self.snapshot.seat_warmers.remove(&pid);
        for group in &mut self.snapshot.standin_peers {
            group.retain(|&member| member != pid);
        }
        self.snapshot
            .standin_peers
            .retain(|group| !group.is_empty());
        let request = Writer::default().u8(RETIRE_SEAT_WARMER).u32(pid);
        self.call(&request.0);
    }

    fn forget_standin(&mut self, pid: u32) {
        // The station stays in the pool (a pooled stand-in keeps its
        // station for the next lobby); only its peer sessions go, and it
        // is out of its lobby's pair.
        for group in &mut self.snapshot.standin_peers {
            group.retain(|&member| member != pid);
        }
        self.snapshot
            .standin_peers
            .retain(|group| !group.is_empty());
        self.call(&Writer::default().u8(FORGET_STANDIN).u32(pid).0);
    }

    fn set_standin_peers(&mut self, present: &[u32]) {
        // A lobby declares its whole stand-in group at once: replace any
        // earlier group that shares a member with it.
        self.snapshot
            .standin_peers
            .retain(|group| !group.iter().any(|pid| present.contains(pid)));
        if !present.is_empty() {
            self.snapshot.standin_peers.push(present.to_vec());
        }
        let request = write_pids(Writer::default().u8(SET_STANDIN_PEERS), present);
        self.call(&request.0);
    }

    fn add_peer_player(&mut self, pid: u32, urls: &[String]) {
        self.snapshot.peer_players.insert(pid, urls.to_vec());
        let request = urls
            .iter()
            .fold(
                Writer::default()
                    .u8(ADD_PEER_PLAYER)
                    .u32(pid)
                    .u32(urls.len() as u32),
                |w, url| w.string(url),
            )
            .0;
        self.call(&request);
    }

    fn set_peer_id(&mut self, standin: u32, peer: usize, remote: u32) {
        let peer = peer as u32;
        self.snapshot.peer_ids.insert((standin, peer), remote);
        let request = Writer::default()
            .u8(SET_PEER_ID)
            .u32(standin)
            .u32(peer)
            .u32(remote);
        self.call(&request.0);
    }

    fn peer_entry(&mut self, target: u32) -> io::Result<String> {
        let request = Writer::default().u8(PEER_ENTRY).u32(target);
        let answer = self
            .call(&request.0)
            .ok_or_else(|| io::Error::other("the tunnels cannot be reached"))?;
        url_answer(&answer)
    }

    fn peer_station(&mut self, viewer: u32, target: u32) -> io::Result<String> {
        let request = Writer::default().u8(PEER_STATION).u32(viewer).u32(target);
        let answer = self
            .call(&request.0)
            .ok_or_else(|| io::Error::other("the tunnels cannot be reached"))?;
        url_answer(&answer)
    }

    fn ports(&self) -> Option<usize> {
        None
    }

    fn save(&self) -> Vec<u8> {
        self.snapshot.write(Writer::default()).0
    }

    fn restore(&mut self, data: &[u8]) -> Option<()> {
        self.snapshot = Snapshot::read(&mut Reader(data))?;
        Some(())
    }

    fn lobby_stopping(&mut self) {}

    fn connect(&mut self) {
        self.connect_now();
    }
}

/// The lobby's live-feed client: one short-lived connection per poll, so
/// several polls can wait on the hub in parallel and none of them ever
/// holds the shared control connection (or the matchmaking lock behind it).
pub struct LiveClient {
    address: String,
    token: String,
}

impl LiveClient {
    pub fn new(address: String, token: String) -> Self {
        LiveClient { address, token }
    }

    fn call(&self, request: &[u8], wait: Duration) -> io::Result<Vec<u8>> {
        let address = self
            .address
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::other("the tunnels address does not resolve"))?;
        let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
        stream.set_write_timeout(Some(ANSWER_TIMEOUT))?;
        let greeting = Writer::default().bytes(GREETING).string(&self.token).0;
        write_frame(&mut stream, &greeting)?;
        if read_frame(&mut stream)? != [1] {
            return Err(io::Error::other("the tunnels refused the token"));
        }
        stream.set_read_timeout(Some(wait + ANSWER_TIMEOUT))?;
        write_frame(&mut stream, request)?;
        read_frame(&mut stream)
    }
}

impl LiveSource for LiveClient {
    fn live_poll(&self, id: Uuid, since: u64, wait: Duration) -> LivePoll {
        let wait_ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
        let request = Writer::default()
            .u8(LIVE_POLL)
            .bytes(id.as_bytes())
            .bytes(&since.to_le_bytes())
            .u32(wait_ms)
            .0;
        match self.call(&request, wait) {
            Ok(frame) => crate::live::decode_poll(&frame).unwrap_or(LivePoll::Unknown),
            Err(_) => LivePoll::Unknown,
        }
    }

    fn live_list(&self) -> Vec<LiveListEntry> {
        match self.call(&[LIST_LIVE], Duration::ZERO) {
            Ok(frame) => crate::live::decode_list(&frame).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }
}

/// Asks a tunnels process to stop (after its races), as `SIGTERM` would.
/// It knows nothing of the lobby, so it never syncs.
pub fn request_shutdown(address: &str, token: &str) -> io::Result<()> {
    let remote = RemoteTunnels::new(address.into(), token.into(), Ipv4Addr::UNSPECIFIED);
    let mut stream = remote.open(false)?;
    write_frame(&mut stream, &[SHUTDOWN])?;
    read_frame(&mut stream)?;
    Ok(())
}

/// The tunnels' side: answers the lobby. `stop` is called on a shutdown
/// request. Returns the address it listens on.
pub fn serve(
    listen: &str,
    token: String,
    tunnel: Arc<Mutex<RaceTunnel>>,
    stop: Arc<dyn Fn() + Send + Sync>,
) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(listen)?;
    let address = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let (token, tunnel, stop) = (token.clone(), Arc::clone(&tunnel), Arc::clone(&stop));
            thread::spawn(move || {
                if let Err(error) = answer(stream, &token, &tunnel, &*stop) {
                    if error.kind() != io::ErrorKind::UnexpectedEof {
                        log_warn!("Tunnels: control connection ended: {error}");
                    }
                }
            });
        }
    });
    Ok(address)
}

fn answer(
    mut stream: TcpStream,
    token: &str,
    tunnel: &Mutex<RaceTunnel>,
    stop: &dyn Fn(),
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // A greeting must come at once; after it, the lobby may be idle for long.
    stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    let greeting = read_frame(&mut stream)?;
    let mut r = Reader(&greeting);
    let accepted = r.bytes(GREETING.len()) == Some(GREETING)
        && r.string()
            .is_some_and(|given| given.as_bytes() == token.as_bytes());
    if !accepted {
        log_warn!("Tunnels: refused a control connection with a wrong token");
        return write_frame(&mut stream, &[0]);
    }
    write_frame(&mut stream, &[1])?;
    stream.set_read_timeout(None)?;
    loop {
        let request = read_frame(&mut stream)?;
        let mut r = Reader(&request);
        let op = r.u8().ok_or_else(invalid)?;
        if op == SHUTDOWN {
            log_info!("Tunnels: asked to stop");
            stop();
            return write_frame(&mut stream, &[]);
        }
        // Live polls wait on the hub, which must happen without the tunnel
        // locked: holding it would stop race traffic being forwarded.
        if op == LIVE_POLL {
            let id = read_uuid(&mut r).ok_or_else(invalid)?;
            let since = u64::from_le_bytes(
                r.bytes(8)
                    .ok_or_else(invalid)?
                    .try_into()
                    .ok()
                    .ok_or_else(invalid)?,
            );
            let wait_ms = r.u32().ok_or_else(invalid)?;
            let hub = tunnel.lock().expect("tunnels lock").live_hub();
            let poll = hub.live_poll(
                id,
                since,
                Duration::from_millis(u64::from(wait_ms).min(30_000)),
            );
            write_frame(&mut stream, &crate::live::encode_poll(&poll))?;
            continue;
        }
        if op == LIST_LIVE {
            let hub = tunnel.lock().expect("tunnels lock").live_hub();
            write_frame(&mut stream, &crate::live::encode_list(&hub.live_list()))?;
            continue;
        }
        let reply = {
            let mut tunnel = tunnel.lock().expect("tunnels lock");
            handle(op, &mut r, &mut tunnel).ok_or_else(invalid)?
        };
        write_frame(&mut stream, &reply)?;
    }
}

/// One request; `None` if it is malformed.
fn handle(op: u8, r: &mut Reader, tunnel: &mut RaceTunnel) -> Option<Vec<u8>> {
    let done = Vec::new();
    match op {
        SYNC => {
            let snapshot = Snapshot::read(r)?;
            sync(tunnel, &snapshot);
            Some(done)
        }
        SET_PLAYER => {
            let pid = r.u32()?;
            tunnel.set_player(pid, r.string()?.parse().ok()?);
            Some(done)
        }
        FORGET => {
            tunnel.forget(r.u32()?);
            ports_gauge(tunnel);
            Some(done)
        }
        PORT => {
            let (viewer, target) = (r.u32()?, r.u32()?);
            let reply = match tunnel.port(viewer, target) {
                Ok(port) => Writer::default().u8(1).u16(port),
                Err(error) => Writer::default().u8(0).string(&error.to_string()),
            };
            ports_gauge(tunnel);
            Some(reply.0)
        }
        TARGET => {
            let (viewer, number) = (r.u32()?, r.u16()?);
            Some(match tunnel.target(viewer, number) {
                Some(pid) => Writer::default().u8(1).u32(pid).0,
                None => vec![0],
            })
        }
        START_MATCH => {
            let id = read_uuid(r)?;
            let pids = read_pids(r)?;
            tunnel.start_match(id, &pids, read_info(r)?);
            Some(done)
        }
        ADD_PLAYER => {
            let session = read_uuid(r)?;
            tunnel.add_player(session, r.u32()?);
            Some(done)
        }
        END_MATCH => {
            tunnel.end_match(read_uuid(r)?);
            Some(done)
        }
        ENABLE_FAKE => {
            let pid = r.u32()?;
            let name = r.string()?;
            tunnel.enable_fake_station(pid, &name);
            Some(done)
        }
        ENABLE_SEAT_WARMER => {
            let pid = r.u32()?;
            let name = r.string()?;
            let mode = r.u8()?;
            let track = r.u8()?;
            let difficulty = r.u8()?;
            let grace = Duration::from_millis(u64::from(r.u32()?));
            tunnel.enable_seat_warmer(
                pid,
                &name,
                crate::fakestation::SeatWarmerConfig {
                    mode,
                    track,
                    difficulty,
                    grace,
                },
            );
            Some(done)
        }
        SEAT_WARMER_READY => Some(match tunnel.seat_warmer_ready() {
            Some(pid) => Writer::default().u8(1).u32(pid).0,
            None => vec![0],
        }),
        RETIRE_SEAT_WARMER => {
            tunnel.retire_seat_warmer(r.u32()?);
            ports_gauge(tunnel);
            Some(done)
        }
        FORGET_STANDIN => {
            tunnel.forget_standin(r.u32()?);
            Some(done)
        }
        SET_STANDIN_PEERS => {
            let present = read_pids(r)?;
            tunnel.set_standin_peers(&present);
            Some(done)
        }
        ADD_PEER_PLAYER => {
            let pid = r.u32()?;
            let count = r.u32()?.min(16);
            let urls = (0..count).map(|_| r.string()).collect::<Option<Vec<_>>>()?;
            tunnel.add_peer_player(pid, &urls);
            Some(done)
        }
        PEER_STATION => {
            let (viewer, target) = (r.u32()?, r.u32()?);
            let reply = url_reply(tunnel.peer_station(viewer, target));
            ports_gauge(tunnel);
            Some(reply)
        }
        SET_PEER_ID => {
            let (standin, peer, remote) = (r.u32()?, r.u32()?, r.u32()?);
            tunnel.set_peer_id(standin, peer as usize, remote);
            Some(done)
        }
        PEER_ENTRY => {
            let reply = url_reply(tunnel.peer_entry(r.u32()?));
            ports_gauge(tunnel);
            Some(reply)
        }
        _ => None,
    }
}

/// A station URL or why there is none, as `url_answer` reads it.
fn url_reply(url: io::Result<String>) -> Vec<u8> {
    match url {
        Ok(url) => Writer::default().u8(1).string(&url).0,
        Err(error) => Writer::default().u8(0).string(&error.to_string()).0,
    }
}

fn url_answer(answer: &[u8]) -> io::Result<String> {
    let mut r = Reader(answer);
    match r.u8() {
        Some(1) => r.string().ok_or_else(invalid),
        Some(0) => Err(io::Error::other(r.string().unwrap_or_default())),
        _ => Err(invalid()),
    }
}

fn ports_gauge(tunnel: &RaceTunnel) {
    crate::metrics::set("splitsecpc_race_tunnel_ports", "", tunnel.ports());
}

/// Makes the tunnels agree with what the lobby knows.
fn sync(tunnel: &mut RaceTunnel, snapshot: &Snapshot) {
    let mut forgotten = 0;
    for (pid, address) in tunnel.players() {
        match snapshot.players.get(&pid) {
            None => {
                tunnel.forget(pid);
                forgotten += 1;
            }
            // Setting a player again forgets where their ports saw them
            // from, so only a move is passed on.
            Some(&now) if now != address => tunnel.set_player(pid, now),
            Some(_) => {}
        }
    }
    let known: Vec<u32> = tunnel.players().into_iter().map(|(pid, _)| pid).collect();
    for (&pid, &address) in &snapshot.players {
        if !known.contains(&pid) {
            tunnel.set_player(pid, address);
        }
    }
    let running = tunnel.sessions();
    for &session in &running {
        if !snapshot.sessions.contains_key(&session) {
            tunnel.end_match(session);
        }
    }
    let unknown = snapshot
        .sessions
        .keys()
        .filter(|id| !running.contains(id))
        .count();
    // Stand-in stations: keep the ones the lobby still lists (their
    // sessions come from the tunnels' own saved state), create any it
    // knows and these do not, and re-apply the pairs.
    let standing = tunnel.fakes();
    for &pid in &standing {
        if !snapshot.fakes.contains_key(&pid) {
            if tunnel.is_seat_warmer(pid) {
                tunnel.retire_seat_warmer(pid);
            } else {
                tunnel.forget_standin(pid);
            }
        }
    }
    for (&pid, name) in &snapshot.fakes {
        let wanted_seat = snapshot.seat_warmers.get(&pid).copied();
        if let Some(config) = wanted_seat {
            if !standing.contains(&pid) || !tunnel.is_seat_warmer(pid) {
                tunnel.enable_seat_warmer(pid, name, config);
            }
        } else if !standing.contains(&pid) || tunnel.is_seat_warmer(pid) {
            tunnel.enable_fake_station(pid, name);
        }
    }
    for (&(standin, peer), &remote) in &snapshot.peer_ids {
        tunnel.set_peer_id(standin, peer as usize, remote);
    }
    for group in &snapshot.standin_peers {
        tunnel.set_standin_peers(group);
    }
    // Peer servers' players: any the lobby no longer lists are forgotten,
    // the rest (and any new ones) are given their station addresses again.
    for pid in tunnel.remote_players() {
        if !snapshot.peer_players.contains_key(&pid) {
            tunnel.forget(pid);
        }
    }
    for (&pid, urls) in &snapshot.peer_players {
        tunnel.add_peer_player(pid, urls);
    }
    ports_gauge(tunnel);
    log_info!(
        "Tunnels: synced with the lobby: {} players ({forgotten} forgotten), {} sessions, {} stand-ins{}",
        snapshot.players.len(),
        snapshot.sessions.len(),
        snapshot.fakes.len(),
        if unknown > 0 {
            format!(", {unknown} unknown here and left unrecorded")
        } else {
            String::new()
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn info() -> MatchInfo {
        MatchInfo {
            lobby: 3,
            host: 1000,
            mode: Some(0),
            visibility: None,
        }
    }

    fn tunnels() -> (Arc<Mutex<RaceTunnel>>, String) {
        // Ports from 40200 up, away from a server running on this machine.
        let tunnel = Arc::new(Mutex::new(RaceTunnel::new(Ipv4Addr::LOCALHOST, 40200)));
        let address = serve(
            "127.0.0.1:0",
            "secret".into(),
            Arc::clone(&tunnel),
            Arc::new(|| {}),
        )
        .unwrap();
        (tunnel, address.to_string())
    }

    #[test]
    fn the_lobby_drives_a_tunnels_process() {
        let (tunnel, address) = tunnels();
        let mut remote = RemoteTunnels::new(address, "secret".into(), Ipv4Addr::LOCALHOST);
        remote.connect_now();
        remote.set_player(1000, "127.0.0.1:5000".parse().unwrap());
        remote.set_player(1001, "127.0.0.1:5001".parse().unwrap());
        let port = remote.port(1000, 1001).unwrap();
        assert_eq!(remote.target(1000, port), Some(1001));
        assert_eq!(remote.target(1001, port), None);
        remote.start_match(mid(7), &[1000, 1001], info());
        assert_eq!(tunnel.lock().unwrap().sessions(), [mid(7)]);
        remote.end_match(mid(7));
        assert!(tunnel.lock().unwrap().sessions().is_empty());
        remote.forget(1001);
        assert_eq!(
            tunnel.lock().unwrap().players(),
            [(1000, "127.0.0.1:5000".parse().unwrap())]
        );
    }

    #[test]
    fn a_tunnels_process_is_told_about_the_standin_stations() {
        let (tunnel, address) = tunnels();
        let mut remote = RemoteTunnels::new(address, "secret".into(), Ipv4Addr::LOCALHOST);
        remote.connect_now();
        remote.enable_fake_station(1024, "Stand-in");
        remote.enable_fake_station(1025, "Stand-in 2");
        remote.set_standin_peers(&[1024, 1025]);
        assert_eq!(tunnel.lock().unwrap().fakes(), [1024, 1025]);
        // The lobby's snapshot carries them, so a tunnels process that
        // restarted empty gets them back on the next sync.
        let saved = remote.save();
        let (fresh, fresh_address) = tunnels();
        let mut again = RemoteTunnels::new(fresh_address, "secret".into(), Ipv4Addr::LOCALHOST);
        again.restore(&saved).unwrap();
        again.connect_now();
        assert_eq!(fresh.lock().unwrap().fakes(), [1024, 1025]);
        // A stand-in leaving its lobby keeps its station (the pool reuses
        // it) and only loses its sessions; the call must reach the tunnel.
        again.forget_standin(1025);
        assert_eq!(fresh.lock().unwrap().fakes(), [1024, 1025]);
    }

    #[test]
    fn a_tunnels_process_is_told_about_a_seat_warmer_and_retires_it() {
        let (tunnel, address) = tunnels();
        let mut remote = RemoteTunnels::new(address, "secret".into(), Ipv4Addr::LOCALHOST);
        remote.connect_now();
        let config = crate::fakestation::SeatWarmerConfig {
            mode: 0,
            track: 7,
            difficulty: 1,
            grace: Duration::from_secs(5),
        };
        remote.enable_seat_warmer(1030, "Seat", config);
        assert!(tunnel.lock().unwrap().is_seat_warmer(1030));
        // Its config travels in the snapshot, so a fresh tunnels process
        // creates it as a seat-warmer host too.
        let saved = remote.save();
        let (fresh, fresh_address) = tunnels();
        let mut again = RemoteTunnels::new(fresh_address, "secret".into(), Ipv4Addr::LOCALHOST);
        again.restore(&saved).unwrap();
        again.connect_now();
        assert!(fresh.lock().unwrap().is_seat_warmer(1030));
        // Retiring drops the fake station from the tunnels process.
        again.retire_seat_warmer(1030);
        assert!(fresh.lock().unwrap().fakes().is_empty());
        assert!(!again
            .save()
            .windows(4)
            .any(|w| w == 1030u32.to_le_bytes().as_slice()));
    }

    #[test]
    fn a_restarted_lobby_brings_the_tunnels_back_in_step() {
        let (tunnel, address) = tunnels();
        let mut before = RemoteTunnels::new(address.clone(), "secret".into(), Ipv4Addr::LOCALHOST);
        before.connect_now();
        before.set_player(1000, "127.0.0.1:5000".parse().unwrap());
        before.set_player(1001, "127.0.0.1:5001".parse().unwrap());
        before.start_match(mid(8), &[1000, 1001], info());
        let saved = before.save();
        drop(before);
        // While the lobby was down, nothing changed: the tunnels keep it all.
        let mut after = RemoteTunnels::new(address.clone(), "secret".into(), Ipv4Addr::LOCALHOST);
        after.restore(&saved).unwrap();
        after.connect_now();
        assert_eq!(tunnel.lock().unwrap().players().len(), 2);
        assert_eq!(tunnel.lock().unwrap().sessions(), [mid(8)]);
        // A lobby that lost its state takes the tunnels' along with it.
        let mut fresh = RemoteTunnels::new(address, "secret".into(), Ipv4Addr::LOCALHOST);
        fresh.connect_now();
        assert!(tunnel.lock().unwrap().players().is_empty());
        assert!(tunnel.lock().unwrap().sessions().is_empty());
    }

    #[test]
    fn a_restoring_lobby_sends_its_whole_snapshot_first() {
        let (tunnel, address) = tunnels();
        let mut before = RemoteTunnels::new(address.clone(), "secret".into(), Ipv4Addr::LOCALHOST);
        before.connect_now();
        before.set_player(1000, "127.0.0.1:5000".parse().unwrap());
        before.set_player(1001, "127.0.0.1:5001".parse().unwrap());
        let port = before.port(1000, 1001).unwrap();
        drop(before);
        // A lobby whose saved snapshot lacked a player tells them again from
        // its connections before it connects: nobody's ports are lost.
        let mut after = RemoteTunnels::new(address, "secret".into(), Ipv4Addr::LOCALHOST);
        after.set_player(1000, "127.0.0.1:5000".parse().unwrap());
        assert_eq!(tunnel.lock().unwrap().players().len(), 2);
        after.set_player(1001, "127.0.0.1:5001".parse().unwrap());
        after.connect_now();
        assert_eq!(after.port(1000, 1001).unwrap(), port);
    }

    #[test]
    fn a_live_poll_reads_the_hub_in_the_tunnels_process() {
        use crate::live::{LiveFrame, LivePoll, LiveSource};

        let (tunnel, address) = tunnels();
        let waiting_address = address.clone();
        let client = LiveClient::new(address, "secret".into());
        assert!(matches!(
            client.live_poll(mid(7), 0, Duration::ZERO),
            LivePoll::Unknown
        ));
        {
            let mut guard = tunnel.lock().unwrap();
            guard.start_match(mid(7), &[1000, 1001], info());
            guard.live_hub().append(
                mid(7),
                vec![LiveFrame {
                    t: 0,
                    sender: 1000,
                    car: 7,
                    x: 1.0,
                    y: 2.0,
                    z: 3.0,
                    steering: 127,
                    place: 2,
                    extra: 0,
                }],
                Vec::new(),
                None,
                None,
            );
        }
        let LivePoll::Reset(snapshot) = client.live_poll(mid(7), 0, Duration::ZERO) else {
            panic!("expected a snapshot");
        };
        assert_eq!(snapshot.frames.len(), 1);
        assert_eq!(
            client.live_list(),
            [LiveListEntry {
                id: mid(7),
                track: None,
                mode: Some(0),
                visibility: None,
            }]
        );
        // A poll already waiting is released by the next batch.
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = LiveClient::new(waiting_address, "secret".into());
        let seen = std::thread::spawn(move || {
            let _ = tx.send(waiting.live_poll(mid(7), snapshot.seq, Duration::from_secs(10)));
        });
        std::thread::sleep(Duration::from_millis(100));
        tunnel.lock().unwrap().live_hub().append(
            mid(7),
            vec![LiveFrame {
                t: 250,
                sender: 1000,
                car: 7,
                x: 2.0,
                y: 2.0,
                z: 3.0,
                steering: 127,
                place: 2,
                extra: 0,
            }],
            Vec::new(),
            None,
            None,
        );
        let LivePoll::Batches { batches, .. } = rx.recv().unwrap() else {
            panic!("expected the published batch");
        };
        assert_eq!(batches[0].frames[0].t, 250);
        seen.join().unwrap();
    }

    #[test]
    fn asking_to_stop_leaves_the_players_alone() {
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tunnel = Arc::new(Mutex::new(RaceTunnel::new(Ipv4Addr::LOCALHOST, 40300)));
        let flag = Arc::clone(&stopped);
        let address = serve(
            "127.0.0.1:0",
            "secret".into(),
            Arc::clone(&tunnel),
            Arc::new(move || flag.store(true, std::sync::atomic::Ordering::Relaxed)),
        )
        .unwrap()
        .to_string();
        let mut lobby = RemoteTunnels::new(address.clone(), "secret".into(), Ipv4Addr::LOCALHOST);
        lobby.connect_now();
        lobby.set_player(1000, "127.0.0.1:5000".parse().unwrap());
        request_shutdown(&address, "secret").unwrap();
        assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(tunnel.lock().unwrap().players().len(), 1);
    }

    #[test]
    fn a_wrong_token_gets_nothing() {
        let (tunnel, address) = tunnels();
        let mut remote = RemoteTunnels::new(address, "guess".into(), Ipv4Addr::LOCALHOST);
        remote.connect_now();
        remote.set_player(1000, "127.0.0.1:5000".parse().unwrap());
        assert!(remote.port(1000, 1000).is_err());
        assert!(tunnel.lock().unwrap().players().is_empty());
    }
}
