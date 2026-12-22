//! Gatherings (the game's lobbies), kept in memory.
//!
//! The method numbers and formats follow Back on Air's replacement server,
//! <https://github.com/xenophobentx/back-on-air> (`tools/online/rdvd/matchmaking.py`,
//! MIT, Copyright (c) 2026 xenophobentx). Invitations follow the usual Quazal method
//! numbers and structure instead, as that server has none. They and the
//! notification layout are unverified.

use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::accounts::Accounts;
use crate::fakestation::SeatWarmerConfig;
use crate::metrics;
use crate::peer::{self, is_peer_gid, is_peer_pid};
use crate::racetunnel::RaceTunnels;
use crate::rmc::{Reader, Writer};
use crate::stats::ModeCounts;
use crate::tunnel::{virtual_address, VirtualAddress};
use uuid::Uuid;

/// RendezVous::InvalidGID and RendezVous::SessionFull
const ERROR_ACCESS_DENIED: u32 = 0x8001_0006;
const ERROR_INVALID_GID: u32 = 0x8003_006d;
const ERROR_SESSION_FULL: u32 = 0x8003_00c8;

/// Notification types.
pub(crate) const NOTIFY_JOIN: u32 = 3001;
const NOTIFY_LEAVE: u32 = 3002;
const NOTIFY_GONE: u32 = 109_000;

const MAX_GATHERINGS: usize = 256;
const MAX_TAIL: usize = 256;
const MAX_RESULTS: u32 = 20;

#[derive(Debug, Clone)]
pub(crate) struct Gathering {
    pub(crate) kind: String,
    /// ID, owner PID and host PID.
    pub(crate) id: u32,
    pub(crate) owner: u32,
    pub(crate) host: u32,
    pub(crate) min: u16,
    pub(crate) max: u16,
    /// Participation policy, policy argument, flags and state.
    pub(crate) settings: [u32; 4],
    pub(crate) description: String,
    /// Type specific data, which the server need not understand.
    pub(crate) tail: Vec<u8>,
    pub(crate) participants: Vec<u32>,
}

impl Gathering {
    /// Reads an `AnyDataHolder`: class name, length, then the same data again
    /// as a buffer.
    pub(crate) fn read(reader: &mut Reader) -> Option<Self> {
        let kind = reader.string()?;
        reader.u32()?;
        let mut body = Reader(reader.buffer()?);
        let gathering = Gathering {
            kind,
            id: body.u32()?,
            owner: body.u32()?,
            host: body.u32()?,
            min: body.u16()?,
            max: body.u16()?,
            settings: [body.u32()?, body.u32()?, body.u32()?, body.u32()?],
            description: body.string()?,
            tail: body.0.to_vec(),
            participants: Vec::new(),
        };
        let reasonable = gathering.kind.len() <= 32
            && gathering.description.len() <= 256
            && gathering.tail.len() <= MAX_TAIL;
        reasonable.then_some(gathering)
    }

    /// One of the ten trailing u32 attributes the game sends with a lobby.
    fn attribute(&self, index: usize) -> Option<u32> {
        let start = index.checked_mul(4)?;
        let bytes = self.tail.get(start..start + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// The mode's slot in `ModeCounts`: race, elimination or survival. Seen from
    /// the game on 2026-12-04 in public and private lobbies: 0 race, 3
    /// elimination, 7 survival.
    fn mode(&self) -> Option<usize> {
        match self.attribute(1)? {
            0 => Some(0),
            3 => Some(1),
            7 => Some(2),
            _ => None,
        }
    }

    /// Attribute 0 is 1 for a public lobby and 2 for a private one.
    pub(crate) fn is_public(&self) -> Option<bool> {
        match self.attribute(0)? {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub(crate) fn write(&self, writer: Writer) -> Writer {
        let mut body = Writer::default()
            .u32(self.id)
            .u32(self.owner)
            .u32(self.host)
            .u16(self.min)
            .u16(self.max);
        for setting in self.settings {
            body = body.u32(setting);
        }
        let body = body.string(&self.description).bytes(&self.tail).0;
        writer
            .string(&self.kind)
            .u32(body.len() as u32 + 4)
            .buffer(&body)
    }
}

/// The gatherings in a `FindByType` answer: a count, then each.
pub(crate) fn read_gatherings(data: &[u8]) -> Option<Vec<Gathering>> {
    let mut reader = Reader(data);
    let count = reader.u32()?.min(MAX_RESULTS);
    (0..count).map(|_| Gathering::read(&mut reader)).collect()
}

/// Adds who the station belongs to, which the game needs when joining.
fn tag_url(url: &str, pid: u32) -> String {
    let kept: Vec<&str> = url
        .split(';')
        .filter(|part| !part.starts_with("PID=") && !part.starts_with("RVCID="))
        .collect();
    format!("{};PID={pid};RVCID={pid}", kept.join(";"))
}

/// The address and port of a station URL.
fn endpoint(url: &str) -> Option<(&str, &str)> {
    let field = |name| {
        url.split([':', ';'])
            .find_map(|part| part.strip_prefix(name))
            .map(|value| value.trim_start_matches('/'))
    };
    Some((field("/address=")?, field("port=")?))
}

fn boolean(value: bool) -> Vec<u8> {
    vec![u8::from(value)]
}

/// Something to tell a player about a gathering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub to: u32,
    pub source: u32,
    pub kind: u32,
    pub parameters: [u32; 2],
    pub text: String,
}

/// A pending invitation into a gathering.
struct Invitation {
    gathering: u32,
    guest: u32,
    message: String,
}

const MAX_INVITATIONS: usize = 1024;

fn invitation_list<'a>(invitations: impl Iterator<Item = &'a Invitation>) -> Vec<u8> {
    let found: Vec<&Invitation> = invitations.take(MAX_RESULTS as usize).collect();
    found
        .iter()
        .fold(Writer::default().u32(found.len() as u32), |w, i| {
            w.u32(i.gathering).u32(i.guest).string(&i.message)
        })
        .0
}

fn read_pids(reader: &mut Reader) -> Option<Vec<u32>> {
    let count = reader.u32()?.min(16);
    (0..count).map(|_| reader.u32()).collect()
}

fn read_pids_unbounded(reader: &mut Reader) -> Option<Vec<u32>> {
    (0..reader.u32()?).map(|_| reader.u32()).collect()
}

#[derive(Default)]
pub struct Matchmaking {
    invitations: Vec<Invitation>,
    names: HashMap<u32, String>,
    /// Set to send players' traffic to each other through us.
    pub race_tunnel: Option<Box<dyn RaceTunnels>>,
    /// Who accepted whom, stored both ways.
    friendships: HashSet<(u32, u32)>,
    /// (who blocked, whom), as kept in the database. Everybody else is a friend.
    pub blocks: HashSet<(u32, u32)>,
    notices: Vec<Notice>,
    gatherings: BTreeMap<u32, Gathering>,
    last_id: u32,
    stations: HashMap<u32, Vec<String>>,
    /// Players whose patched game uses a virtual address, and the IP address
    /// they signed in from.
    tunnelled: HashMap<u32, (VirtualAddress, IpAddr)>,
    /// The accounts store, for recording the matches that are started.
    pub accounts: Option<Arc<dyn Accounts>>,
    /// Lobby ID to the match row its last launch created.
    matches: HashMap<u32, Uuid>,
    /// Fake players for public lobbies, so their automatic countdown
    /// starts: two when only the host is in, one beside a second real
    /// player. They have no connection of their own.
    standins: Vec<Standin>,
    /// The stand-in is a real station answered by the server itself
    /// (`SPLITSECPC_STANDIN_PEER`): its station URL is its own tunnel port
    /// instead of the host's.
    pub standin_peer: bool,
    /// How many stand-in stations may exist in total (the pool);
    /// `None` is unlimited. Stand-ins are allocated lazily as lobbies
    /// need them.
    standin_limit: Option<usize>,
    /// How long after a public lobby is created its stand-in
    /// top-up waits (`SPLITSECPC_STANDIN_DELAY_SECS`, default
    /// 12 s when the pool is configured, 0 = immediate): a real
    /// guest joining during the countdown cannot sync with the
    /// host (seen live 2026-12-12: the host does not complete a
    /// new station's join while its countdown runs, and the
    /// guest times out at ~6.5 s), but joining during WAITING
    /// syncs promptly. Delaying the top-up keeps the lobby in
    /// WAITING long enough for a late guest to arrive and sync
    /// first; the stand-ins then join as joiners toward it -
    /// the direction that works.
    standin_delay: Duration,
    /// Lobby ID to when its delayed stand-in top-up falls due.
    standin_due: HashMap<u32, Instant>,
    /// Virtual "Stand-in" friend (`SPLITSECPC_STANDIN_INVITES=1`): shown in
    /// friends lists and accepts private-lobby invites by adding one
    /// stand-in from the pool per invite. Read from the environment at
    /// startup, not saved.
    standin_invites: bool,
    /// Stand-ins invited through the virtual friend, and which player
    /// invited them, so removing the friend removes the stand-ins that
    /// player added. Transient; restored stand-ins fall back to their
    /// lobby's owner.
    standin_added_by: HashMap<u32, u32>,
    /// The player whose join is being handled right now: a stand-in the
    /// join displaces is not announced to them, since they never saw it
    /// (the game dereferenced a missing player on that leave notice and
    /// crashed, 2026-12-16).
    joining: Option<u32>,
    /// Peering (`SPLITSECPC_PEERS`): the manager thread's channels. Absent
    /// when peering is off.
    peering: Option<peer::Handle>,
    /// Players of peer servers, by synthetic PID: which peer and the name.
    /// They have entries in `names` and `stations` too, so that friends
    /// lists and lookups treat them as signed in.
    peer_players: HashMap<u32, PeerPlayer>,
    /// The key of the last mirror snapshot sent to the manager.
    peer_sent: Vec<u8>,
    /// Live per-peer observer numbers, shared with the peering manager;
    /// only present when peering is enabled.
    peer_stats: Arc<Mutex<Vec<peer::PeerStats>>>,
    /// Peer public lobbies that hold an allowlisted player, as last reported
    /// by the peering manager; stand-ins are only added to these.
    allowed_peer_lobbies: HashSet<u32>,
    /// Active seat-warmer host stations, one per game mode (0 race,
    /// 3 elimination, 7 survival), and the pre-hosted public lobby each owns
    /// until a real guest has synced and stayed long enough.
    seat_warmers: BTreeMap<u8, SeatWarmer>,
    /// Configured seat-warmer settings by mode. While a mode is configured,
    /// an absent seat-warmer lobby for it is created again after a handoff or
    /// removal (when no real public lobby of that mode is open). Read from
    /// the environment on every start, not saved.
    seat_warmer_settings: BTreeMap<u8, SeatWarmerSettings>,
    /// When a failed seat-warmer creation for a mode may be tried again.
    seat_warmer_retry_at: BTreeMap<u8, Instant>,
    /// Next time an idle auto-track seat warmer for a mode may check whether
    /// its map still needs the most data and rotate to another track.
    /// Transient: not saved.
    seat_warmer_track_check: BTreeMap<u8, Instant>,
    /// After a handoff, the guest whose new public lobby should receive
    /// fresh stand-ins at once, and how long to wait for it.
    seat_warmer_rejoin: BTreeMap<u8, SeatWarmerRejoin>,
    /// Next account/display index for a new stand-in station, kept across
    /// retirements so names and accounts are never reused for another pid.
    next_standin: usize,
    /// Probes peers asked of our players' games, for the server to make.
    probes: Vec<(u32, String)>,
}

/// A player of a peer server, known here by a synthetic PID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPlayer {
    pub peer: usize,
    pub name: String,
}

#[derive(Clone)]
struct Standin {
    pid: u32,
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeatWarmerSettings {
    pub mode: u8,
    /// A fixed track, or `None` to prefer maps without track data and fall
    /// back to the mode's usual default when every map already has data.
    pub track: Option<u8>,
    pub difficulty: u8,
    pub grace: Duration,
}

#[derive(Clone, Copy)]
struct SeatWarmer {
    pid: u32,
    config: SeatWarmerConfig,
    gathering: u32,
}

/// How long after a handoff the server waits for the guest's own public
/// lobby before arming the next seat-warmer lobby for that mode.
const SEAT_WARMER_REJOIN_WAIT: Duration = Duration::from_secs(20);
/// How often an idle auto-track seat warmer re-checks which track of its
/// mode needs road-map data most and may rotate to it.
const SEAT_WARMER_TRACK_CHECK: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct SeatWarmerRejoin {
    guest: u32,
    until: Instant,
}

/// One player's place in a [`StateSnapshot`] (see [`Matchmaking::snapshot`]).
#[derive(Debug, Clone, Serialize)]
pub struct PlayerState {
    pub pid: u32,
    pub name: Option<String>,
    /// Station URLs as registered; they hold the player's address.
    pub stations: Vec<String>,
    /// The open lobby the player is in, if any.
    pub lobby: Option<u32>,
    pub standin: bool,
    /// A patched game on a virtual address.
    pub tunnelled: bool,
    /// A player of a peer server (`SPLITSECPC_PEERS`) under a synthetic PID,
    /// and which peer, by its place in the list.
    pub peer: Option<usize>,
}

/// One open lobby in a [`StateSnapshot`].
#[derive(Debug, Clone, Serialize)]
pub struct LobbyState {
    pub id: u32,
    pub kind: String,
    pub owner: u32,
    pub host: u32,
    pub description: String,
    pub min: u16,
    pub max: u16,
    /// Participation policy, policy argument, flags and state, as sent.
    pub settings: [u32; 4],
    /// From attribute 0 when understood (1 public, 2 private).
    pub public: Option<bool>,
    /// "race", "elimination" or "survival" when the tail is understood.
    pub mode: Option<&'static str>,
    /// The game's trailing lobby attributes, as sent.
    pub attributes: Vec<u32>,
    pub participants: Vec<u32>,
    /// The match row of the lobby's last launch, while known.
    pub match_id: Option<Uuid>,
}

/// One public lobby as the website shows it: no addresses, no station
/// URLs, nothing about a player but the name the lobby shows.
#[derive(Debug, Clone, Serialize)]
pub struct PublicLobby {
    pub id: u32,
    pub mode: Option<&'static str>,
    pub min: u16,
    pub max: u16,
    pub players: Vec<PublicLobbyPlayer>,
    /// The match row of the lobby's last launch, while known; the website
    /// links it only while that match is live.
    pub match_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicLobbyPlayer {
    pub name: String,
    pub standin: bool,
}

/// One pending invitation in a [`StateSnapshot`].
#[derive(Debug, Clone, Serialize)]
pub struct InvitationState {
    pub gathering: u32,
    pub guest: u32,
    pub message: String,
}

/// The operator snapshot: open lobbies, registered players (stand-ins
/// among them, flagged) and pending invitations, all at once.
#[derive(Debug, Clone, Serialize)]
pub struct StateSnapshot {
    pub lobbies: Vec<LobbyState>,
    pub players: Vec<PlayerState>,
    pub invitations: Vec<InvitationState>,
    pub newest_lobby: u32,
}

/// A PID no real account reaches in practice. The accounts sequence starts at
/// 1000 and would need millions of registrations to get here.
const STANDIN_PID: u32 = 0x00FF_FFFF;
/// The virtual "Stand-in" entry's PID: no account and no station uses it.
/// Distinct from `STANDIN_PID` (the older lobby-only stand-in listing) and
/// from peering's synthetic PIDs (`0x2000_0000...`).
pub(crate) const VIRTUAL_STANDIN_PID: u32 = 0x00FF_FFFE;
/// The virtual friend entry's name. Reserved by `accounts::valid_name`, so
/// no player can register it.
pub(crate) const VIRTUAL_STANDIN_NAME: &str = "Stand-in";

/// `base` for the first of a series, `base 2`, `base 3`, ... after that
/// (capped at the game's 16-character name limit).
fn suffixed(base: &str, index: usize) -> String {
    if index == 0 {
        base.to_string()
    } else {
        format!("{base} {}", index + 1).chars().take(16).collect()
    }
}

/// The display name for stand-in `index`: the `index`-th surname from
/// the fixed AI driver table (`aidrivers::pool_driver_name`, `AI` past
/// the pool's end) - one server-published name in participant lists,
/// join notifications and the stand-in's own player data/slot alike, so
/// the lobby name cannot desync from the name the host caches at join
/// (e.g. for its "player left" toast) or between races; only the
/// published car follows the per-race rating pick.
fn standin_display_name(index: usize) -> String {
    crate::aidrivers::pool_driver_name(index)
        .unwrap_or("AI")
        .to_string()
}

impl Matchmaking {
    /// Enables the public-lobby stand-in with the fixed AI-table name and
    /// the station URL the game is given for it. Its own traffic never
    /// arrives.
    pub fn set_standin(&mut self) {
        self.standins = vec![Standin {
            pid: STANDIN_PID,
            name: standin_display_name(0),
        }];
        self.next_standin = self.next_standin.max(self.standins.len());
    }

    /// The stand-ins as real stations (`SPLITSECPC_STANDIN_PEER`): dedicated
    /// account PIDs the race tunnel answers for. (Tests seed the pool this
    /// way; production allocates lazily through `set_standin_pool`.)
    #[cfg(test)]
    pub fn set_standin_peers(&mut self, peers: &[(u32, String)]) {
        self.standins = peers
            .iter()
            .map(|(pid, name)| Standin {
                pid: *pid,
                name: name.clone(),
            })
            .collect();
        self.next_standin = self.next_standin.max(self.standins.len());
        self.standin_peer = true;
        // A seeded pool does not grow.
        self.standin_limit = Some(self.standins.len());
    }

    /// Configures the stand-in pool for real stations
    /// (`SPLITSECPC_STANDIN_PEER`): at most `limit` stations may exist in
    /// total (`None`: unlimited), allocated lazily as lobbies need them.
    /// Display names always come from the fixed AI driver table (one
    /// surname per station); accounts keep the `Stand-in N` series.
    pub fn set_standin_pool(&mut self, limit: Option<usize>) {
        self.standin_limit = limit;
        self.standin_peer = true;
        // Delayed top-up (see the `standin_delay` field):
        // SPLITSECPC_STANDIN_DELAY_SECS, default 12, 0 = immediate.
        self.standin_delay = Duration::from_secs(
            std::env::var("SPLITSECPC_STANDIN_DELAY_SECS")
                .ok()
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(12),
        );
    }

    /// Configures the virtual "Stand-in" friend and its private-lobby
    /// invites (`SPLITSECPC_STANDIN_INVITES=1`). It needs real stand-in
    /// stations (`SPLITSECPC_STANDIN_PEER=1`) and a race tunnel; otherwise
    /// the friend stays hidden and invites are refused.
    pub fn set_standin_invites(&mut self, enabled: bool) {
        self.standin_invites = enabled;
    }

    /// Whether the virtual "Stand-in" friend is exposed and accepts
    /// private-lobby invites.
    pub fn standin_friend_enabled(&self) -> bool {
        self.standin_invites && self.standin_peer && self.race_tunnel.is_some()
    }

    /// Whether `pid` is an active seat-warmer host station.
    pub fn is_seat_warmer(&self, pid: u32) -> bool {
        self.seat_warmers.values().any(|seat| seat.pid == pid)
    }

    /// Starts the pre-hosted public lobby for one game mode if none is
    /// active, and keeps the settings so a later handoff or removal re-arms
    /// it. Returns false if the accounts or race tunnel are not available.
    pub fn ensure_seat_warmer(&mut self, settings: SeatWarmerSettings) -> bool {
        let mode = settings.mode;
        self.seat_warmer_settings.insert(mode, settings);
        if self
            .seat_warmers
            .get(&mode)
            .is_some_and(|seat| self.gatherings.contains_key(&seat.gathering))
        {
            return true;
        }
        if let Some(seat) = self.seat_warmers.get(&mode).copied() {
            // Stale active record without its lobby: clear it before re-arming.
            self.cleanup_seat_warmer(seat.pid);
        }
        if self.has_real_public_lobby(mode) {
            return true;
        }
        let config = SeatWarmerConfig {
            mode,
            track: settings
                .track
                .unwrap_or_else(|| self.seat_warmer_track(mode)),
            difficulty: settings.difficulty,
            grace: settings.grace,
        };
        let Some(accounts) = self.accounts.clone() else {
            log_warn!("Seat warmer (mode {mode}): no accounts store; not starting");
            self.seat_warmer_retry_at
                .insert(mode, Instant::now() + Duration::from_secs(5));
            return false;
        };
        let Some(ip) = self.race_tunnel.as_ref().map(|tunnel| tunnel.ip()) else {
            log_warn!("Seat warmer (mode {mode}): no race tunnel; not starting");
            self.seat_warmer_retry_at
                .insert(mode, Instant::now() + Duration::from_secs(5));
            return false;
        };
        let index = self.next_standin;
        self.next_standin += 1;
        let account_name = suffixed("Stand-in", index);
        let display_name = standin_display_name(index);
        let existing = accounts.by_name(&account_name).ok().flatten();
        let pid = match existing {
            Some(account) => Some(account.pid),
            None => match accounts.create(&account_name, [0; 16]) {
                Ok(true) => accounts
                    .by_name(&account_name)
                    .ok()
                    .flatten()
                    .map(|account| account.pid),
                _ => None,
            },
        };
        let Some(pid) = pid.filter(|pid| *pid < 65536) else {
            log_warn!("Seat warmer (mode {mode}): could not allocate account {account_name:?}");
            self.seat_warmer_retry_at
                .insert(mode, Instant::now() + Duration::from_secs(5));
            return false;
        };
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.enable_seat_warmer(pid, &display_name, config);
        }
        self.standin_peer = true;
        self.standins.push(Standin {
            pid,
            name: display_name.clone(),
        });
        self.names.insert(pid, display_name.clone());
        self.stations.insert(
            pid,
            vec![format!("prudp:/address={ip};port=9;sid=15;type=3")],
        );
        self.last_id += 1;
        let id = self.last_id;
        let mut tail = Vec::new();
        for value in [1u32, u32::from(config.mode), 0, 0, 0, 0, 1, 0, 0, 0] {
            tail.extend_from_slice(&value.to_le_bytes());
        }
        let gathering = Gathering {
            kind: "ATVGameSession".into(),
            id,
            owner: pid,
            host: pid,
            min: 2,
            max: 8,
            settings: [1, 0, 0, 0],
            description: display_name.clone(),
            tail,
            participants: vec![pid],
        };
        self.gatherings.insert(id, gathering);
        self.seat_warmers.insert(
            mode,
            SeatWarmer {
                pid,
                config,
                gathering: id,
            },
        );
        self.seat_warmer_retry_at.remove(&mode);
        log_info!(
            "Public lobby: seat warmer {} (PID {pid}) pre-hosting lobby {id}: mode {mode}, track {}, difficulty {}, grace {} ms",
            display_name,
            config.track,
            config.difficulty,
            config.grace.as_millis()
        );
        true
    }

    /// A track for a new seat-warmer lobby of `mode`: the mode's track with
    /// the fewest folded matches carrying road data (so tracks with no map
    /// or little data win), preferring a track no other active seat warmer
    /// hosts, and the mode's usual default if the accounts store is absent.
    fn seat_warmer_track(&self, mode: u8) -> u8 {
        const RACE: [u8; 11] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        const SURVIVAL: [u8; 4] = [11, 12, 13, 14];
        let default = if mode == 7 { 11 } else { 4 };
        let Some(accounts) = &self.accounts else {
            return default;
        };
        let candidates: &[u8] = if mode == 7 { &SURVIVAL } else { &RACE };
        let mut best: Option<(u32, bool, u8)> = None;
        for &track in candidates {
            let need = match accounts.road_folded_matches(i16::from(track)) {
                Ok(need) => need,
                Err(error) => {
                    log_warn!("Seat warmer: could not check track data for track {track}: {error}");
                    return default;
                }
            };
            let used_by_other = self
                .seat_warmers
                .iter()
                .any(|(&other, seat)| other != mode && seat.config.track == track);
            let key = (need, used_by_other, track);
            if best.is_none_or(|current| key < current) {
                best = Some(key);
            }
        }
        best.map_or(default, |(_, _, track)| track)
    }

    /// Re-checks one mode's idle pre-hosted lobby and retires it if another
    /// track now has less road-map data, so the next `ensure_seat_warmer`
    /// arms with that track. Never disturbs a lobby a real guest is in.
    fn rotate_idle_seat_warmer(&mut self, mode: u8) {
        let Some(settings) = self.seat_warmer_settings.get(&mode).copied() else {
            return;
        };
        if settings.track.is_some() {
            return;
        }
        let Some(seat) = self.seat_warmers.get(&mode).copied() else {
            return;
        };
        let Some(gathering) = self.gatherings.get(&seat.gathering) else {
            return;
        };
        if gathering
            .participants
            .iter()
            .any(|&participant| participant != seat.pid)
        {
            return;
        }
        if self.seat_warmer_rejoin.contains_key(&mode) {
            return;
        }
        let best = self.seat_warmer_track(mode);
        if best != seat.config.track {
            log_info!(
                "Public lobby: seat warmer {} (PID {}) switching mode {mode} track {} -> {best} for map data",
                self.names
                    .get(&seat.pid)
                    .map(String::as_str)
                    .unwrap_or(""),
                seat.pid,
                seat.config.track
            );
            self.remove(seat.gathering);
        }
    }

    /// Whether a real player owns a public lobby of this game mode (so a
    /// fresh seat-warmer lobby for it is not needed).
    fn has_real_public_lobby(&self, mode: u8) -> bool {
        let slot = match mode {
            0 => 0,
            3 => 1,
            7 => 2,
            _ => return false,
        };
        self.gatherings.values().any(|gathering| {
            gathering.is_public() == Some(true)
                && gathering.mode() == Some(slot)
                && !self.is_standin(gathering.owner)
        })
    }

    /// Called from the secure server's tick: arms missing seat-warmer lobbies
    /// (when no real public lobby of that mode exists) and hands a ready one
    /// over to its guest, retiring the fake host and warming the guest's own
    /// lobby with fresh stand-ins once it appears.
    /// A seat warmer that stays as host has a stand-in in its lobby while
    /// there would be fewer than three with it: before anyone joins, so that
    /// a real guest is the third player and the game starts its countdown,
    /// and again, between races, when only one real player is left.
    fn seat_standin(&mut self, mode: u8) {
        let Some(seat) = self.seat_warmers.get(&mode).copied() else {
            return;
        };
        let Some(lobby) = self.gatherings.get(&seat.gathering) else {
            return;
        };
        let guests: Vec<u32> = lobby
            .participants
            .iter()
            .copied()
            .filter(|&pid| pid != seat.pid)
            .collect();
        // Us and two others are the three; a stand-in is already one of them.
        if guests.len() >= 2 || guests.iter().any(|&pid| self.is_standin(pid)) {
            return;
        }
        let between_races = self
            .race_tunnel
            .as_ref()
            .is_some_and(|tunnel| tunnel.host_in_lobby(seat.pid));
        if !self.standin_peer || !between_races {
            return;
        }
        let seat_pids: Vec<u32> = self.seat_warmers.values().map(|seat| seat.pid).collect();
        let free = self
            .standins
            .iter()
            .find(|standin| {
                !seat_pids.contains(&standin.pid)
                    && !self
                        .gatherings
                        .values()
                        .any(|lobby| lobby.participants.contains(&standin.pid))
            })
            .cloned();
        let Some(standin) = free.or_else(|| self.alloc_standin()) else {
            return;
        };
        if let Some(lobby) = self.gatherings.get_mut(&seat.gathering) {
            lobby.participants.push(standin.pid);
        }
        if let Some(urls) = self.stations.get(&seat.pid).cloned() {
            self.stations.insert(standin.pid, urls);
        }
        self.names.insert(standin.pid, standin.name.clone());
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.forget_standin(standin.pid);
            tunnel.set_standin_peers(&[standin.pid, seat.pid]);
            for &guest in &guests {
                tunnel.host_standin(seat.pid, standin.pid, guest);
                tunnel.host_guest(seat.pid, guest, standin.pid);
            }
        }
        log_info!(
            "Lobby {}: added the stand-in {} (PID {}) beside its seat warmer",
            seat.gathering,
            standin.name,
            standin.pid
        );
    }

    pub fn tick_seat_warmer(&mut self) {
        let gone = self
            .race_tunnel
            .as_mut()
            .map(|tunnel| tunnel.take_gone_guests())
            .unwrap_or_default();
        for pid in gone {
            let hosted: Vec<u32> = self
                .gatherings
                .iter()
                .filter(|(_, lobby)| {
                    self.is_seat_warmer(lobby.owner) && lobby.participants.contains(&pid)
                })
                .map(|(&id, _)| id)
                .collect();
            for id in hosted {
                self.leave(pid, id);
            }
        }
        let now = Instant::now();
        self.seat_warmer_rejoin
            .retain(|_, rejoin| now < rejoin.until);
        let modes: Vec<u8> = self.seat_warmer_settings.keys().copied().collect();
        for mode in modes {
            let check_due = self
                .seat_warmer_track_check
                .get(&mode)
                .is_none_or(|at| now >= *at);
            if check_due {
                self.seat_warmer_track_check
                    .insert(mode, now + SEAT_WARMER_TRACK_CHECK);
                self.rotate_idle_seat_warmer(mode);
            }
            let active = self
                .seat_warmers
                .get(&mode)
                .is_some_and(|seat| self.gatherings.contains_key(&seat.gathering));
            if crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST") {
                self.seat_standin(mode);
            }
            if active
                || self.seat_warmer_rejoin.contains_key(&mode)
                || self.has_real_public_lobby(mode)
            {
                continue;
            }
            let due = self
                .seat_warmer_retry_at
                .get(&mode)
                .is_none_or(|at| now >= *at);
            if due {
                if let Some(&settings) = self.seat_warmer_settings.get(&mode) {
                    self.ensure_seat_warmer(settings);
                }
            }
        }
        loop {
            let ready = self
                .race_tunnel
                .as_mut()
                .and_then(|tunnel| tunnel.seat_warmer_ready());
            let Some(pid) = ready else {
                break;
            };
            let Some(seat) = self
                .seat_warmers
                .values()
                .find(|seat| seat.pid == pid)
                .copied()
            else {
                break;
            };
            let guest = self.gatherings.get(&seat.gathering).and_then(|gathering| {
                gathering
                    .participants
                    .iter()
                    .copied()
                    .find(|&participant| participant != seat.pid)
            });
            log_info!(
                "Public lobby: seat warmer PID {} leaving lobby {}; transferring ownership to its guest{}",
                seat.pid,
                seat.gathering,
                guest
                    .map(|guest| format!(" PID {guest}"))
                    .unwrap_or_default()
            );
            if let Some(guest) = guest {
                self.seat_warmer_rejoin.insert(
                    seat.config.mode,
                    SeatWarmerRejoin {
                        guest,
                        until: now + SEAT_WARMER_REJOIN_WAIT,
                    },
                );
            }
            self.remove(seat.gathering);
        }
    }

    /// Removes the seat-warmer station's identity and retires its fake host.
    /// The station is not reused in the guest's next lobby: the guest game
    /// still has its PID cached from the pre-hosted lobby and never probes
    /// the new station URL, so only a fresh stand-in PID syncs behind a
    /// relay (the former host's tunnel port never learns the guest's
    /// address). Fresh stand-ins are allocated for the guest's lobby
    /// instead.
    fn cleanup_seat_warmer(&mut self, pid: u32) {
        let mode = self
            .seat_warmers
            .iter()
            .find_map(|(&mode, seat)| (seat.pid == pid).then_some(mode));
        if let Some(mode) = mode {
            self.seat_warmers.remove(&mode);
        }
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.retire_seat_warmer(pid);
        }
        self.standins.retain(|standin| standin.pid != pid);
        self.stations.remove(&pid);
        self.names.remove(&pid);
    }

    /// Runs any delayed stand-in top-ups whose time has come.
    /// Called from the secure server's tick (via `send_notices`'s
    /// path), so JOIN notices from a top-up flush at once.
    pub fn refresh_due_standins(&mut self, now: Instant) {
        let due: Vec<u32> = self
            .standin_due
            .iter()
            .filter(|(_, at)| now >= **at)
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            self.standin_due.remove(&id);
            self.refresh_standin(id);
        }
    }

    /// Creates one more pooled stand-in station (account plus the tunnel
    /// answering for it), unless the pool limit is reached.
    fn alloc_standin(&mut self) -> Option<Standin> {
        if self
            .standin_limit
            .is_some_and(|limit| self.standins.len() >= limit)
        {
            return None;
        }
        let accounts = self.accounts.as_ref()?;
        let index = self.next_standin;
        self.next_standin += 1;
        let account_name = suffixed("Stand-in", index);
        // Every stand-in's display name is a static surname from the fixed
        // AI driver table from allocation (see `standin_display_name`): the
        // one name the server publishes in participant lists, join
        // notifications and the stand-in's player data/slot, so lobby,
        // records and the host's "player left" toast cannot desync.
        let display_name = standin_display_name(index);
        let existing = accounts.by_name(&account_name).ok().flatten();
        let pid = match existing {
            Some(account) => Some(account.pid),
            None => match accounts.create(&account_name, [0; 16]) {
                Ok(true) => accounts
                    .by_name(&account_name)
                    .ok()
                    .flatten()
                    .map(|account| account.pid),
                _ => None,
            },
        };
        let pid = pid.filter(|pid| *pid < 65536)?;
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.enable_fake_station(pid, &display_name);
        }
        let standin = Standin {
            pid,
            name: display_name,
        };
        log_info!("Stand-in pool: allocated {account_name} (PID {pid})");
        self.standins.push(standin.clone());
        Some(standin)
    }

    /// Whether `pid` is a stand-in answering as a peer station.
    pub fn is_peer_standin(&self, pid: u32) -> bool {
        self.standin_peer && self.is_standin(pid)
    }

    fn is_standin(&self, pid: u32) -> bool {
        self.standins.iter().any(|standin| standin.pid == pid)
    }

    /// For `Register`: if one of the game's URLs is a virtual address, returns
    /// the URL by which alone others are to know the player.
    pub fn bind_tunnel(&mut self, pid: u32, from: IpAddr, urls: &[String]) -> Option<String> {
        self.tunnelled.remove(&pid);
        let (address, port, vip) = urls.iter().find_map(|url| {
            let (address, port) = endpoint(url)?;
            Some((address, port, virtual_address(address)?))
        })?;
        self.tunnelled.insert(pid, (vip, from));
        Some(format!(
            "prudp:/address={address};port={port};sid=15;type=3"
        ))
    }

    /// Whether two tunnelled games are in one gathering, so may be forwarded.
    pub fn tunnel_pair(&self, a: (VirtualAddress, IpAddr), b: (VirtualAddress, IpAddr)) -> bool {
        let players = |wanted| {
            self.tunnelled
                .iter()
                .filter(move |&(_, &known)| known == wanted)
                .map(|(&pid, _)| pid)
        };
        players(a).any(|first| {
            players(b).any(|second| {
                self.gatherings
                    .values()
                    .any(|g| g.participants.contains(&first) && g.participants.contains(&second))
            })
        })
    }

    /// A tunnelled player and one without cannot reach each other.
    fn same_pool(&self, a: u32, b: u32) -> bool {
        self.tunnelled.contains_key(&a) == self.tunnelled.contains_key(&b)
    }

    /// Everything to carry over a restart.
    pub fn save(&self) -> Vec<u8> {
        // Peers' players and lobbies are not kept: a restart starts the
        // manager afresh and it finds them again.
        let local_gatherings: Vec<&Gathering> = self
            .gatherings
            .values()
            .filter(|g| !is_peer_gid(g.id))
            .collect();
        let mut w = Writer::default().u32(self.last_id);
        w = w.u32(local_gatherings.len() as u32);
        for gathering in local_gatherings {
            let present: Vec<u32> = gathering
                .participants
                .iter()
                .copied()
                .filter(|&p| !is_peer_pid(p))
                .collect();
            w = gathering.write(w).u32(present.len() as u32);
            w = present.iter().fold(w, |w, &pid| w.u32(pid));
        }
        let stations: Vec<_> = self
            .stations
            .iter()
            .filter(|&(&pid, _)| !is_peer_pid(pid))
            .collect();
        w = w.u32(stations.len() as u32);
        for (&pid, urls) in stations {
            w = w.u32(pid).u32(urls.len() as u32);
            w = urls.iter().fold(w, |w, url| w.string(url));
        }
        let names: Vec<_> = self
            .names
            .iter()
            .filter(|&(&pid, _)| !is_peer_pid(pid))
            .collect();
        w = w.u32(names.len() as u32);
        for (&pid, name) in names {
            w = w.u32(pid).string(name);
        }
        let friendships: Vec<_> = self
            .friendships
            .iter()
            .filter(|&&(a, b)| !is_peer_pid(a) && !is_peer_pid(b))
            .collect();
        w = w.u32(friendships.len() as u32);
        for &&(a, b) in &friendships {
            w = w.u32(a).u32(b);
        }
        let invitations: Vec<_> = self
            .invitations
            .iter()
            .filter(|i| !is_peer_gid(i.gathering) && !is_peer_pid(i.guest))
            .collect();
        w = w.u32(invitations.len() as u32);
        for i in invitations {
            w = w.u32(i.gathering).u32(i.guest).string(&i.message);
        }
        w = w.u32(self.tunnelled.len() as u32);
        for (&pid, &(vip, ip)) in &self.tunnelled {
            w = w.u32(pid).bytes(&vip).string(&ip.to_string());
        }
        // The stand-in pool: without it a restored lobby's stand-ins would
        // be taken for real players (no top-up, no removal, no pairing).
        w = w.u32(self.standins.len() as u32);
        for standin in &self.standins {
            w = w.u32(standin.pid).string(&standin.name);
        }
        w = w.u32(self.next_standin as u32);
        w = w.u32(self.seat_warmers.len() as u32);
        for seat in self.seat_warmers.values() {
            w = w
                .u32(seat.pid)
                .u8(seat.config.mode)
                .u8(seat.config.track)
                .u8(seat.config.difficulty)
                .u32(seat.config.grace.as_millis().min(u128::from(u32::MAX)) as u32)
                .u32(seat.gathering);
        }
        let tunnel = self.race_tunnel.as_ref().map(|tunnel| tunnel.save());
        w.buffer(&tunnel.unwrap_or_default()).0
    }

    /// Reads what `save` wrote. `None` if it is damaged.
    pub fn restore(&mut self, data: &[u8]) -> Option<()> {
        let mut r = Reader(data);
        self.last_id = r.u32()?;
        for _ in 0..r.u32()? {
            let mut gathering = Gathering::read(&mut r)?;
            gathering.participants = read_pids_unbounded(&mut r)?;
            self.gatherings.insert(gathering.id, gathering);
        }
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            let urls = (0..r.u32()?)
                .map(|_| r.string())
                .collect::<Option<Vec<_>>>()?;
            self.register_stations(pid, urls);
        }
        for _ in 0..r.u32()? {
            self.names.insert(r.u32()?, r.string()?);
        }
        for _ in 0..r.u32()? {
            self.friendships.insert((r.u32()?, r.u32()?));
        }
        for _ in 0..r.u32()? {
            self.invitations.push(Invitation {
                gathering: r.u32()?,
                guest: r.u32()?,
                message: r.string()?,
            });
        }
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            let vip = r.bytes(4)?.try_into().ok()?;
            self.tunnelled.insert(pid, (vip, r.string()?.parse().ok()?));
        }
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            let name = r.string()?;
            self.standins.push(Standin { pid, name });
        }
        self.next_standin = r.u32()? as usize;
        for _ in 0..r.u32()? {
            let pid = r.u32()?;
            let mode = r.u8()?;
            let track = r.u8()?;
            let difficulty = r.u8()?;
            let grace = Duration::from_millis(u64::from(r.u32()?));
            let gathering = r.u32()?;
            self.seat_warmers.insert(
                mode,
                SeatWarmer {
                    pid,
                    config: SeatWarmerConfig {
                        mode,
                        track,
                        difficulty,
                        grace,
                    },
                    gathering,
                },
            );
        }
        // Signed-in players are shadowed on the peers again.
        let mut present: Vec<u32> = self.stations.keys().copied().collect();
        present.sort_unstable();
        for pid in present {
            self.peer_present(pid);
        }
        let saved = r.buffer()?;
        if let Some(tunnel) = self.race_tunnel.as_mut().filter(|_| !saved.is_empty()) {
            // Saved by a server whose tunnel ran in another form (in this
            // process, or a separate one): the lobbies and sessions still count.
            if tunnel.restore(saved).is_none() {
                log_warn!("Race tunnel: its saved part is of another kind; starting it empty");
            }
        }
        // Re-arm the stand-in sessions' peer lists: the tunnel restored the
        // ports and the stations' sessions, and this redoes what every
        // pairing pass does for the rooms carried over (no-op when the
        // session already holds the pair).
        let rooms: Vec<Vec<u32>> = self
            .gatherings
            .values()
            .map(|gathering| {
                gathering
                    .participants
                    .iter()
                    .copied()
                    .filter(|pid| self.is_standin(*pid))
                    .collect()
            })
            .collect();
        if let Some(tunnel) = &mut self.race_tunnel {
            for present in rooms {
                tunnel.set_standin_peers(&present);
            }
        }
        Some(())
    }

    /// Where a player's connection to the secure server comes from.
    pub fn signed_in_from(&mut self, pid: u32, address: SocketAddr) {
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.set_player(pid, address);
        }
    }

    /// A signed-in player now connects from another address.
    pub fn moved(&mut self, pid: u32, old: SocketAddr, new: SocketAddr) {
        let (ip, port) = (old.ip().to_string(), old.port().to_string());
        if let Some(urls) = self.stations.get_mut(&pid) {
            // The address we saw is one of those others are given.
            for url in urls {
                if endpoint(url) == Some((ip.as_str(), port.as_str())) {
                    *url = url
                        .replacen(
                            &format!("address={ip};"),
                            &format!("address={};", new.ip()),
                            1,
                        )
                        .replacen(
                            &format!("port={port};"),
                            &format!("port={};", new.port()),
                            1,
                        );
                }
            }
        }
        if let Some(tunnelled) = self.tunnelled.get_mut(&pid) {
            tunnelled.1 = new.ip();
        }
        self.signed_in_from(pid, new);
    }

    /// Remembers where a player can be reached, from `Register`.
    pub fn register_stations(&mut self, pid: u32, urls: Vec<String>) {
        self.stations.insert(pid, urls);
        self.peer_present(pid);
    }

    /// Peering is on: starts the manager that shadows players on the peers.
    pub fn set_peering(&mut self, handle: peer::Handle) {
        self.peering = Some(handle);
    }

    /// Shares the manager's live per-peer numbers with the API. Call only
    /// when peering is enabled.
    pub fn set_peer_stats(&mut self, stats: Arc<Mutex<Vec<peer::PeerStats>>>) {
        self.peer_stats = stats;
    }

    /// The live per-peer numbers, only while peering is enabled.
    pub fn peer_stats(&self) -> Option<Vec<peer::PeerStats>> {
        self.peering.as_ref()?;
        Some(self.peer_stats.lock().expect("peer stats lock").clone())
    }

    /// Tells the peering manager a real player is signed in. A player
    /// who is not (a guest, a synthetic one, one with a patched game) has
    /// no shadows.
    fn peer_present(&mut self, pid: u32) {
        let Some(peering) = self.peering.as_ref().map(|peering| peering.intents.clone()) else {
            return;
        };
        if is_peer_pid(pid) || self.is_standin(pid) || self.tunnelled.contains_key(&pid) {
            return;
        }
        let Some(name) = self.names.get(&pid).cloned() else {
            return;
        };
        let Some(urls) = self.peer_urls(pid) else {
            return;
        };
        let _ = peering.send(peer::Intent::Present(peer::LocalPlayer {
            pid,
            name,
            urls,
            standin: false,
        }));
    }

    /// The addresses a player's shadow registers on the peers: their shared
    /// tunnel port, so that all their traffic with a peer's players passes
    /// through us. Without a tunnel (no peering in production) their own.
    fn peer_urls(&mut self, pid: u32) -> Option<Vec<String>> {
        let own = self.stations.get(&pid)?;
        match &mut self.race_tunnel {
            None => Some(own.clone()),
            Some(tunnel) => match tunnel.peer_entry(pid) {
                Ok(url) => Some(vec![url]),
                Err(error) => {
                    log_warn!("Peering: no tunnel port for PID {pid}: {error}");
                    None
                }
            },
        }
    }

    /// The peer's player whose station URLs name the address in `url`.
    fn peer_player_at(&self, url: &str) -> Option<u32> {
        let wanted = endpoint(url)?;
        self.stations
            .iter()
            .filter(|(&pid, _)| is_peer_pid(pid))
            .find(|(_, urls)| urls.iter().filter_map(|u| endpoint(u)).any(|e| e == wanted))
            .map(|(&pid, _)| pid)
    }

    /// Probes the peers asked of our players' games, to be made now.
    pub fn take_probes(&mut self) -> Vec<(u32, String)> {
        std::mem::take(&mut self.probes)
    }

    /// A participant as the manager needs them. A stand-in's shadow registers
    /// a tunnel station URL on the peer, so that the peer's games reach the
    /// station itself: the port to the host in a peer's lobby, and its
    /// shared port in one of ours, whose peer guests are not known yet. The
    /// URL carries no `PID=`: the shadow has another PID on the peer, which
    /// the peer adds.
    fn local_player(&mut self, pid: u32, lobby: &Gathering) -> Option<peer::LocalPlayer> {
        if is_peer_pid(pid) || self.tunnelled.contains_key(&pid) {
            return None;
        }
        let standin = self
            .standins
            .iter()
            .find(|s| s.pid == pid)
            .map(|s| s.name.clone());
        let name = match &standin {
            Some(standin) => self.names.get(&pid).unwrap_or(standin).clone(),
            None => self.names.get(&pid)?.clone(),
        };
        let urls = match &standin {
            Some(_) if is_peer_gid(lobby.id) => {
                // The peer's host is where the station must be reachable
                // from: give the tunnel its addresses, then ask for the
                // station URL that reaches the stand-in from it.
                let host = lobby.host;
                let host_urls = self.stations.get(&host)?.clone();
                let tunnel = self.race_tunnel.as_mut()?;
                tunnel.add_peer_player(host, &host_urls);
                vec![tunnel.peer_station(host, pid).ok()?]
            }
            Some(_) => vec![self.race_tunnel.as_mut()?.peer_entry(pid).ok()?],
            None => self.peer_urls(pid)?,
        };
        (!urls.is_empty()).then_some(peer::LocalPlayer {
            pid,
            name,
            urls,
            standin: standin.is_some(),
        })
    }

    /// Sends the manager the lobbies to show on the peers and our players in
    /// theirs, if that changed.
    fn push_peer_snapshot(&mut self) {
        // Cloned, so that building the snapshot may use the tunnel
        // (mutable) for a stand-in's station URL.
        let Some(peering) = self.peering.as_ref().map(|peering| peering.intents.clone()) else {
            return;
        };
        let mut snapshot = peer::Snapshot::default();
        // Copied out: `local_player` needs the tunnel (mutable) for a
        // stand-in's station URL in a peer's lobby.
        let gatherings: Vec<(u32, Gathering)> = self
            .gatherings
            .iter()
            .map(|(&gid, gathering)| (gid, gathering.clone()))
            .collect();
        for (gid, gathering) in &gatherings {
            if is_peer_gid(*gid) {
                for &pid in &gathering.participants {
                    if let Some(player) = self.local_player(pid, gathering) {
                        snapshot.joins.push((player, *gid));
                    }
                }
            } else if gathering.kind == "ATVGameSession"
                && gathering.is_public() == Some(true)
                && !self.is_standin(gathering.owner)
            {
                let mut participants: Vec<peer::LocalPlayer> = Vec::new();
                for &pid in &gathering.participants {
                    if let Some(player) = self.local_player(pid, gathering) {
                        participants.push(player);
                    }
                }
                if participants.iter().any(|p| p.pid == gathering.owner) {
                    snapshot.lobbies.push(peer::LocalLobby {
                        gid: *gid,
                        gathering: gathering.clone(),
                        participants,
                    });
                }
            }
        }
        let key = snapshot.key();
        if key != self.peer_sent {
            self.peer_sent = key;
            let _ = peering.send(peer::Intent::Snapshot(snapshot));
        }
    }

    /// Applies what the peering manager found since the last tick, and
    /// tells it what changed on our side.
    pub fn apply_peer_events(&mut self) {
        let Some(peering) = &self.peering else {
            return;
        };
        let events: Vec<peer::Event> = peering.events.try_iter().collect();
        for event in events {
            match event {
                peer::Event::Presence { peer, players } => self.apply_presence(peer, players),
                peer::Event::Lobbies { peer, lobbies } => self.apply_lobbies(peer, lobbies),
                peer::Event::Guests { gid, peer, guests } => {
                    self.sync_remote_participants(gid, peer, &guests)
                }
                peer::Event::ShadowId {
                    local,
                    peer,
                    remote,
                } => {
                    if let Some(tunnel) = &mut self.race_tunnel {
                        tunnel.set_peer_id(local, peer, remote);
                    }
                }
                peer::Event::Probe { pid, url } => {
                    // A peer's player is only ever reached through the
                    // tunnel.
                    let url = self
                        .peer_player_at(&url)
                        .and_then(|other| self.stations_for(pid, other)?.into_iter().next())
                        .unwrap_or(url);
                    self.probes.push((pid, url));
                }
            }
        }
        // Peer-hosted public lobbies top up with our stand-ins the same way
        // local ones do: a solo host on the peer gets the two stations the
        // game needs to start. Their shadows then join them to that lobby
        // on the peer (picked up from the snapshot below).
        let synthetic: Vec<u32> = self
            .gatherings
            .keys()
            .copied()
            .filter(|&gid| is_peer_gid(gid))
            .collect();
        for gid in synthetic {
            self.refresh_standin(gid);
        }
        self.push_peer_snapshot();
    }

    /// Makes the synthetic lobbies of `peer` exactly `lobbies`.
    fn apply_lobbies(&mut self, peer: usize, lobbies: Vec<peer::RemoteLobby>) {
        self.allowed_peer_lobbies
            .retain(|gid| peer::split_gid(*gid).map(|(p, _)| p) != Some(peer));
        self.allowed_peer_lobbies
            .extend(lobbies.iter().filter(|l| l.allowed).map(|l| l.gid));
        let wanted: HashSet<u32> = lobbies.iter().map(|l| l.gid).collect();
        let stale: Vec<u32> = self
            .gatherings
            .keys()
            .copied()
            .filter(|&gid| {
                is_peer_gid(gid)
                    && peer::split_gid(gid).map(|(p, _)| p) == Some(peer)
                    && !wanted.contains(&gid)
            })
            .collect();
        for gid in stale {
            self.remove(gid);
        }
        for lobby in lobbies {
            let gid = lobby.gid;
            match self.gatherings.get_mut(&gid) {
                Some(old) => {
                    let participants = std::mem::take(&mut old.participants);
                    *old = Gathering {
                        participants,
                        ..lobby.gathering
                    };
                }
                None => {
                    if self.gatherings.len() >= MAX_GATHERINGS {
                        continue;
                    }
                    self.gatherings.insert(gid, lobby.gathering);
                }
            }
            self.sync_remote_participants(gid, peer, &lobby.participants);
        }
    }

    /// Makes `peer`'s players in gathering `gid` exactly `remote`, telling
    /// our own players in it about each who came or went.
    fn sync_remote_participants(
        &mut self,
        gid: u32,
        peer: usize,
        remote: &[peer::RemoteParticipant],
    ) {
        let Some(gathering) = self.gatherings.get_mut(&gid) else {
            return;
        };
        let ours = |pid: u32| {
            is_peer_pid(pid) && (pid - peer::PEER_PID_BASE) / peer::PEER_PID_STRIDE == peer as u32
        };
        let wanted: Vec<u32> = remote.iter().map(|p| p.pid).collect();
        let gone: Vec<u32> = gathering
            .participants
            .iter()
            .copied()
            .filter(|&p| ours(p) && !wanted.contains(&p))
            .collect();
        gathering.participants.retain(|p| !gone.contains(p));
        let mut came = Vec::new();
        for &pid in &wanted {
            let room =
                gathering.max == 0 || gathering.participants.len() < usize::from(gathering.max);
            if !gathering.participants.contains(&pid) && room {
                gathering.participants.push(pid);
                came.push(pid);
            }
        }
        let mut hear: Vec<u32> = gathering
            .participants
            .iter()
            .copied()
            .filter(|&p| !is_peer_pid(p))
            .collect();
        if !is_peer_pid(gathering.owner) && !hear.contains(&gathering.owner) {
            hear.push(gathering.owner);
        }
        for participant in remote {
            self.stations
                .insert(participant.pid, participant.urls.clone());
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.add_peer_player(participant.pid, &participant.urls);
            }
        }
        for &pid in &came {
            for &to in &hear {
                self.notify(to, pid, NOTIFY_JOIN, [gid, pid], "");
            }
        }
        for &pid in &gone {
            for &to in &hear {
                self.notify(to, pid, NOTIFY_LEAVE, [gid, pid], "");
            }
        }
    }

    /// Makes the players of `peer` exactly `players`.
    fn apply_presence(&mut self, peer: usize, players: Vec<peer::RemotePlayer>) {
        let wanted: HashSet<u32> = players.iter().map(|p| p.pid).collect();
        let gone: Vec<u32> = self
            .peer_players
            .iter()
            .filter(|&(pid, p)| p.peer == peer && !wanted.contains(pid))
            .map(|(&pid, _)| pid)
            .collect();
        for pid in gone {
            self.peer_players.remove(&pid);
            self.names.remove(&pid);
            self.friendships.retain(|&(a, b)| a != pid && b != pid);
            // Takes their stations, invitations and participations along.
            self.player_gone(pid);
        }
        for player in players {
            let new = PeerPlayer {
                peer,
                name: player.name.clone(),
            };
            if self.peer_players.get(&player.pid) != Some(&new) {
                self.peer_players.insert(player.pid, new);
                self.names.insert(player.pid, player.name);
            }
            // An empty station list: present, but with nothing to dial yet.
            self.stations.entry(player.pid).or_default();
        }
    }

    /// For NAT traversal: `pid` wants these stations to probe it. Returns,
    /// per station to ask, who they are and the URL they should probe.
    /// Every named target that matches is asked: a joiner into a lobby
    /// with two players names both in one call and waits for both
    /// sessions, so asking only the first made it leave after ~5 s
    /// (seen in-game 2026-12-13, lobbies 88/90/91; one target per call
    /// was the tunnel path's assumption, wrong for multi-target calls).
    pub fn probe(&mut self, pid: u32, targets: &[String]) -> Option<Vec<(u32, String)>> {
        // Stations of a peer's players are probed by their own server: the
        // request goes there through the player's shadow, naming their own
        // addresses, not our tunnel's.
        let mut remote: Vec<String> = targets
            .iter()
            .filter(|url| self.peer_player_at(url).is_some())
            .cloned()
            .collect();
        let mut pairs: Vec<(u32, String)> = Vec::new();
        if let Some(tunnel) = self.race_tunnel.as_ref() {
            // The targets are our ports, one per (target, caller) pair, so
            // each target is given the caller's URL meant for them. A call
            // may also name stations reached directly (a peer's virtual
            // address, for example), so these pairs are combined with the
            // endpoint matches below rather than replacing them.
            let ip = tunnel.ip().to_string();
            for url in targets {
                let Some((address, port)) = endpoint(url) else {
                    continue;
                };
                if address != ip {
                    continue;
                }
                let Ok(port) = port.parse() else { continue };
                let Some(target) = self.race_tunnel.as_mut()?.target(pid, port) else {
                    continue;
                };
                if is_peer_pid(target) {
                    remote.extend(self.stations.get(&target).into_iter().flatten().cloned());
                    continue;
                }
                if pairs.iter().any(|&(other, _)| other == target) {
                    continue;
                }
                let Some(own) = self.stations_for(target, pid)?.into_iter().next() else {
                    continue;
                };
                pairs.push((target, own));
            }
        }
        if let Some(own) = self
            .stations
            .get(&pid)
            .and_then(|urls| urls.first())
            .map(|url| tag_url(url, pid))
        {
            let wanted: Vec<_> = targets.iter().filter_map(|url| endpoint(url)).collect();
            for (&other, urls) in &self.stations {
                if other == pid
                    || is_peer_pid(other)
                    || pairs.iter().any(|&(target, _)| target == other)
                {
                    continue;
                }
                if urls
                    .iter()
                    .filter_map(|url| endpoint(url))
                    .any(|e| wanted.contains(&e))
                {
                    pairs.push((other, own.clone()));
                }
            }
        }
        if let Some(peering) = &self.peering {
            if !remote.is_empty() {
                let _ = peering.intents.send(peer::Intent::Probe {
                    pid,
                    targets: remote,
                });
            }
        }
        Some(pairs)
    }

    /// What `viewer` is told about where `target` is.
    pub fn stations_for(&mut self, viewer: u32, target: u32) -> Option<Vec<String>> {
        // The stand-in has no game of its own: point at the lobby's host, which
        // does answer, but keep the stand-in's PID in the URL. On the race
        // tunnel that is a port to the host; otherwise the host's own address.
        // With a peer stand-in (`standin_peer`) the server answers for the
        // stand-in itself on its own tunnel port instead.
        let station = if self.standin_peer && self.is_standin(target) {
            target
        } else if self.is_standin(target) {
            self.gatherings
                .values()
                .find_map(|gathering| {
                    (gathering.participants.contains(&viewer)
                        && gathering.participants.contains(&target))
                    .then_some(gathering.host)
                })
                .unwrap_or(target)
        } else {
            target
        };
        let direct = self.stations_of(station)?;
        let ours = viewer != station
            && !self.tunnelled.contains_key(&station)
            && !(is_peer_pid(station) && is_peer_pid(viewer));
        let Some(tunnel) = self.race_tunnel.as_mut().filter(|_| ours) else {
            return Some(
                direct
                    .into_iter()
                    .map(|url| tag_url(&url, target))
                    .collect(),
            );
        };
        match tunnel.port(viewer, station) {
            Ok(port) => {
                let url = format!("prudp:/address={};port={port};sid=15", tunnel.ip());
                Some(vec![tag_url(&url, target)])
            }
            Err(error) => {
                log_warn!("Race tunnel: {error}");
                Some(
                    direct
                        .into_iter()
                        .map(|url| tag_url(&url, target))
                        .collect(),
                )
            }
        }
    }

    pub fn set_name(&mut self, pid: u32, name: String) {
        self.names.insert(pid, name);
    }

    /// AcceptFriendship.
    pub fn accept_friend(&mut self, pid: u32, other: u32) -> bool {
        if other == VIRTUAL_STANDIN_PID && self.standin_friend_enabled() {
            return pid != other;
        }
        // Fake stations are not players and never become friends.
        if self.is_standin(other) {
            return false;
        }
        let known = pid != other && self.names.contains_key(&other);
        if known {
            self.friendships.insert((pid, other));
            self.friendships.insert((other, pid));
        }
        known
    }

    /// Whether `pid` should be told that `other` does not exist: `other`
    /// blocked them. Not if `pid` blocked `other` too, or they could never
    /// lift their own block by name.
    pub fn hidden_by(&self, pid: u32, other: u32) -> bool {
        self.blocks.contains(&(other, pid)) && !self.blocks.contains(&(pid, other))
    }

    /// A block works both ways: no friends or invitations between them.
    fn blocked(&self, a: u32, b: u32) -> bool {
        self.blocks.contains(&(a, b)) || self.blocks.contains(&(b, a))
    }

    /// Records or lifts a player's own block, dropping invitations between them.
    pub fn set_block(&mut self, pid: u32, other: u32, blocked: bool) {
        if !blocked {
            self.blocks.remove(&(pid, other));
            return;
        }
        self.blocks.insert((pid, other));
        let owner = |id| self.gatherings.get(&id).map(|g| g.owner);
        self.invitations.retain(|i| {
            let from = owner(i.gathering);
            !(i.guest == pid && from == Some(other) || i.guest == other && from == Some(pid))
        });
    }

    /// The station PID of an active fake station (pool stand-in or seat
    /// warmer) published under `name`, matched case-insensitively. Used by
    /// GetPID so the game knows a stand-in's PID from its lobby player row
    /// (its account name is `Stand-in N`, not the published AI surname).
    pub fn standin_pid_by_name(&self, name: &str) -> Option<u32> {
        self.names.iter().find_map(|(&pid, display)| {
            (self.is_standin(pid) && display.eq_ignore_ascii_case(name)).then_some(pid)
        })
    }

    /// Whether `pid` is a fake station.
    pub(crate) fn is_standin_pid(&self, pid: u32) -> bool {
        self.is_standin(pid)
    }

    /// The game's "Add to Friends" on a stand-in player row (now that fake
    /// stations are not listed as friends) or Remove Friend on one: when
    /// `host` hosts the private lobby holding that exact stand-in, eject
    /// just that stand-in. Non-hosts and public lobbies change nothing, and
    /// fake stations are never written to friends or `blocks`.
    pub fn dismiss_standin(&mut self, host: u32, pid: u32) -> bool {
        let Some((id, standin)) = self.gatherings.iter().find_map(|(&id, gathering)| {
            if gathering.is_public() != Some(false)
                || gathering.owner != host
                || !gathering.participants.contains(&pid)
            {
                return None;
            }
            self.standins
                .iter()
                .find(|standin| standin.pid == pid)
                .cloned()
                .map(|standin| (id, standin))
        }) else {
            return false;
        };
        log_info!(
            "Private lobby {id}: host PID {host} dismissed stand-in {} (PID {pid})",
            standin.name
        );
        self.remove_one_standin(id, &standin, true);
        self.refresh_standin(id);
        true
    }

    /// Remove Friend on the virtual "Stand-in" friend is a host action: if
    /// `pid` hosts a private lobby, it ejects that lobby's most recently
    /// added stand-in (one per call). A guest's removal changes no lobby.
    /// The virtual friend itself stays listed (it is not an account and no
    /// database block is stored).
    pub fn remove_virtual_friend(&mut self, pid: u32) {
        let Some((id, standin)) = self.gatherings.iter().find_map(|(&id, gathering)| {
            if gathering.is_public() != Some(false) || gathering.owner != pid {
                return None;
            }
            gathering
                .participants
                .iter()
                .rev()
                .find_map(|participant| {
                    self.standins
                        .iter()
                        .find(|standin| standin.pid == *participant)
                        .cloned()
                })
                .map(|standin| (id, standin))
        }) else {
            return;
        };
        log_info!(
            "Private lobby {id}: PID {pid} removed the Stand-in friend; removing {} (PID {})",
            standin.name,
            standin.pid
        );
        self.remove_one_standin(id, &standin, true);
        self.refresh_standin(id);
    }

    /// The friends list: everybody else who is signed in and not blocked.
    /// Asked for pending requests (type 2), those already accepted are left
    /// out, as the game accepts whatever it is given there. Fake stations
    /// (pool stand-ins and seat warmers) are never listed. The layout
    /// (PID, name, relationship, details, status) is that of
    /// <https://github.com/michal-kapala/acb-rdv> (MIT) and unverified here.
    /// The virtual "Stand-in" friend is appended as an established friend
    /// while that feature is enabled.
    pub fn friends_of(&self, pid: u32, relationship: u8) -> Vec<u8> {
        let mut others: Vec<(u32, &String)> = self
            .stations
            .keys()
            .filter(|&&other| {
                other != pid
                    && !self.is_standin(other)
                    && !self.blocked(pid, other)
                    && (relationship != 2 || !self.friendships.contains(&(pid, other)))
            })
            .filter_map(|&other| Some((other, self.names.get(&other)?)))
            .collect();
        others.sort_unstable();
        let virtual_friend = self.standin_friend_enabled()
            && pid != VIRTUAL_STANDIN_PID
            && relationship != 2
            && !self.blocked(pid, VIRTUAL_STANDIN_PID);
        let count = others.len() + usize::from(virtual_friend);
        let mut w = Writer::default().u32(count as u32);
        for &(other, name) in &others {
            w = w
                .u32(other)
                .string(name)
                .u8(relationship)
                .u32(0)
                .string("Online");
        }
        if virtual_friend {
            w = w
                .u32(VIRTUAL_STANDIN_PID)
                .string(VIRTUAL_STANDIN_NAME)
                .u8(relationship)
                .u32(0)
                .string("Online");
        }
        w.0
    }

    /// Where others can reach a player, if they are connected.
    pub fn stations_of(&self, pid: u32) -> Option<Vec<String>> {
        let urls = self.stations.get(&pid)?;
        Some(urls.iter().map(|url| tag_url(url, pid)).collect())
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    fn notify(&mut self, to: u32, source: u32, kind: u32, parameters: [u32; 2], text: &str) {
        self.notices.push(Notice {
            to,
            source,
            kind,
            parameters,
            text: text.to_string(),
        });
    }

    /// Removes a gathering and tells those who had joined it.
    fn remove(&mut self, id: u32) {
        if let Some(match_id) = self.matches.remove(&id) {
            match &mut self.race_tunnel {
                Some(tunnel) => tunnel.end_match(match_id),
                None => {
                    if let Some(accounts) = &self.accounts {
                        if let Err(error) = accounts.match_ended(match_id, None) {
                            log_warn!("Match history: ending match {match_id} failed: {error}");
                        }
                    }
                }
            }
        }
        if let Some(owner) = self.gatherings.get(&id).map(|gathering| gathering.owner) {
            if !self.is_seat_warmer(owner)
                || crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST")
            {
                // Take the stand-ins out while the gathering still lists
                // them: dropping it first left their stations, names and
                // sessions behind.
                self.remove_standin(id, false);
            }
        }
        self.allowed_peer_lobbies.remove(&id);
        let Some(gathering) = self.gatherings.remove(&id) else {
            return;
        };
        self.standin_due.remove(&id);
        self.invitations.retain(|i| i.gathering != id);
        for pid in gathering.participants {
            if pid != gathering.owner {
                self.notify(pid, gathering.owner, NOTIFY_GONE, [id, 0], "");
            }
        }
        if self.is_seat_warmer(gathering.owner) {
            self.cleanup_seat_warmer(gathering.owner);
        }
    }

    /// Closes a lobby by force and returns the PIDs that were in it, so
    /// the caller can cut their streams and let their games leave on
    /// their own. A "lobby closed" notification alone does not make a
    /// game leave (seen 2026-12-12).
    pub fn close_lobby(&mut self, id: u32) -> Option<Vec<u32>> {
        let participants = self.gatherings.get(&id)?.participants.clone();
        // Take the stand-ins out while the lobby still lists them: the
        // removal below drops the gathering first, so they would
        // otherwise keep its stations and names.
        self.remove_standin(id, false);
        self.remove(id);
        Some(participants)
    }

    fn remove_owned_by(&mut self, pid: u32) {
        let owned: Vec<u32> = self
            .gatherings
            .values()
            .filter(|g| g.owner == pid)
            .map(|g| g.id)
            .collect();
        for id in owned {
            self.remove(id);
        }
    }

    /// Opens the lobby's match row and its recording, ending any before it.
    /// The stand-in stays in the lobby (the game must still count three while
    /// it starts) but is left out of the match and the race tunnel.
    fn start_lobby_match(&mut self, lobby: u32) {
        let Some(gathering) = self.gatherings.get(&lobby) else {
            return;
        };
        let (host, mode, visibility, mut players) = (
            gathering.host,
            gathering.attribute(1).and_then(|mode| match mode {
                0 | 3 | 7 => Some(mode as u8),
                _ => None,
            }),
            gathering
                .attribute(0)
                .and_then(|visibility| match visibility {
                    1 | 2 => Some(visibility as u8),
                    _ => None,
                }),
            gathering.participants.clone(),
        );
        // The history lists the stand-ins that have accounts (peer
        // stations, named after AI drivers) beside the real players; the
        // tunnel only follows the real ones.
        let listed: Vec<u32> = players
            .iter()
            .copied()
            .filter(|player| !self.is_standin(*player) || self.is_peer_standin(*player))
            .collect();
        players.retain(|player| !self.is_standin(*player));
        if let Some(previous) = self.matches.remove(&lobby) {
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.end_match(previous);
            }
        }
        let mut match_id = None;
        if let Some(accounts) = &self.accounts {
            match accounts.match_started(lobby, host, mode, visibility, &listed) {
                Ok(id) => match_id = Some(id),
                Err(error) => log_error!("Match history: starting match failed: {error}"),
            }
        }
        if let Some(id) = match_id {
            self.matches.insert(lobby, id);
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.start_match(
                    id,
                    &players,
                    crate::racetunnel::MatchInfo {
                        lobby,
                        host,
                        mode,
                        visibility,
                    },
                );
            }
        }
    }

    /// Adds a participant, telling the owner.
    fn join(&mut self, pid: u32, id: u32, message: &str) -> Result<(), u32> {
        let owner = self.gatherings.get(&id).ok_or(ERROR_INVALID_GID)?.owner;
        if !self.same_pool(pid, owner) {
            return Err(ERROR_ACCESS_DENIED);
        }
        // A seat-warmer lobby still listing this player (their game never
        // said it left): take them out first, so they join afresh and are
        // introduced to the stations again.
        if self.is_seat_warmer(owner)
            && pid != owner
            && self
                .gatherings
                .get(&id)
                .is_some_and(|gathering| gathering.participants.contains(&pid))
        {
            self.leave(pid, id);
        }
        if self.is_seat_warmer(owner)
            && !crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST")
            && self.gatherings.get(&id).is_some_and(|gathering| {
                gathering
                    .participants
                    .iter()
                    .any(|&participant| participant != owner && !self.is_standin(participant))
            })
        {
            // A seat-warmer pre-hosted lobby holds one real guest; it will
            // transfer host ownership to that guest and disappear.
            return Err(ERROR_SESSION_FULL);
        }
        // A real player must be able to take a slot a stand-in holds: free
        // slots (last stand-in first) until the lobby has room.
        while self.gatherings.get(&id).is_some_and(|gathering| {
            gathering.max != 0 && gathering.participants.len() >= usize::from(gathering.max)
        }) {
            let last = self.gatherings.get(&id).and_then(|gathering| {
                gathering.participants.iter().rev().find_map(|p| {
                    self.standins
                        .iter()
                        .find(|standin| standin.pid == *p)
                        .cloned()
                })
            });
            match last {
                Some(standin) => self.remove_one_standin(id, &standin, true),
                None => break,
            }
        }
        let match_id = self.matches.get(&id).copied();
        let gathering = self.gatherings.get_mut(&id).ok_or(ERROR_INVALID_GID)?;
        if gathering.participants.contains(&pid) {
            return Ok(());
        }
        let full = gathering.participants.len() >= usize::from(gathering.max);
        if gathering.max != 0 && full {
            return Err(ERROR_SESSION_FULL);
        }
        gathering.participants.push(pid);
        if let Some(match_id) = match_id {
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.add_player(match_id, pid);
            }
            if let Some(accounts) = &self.accounts {
                if let Err(error) = accounts.match_player(match_id, pid) {
                    log_warn!("Match history: adding a late player failed: {error}");
                }
            }
        }
        let owner = gathering.owner;
        // A game that takes over a lobby whose host left creates a new one
        // and never calls LaunchSession (seen 2026-12-08), so without this its
        // races went unrecorded. Normal lobbies are launched at creation and
        // already have a match by the time a second player joins.
        let players = gathering.participants.len();
        let game_lobby = gathering.kind == "ATVGameSession";
        if match_id.is_none()
            && game_lobby
            && players >= 2
            && !self.is_standin(pid)
            && !is_peer_gid(id)
            // A seat warmer only hands its lobby over, unless it stays as
            // host (`fakestation/host_race.rs`): record that race too.
            && (!self.is_seat_warmer(owner)
                || crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST"))
        {
            log_info!("Match history: lobby {id} was never launched; starting its match on a join");
            self.start_lobby_match(id);
        }
        if owner != pid {
            self.notify(owner, pid, NOTIFY_JOIN, [id, pid], message);
        }
        // Two real players and our own car make the three the game wants, so
        // the stand-in of a hosted lobby makes way for the second.
        if self.is_seat_warmer(owner)
            && !self.is_standin(pid)
            && crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST")
        {
            self.drop_hosted_standins(id);
        }
        if self.is_seat_warmer(owner) && !self.is_standin(pid) {
            // Tell the fake host how its guest reaches the stand-in there.
            let standins: Vec<u32> = self.gatherings.get(&id).map_or_else(Vec::new, |lobby| {
                lobby
                    .participants
                    .iter()
                    .copied()
                    .filter(|&other| other != owner && self.is_standin(other))
                    .collect()
            });
            if let Some(tunnel) = &mut self.race_tunnel {
                for standin in standins {
                    tunnel.host_standin(owner, standin, pid);
                }
            }
            if crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST") {
                let guests: Vec<u32> = self.gatherings.get(&id).map_or_else(Vec::new, |lobby| {
                    lobby
                        .participants
                        .iter()
                        .copied()
                        .filter(|&other| other != owner && other != pid && !self.is_standin(other))
                        .collect()
                });
                if let Some(tunnel) = &mut self.race_tunnel {
                    for other in guests {
                        tunnel.host_guest(owner, other, pid);
                    }
                }
            }
        }
        self.joining = Some(pid);
        self.refresh_standin(id);
        self.joining = None;
        Ok(())
    }

    fn drop_hosted_standins(&mut self, id: u32) {
        let Some(lobby) = self.gatherings.get(&id) else {
            return;
        };
        let owner = lobby.owner;
        let (standins, real): (Vec<u32>, Vec<u32>) = lobby
            .participants
            .iter()
            .copied()
            .filter(|&pid| pid != owner)
            .partition(|&pid| self.is_standin(pid));
        if real.len() < 2 {
            return;
        }
        for standin in standins {
            if let Some(lobby) = self.gatherings.get_mut(&id) {
                lobby.participants.retain(|&pid| pid != standin);
            }
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.host_standin_left(owner, standin);
            }
            log_info!("Lobby {id}: the stand-in PID {standin} left for a second player");
        }
    }

    /// Ends a participation, telling the owner. False if there was none.
    fn leave(&mut self, pid: u32, id: u32) -> bool {
        let Some(gathering) = self.gatherings.get_mut(&id) else {
            return false;
        };
        let before = gathering.participants.len();
        gathering.participants.retain(|&p| p != pid);
        let left = gathering.participants.len() != before;
        let owner = gathering.owner;
        let still_here = gathering.participants.clone();
        if left && owner != pid {
            self.notify(owner, pid, NOTIFY_LEAVE, [id, pid], "");
        }
        if left {
            if self.is_seat_warmer(owner)
                && crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST")
            {
                // The host and its stand-in stay paired; both forget the
                // guest, or the stand-in follows it into its next lobby.
                if let Some(tunnel) = &mut self.race_tunnel {
                    tunnel.host_guest_left(&still_here, pid);
                }
            } else if self.is_seat_warmer(owner) {
                // The guest left the pre-hosted lobby before the handoff: drop
                // the host's peer session state so the next guest starts fresh.
                if let Some(tunnel) = &mut self.race_tunnel {
                    tunnel.forget_standin(owner);
                }
            }
            self.refresh_standin(id);
        }
        left
    }

    /// Auto-accepts an invitation to the virtual "Stand-in" friend: adds
    /// one free (or newly allocated) pool stand-in to a private lobby.
    /// Public lobbies are out of scope and keep their normal top-up rules.
    fn invite_standin(&mut self, pid: u32, id: u32, _message: &str) -> bool {
        if !self.standin_friend_enabled() {
            return false;
        }
        let Some(gathering) = self.gatherings.get(&id) else {
            return false;
        };
        if gathering.kind != "ATVGameSession"
            || gathering.is_public() != Some(false)
            || self.is_seat_warmer(gathering.owner)
        {
            return false;
        }
        let (owner, host, max) = (gathering.owner, gathering.host, gathering.max);
        if self.tunnelled.contains_key(&owner) {
            log_warn!(
                "Private lobby {id}: PID {pid} invited the Stand-in friend, but a tunnelled host cannot be joined"
            );
            return false;
        }
        if max != 0 && gathering.participants.len() >= usize::from(max) {
            log_warn!(
                "Private lobby {id}: PID {pid} invited the Stand-in friend, but the lobby is full"
            );
            return false;
        }
        let seat_pids: Vec<u32> = self.seat_warmers.values().map(|seat| seat.pid).collect();
        let in_use: HashSet<u32> = self
            .gatherings
            .values()
            .flat_map(|gathering| gathering.participants.iter().copied())
            .collect();
        let free = self
            .standins
            .iter()
            .find(|standin| !seat_pids.contains(&standin.pid) && !in_use.contains(&standin.pid))
            .cloned();
        let Some(standin) = free.or_else(|| {
            let allocated = self.alloc_standin();
            if allocated.is_none() {
                log_warn!(
                    "Private lobby {id}: PID {pid} invited the Stand-in friend, but the stand-in pool is empty or at its cap"
                );
            }
            allocated
        }) else {
            return false;
        };
        let real: Vec<u32> = self
            .gatherings
            .get(&id)
            .map(|gathering| {
                gathering
                    .participants
                    .iter()
                    .copied()
                    .filter(|&p| !self.is_standin(p) && !is_peer_pid(p))
                    .collect()
            })
            .unwrap_or_default();
        let Some(gathering) = self.gatherings.get_mut(&id) else {
            return false;
        };
        gathering.participants.push(standin.pid);
        if !is_peer_pid(host) {
            if let Some(urls) = self.stations.get(&host).cloned() {
                self.stations.insert(standin.pid, urls);
            }
        }
        self.names.insert(standin.pid, standin.name.clone());
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.forget_standin(standin.pid);
        }
        for other in real {
            self.notify(
                other,
                standin.pid,
                NOTIFY_JOIN,
                [id, standin.pid],
                &standin.name,
            );
        }
        self.standin_added_by.insert(standin.pid, pid);
        log_info!(
            "Private lobby {id}: PID {pid} invited the Stand-in friend; added {} (PID {})",
            standin.name,
            standin.pid
        );
        self.refresh_standin(id);
        true
    }

    /// Adds or removes stand-ins so a public lobby reaches the three
    /// participants the game's automatic countdown wants: two beside a
    /// solo host, one beside two real players. A solo host can start a
    /// public race with them; the earlier wait-for-a-guest rule was for
    /// testing by hand. They leave again when a real player leaves (one
    /// returns) or a third real player joins (both go).
    /// The configured stand-ins are a
    /// server-wide pool
    /// (`SPLITSECPC_MAX_STANDIN_COUNT` is how many may exist in total;
    /// unset is unlimited), shared between simultaneous public lobbies
    /// in pool
    /// order; a lobby whose turn comes when the pool is empty (and at
    /// its limit) gets none. They leave again when a third real player
    /// joins or the lobby stops being public.
    fn refresh_standin(&mut self, id: u32) {
        let seat_pids: Vec<u32> = self.seat_warmers.values().map(|seat| seat.pid).collect();
        if self
            .gatherings
            .get(&id)
            .is_some_and(|gathering| seat_pids.contains(&gathering.owner))
        {
            // The pre-hosted seat-warmer lobby waits for a real guest; it is
            // not topped up with guest stand-ins (that could start a race
            // before the real guest takes host ownership).
            return;
        }
        if is_peer_gid(id) && !self.allowed_peer_lobbies.contains(&id) {
            // A peer public lobby without an allowlisted player is only
            // listed here: no stand-ins are sent into it.
            return;
        }
        let standins: Vec<Standin> = self
            .standins
            .iter()
            .filter(|standin| !seat_pids.contains(&standin.pid))
            .cloned()
            .collect();
        if standins.is_empty() && !self.standin_peer {
            return;
        }
        let is_standin = |p: u32| standins.iter().any(|s| s.pid == p);
        let (host, at, desired, present, real, free) = {
            let Some(gathering) = self.gatherings.get(&id) else {
                return;
            };
            let real: Vec<u32> = gathering
                .participants
                .iter()
                .copied()
                .filter(|&p| !is_standin(p))
                .collect();
            let present: Vec<Standin> = gathering
                .participants
                .iter()
                .filter_map(|p| standins.iter().find(|s| s.pid == *p).cloned())
                .collect();
            let slots = if gathering.max == 0 {
                8
            } else {
                usize::from(gathering.max)
            };
            // Top a public lobby up to the three participants the game
            // wants to start: two stand-ins beside a solo host, one
            // beside two real players. A solo host can start a public
            // race now; the old "wait for a guest" rule was for testing
            // lobbies by hand. A third real player frees the stand-in
            // slots. Never beyond its slot count.
            let desired = if gathering.is_public() == Some(true) && (1..3).contains(&real.len()) {
                (3 - real.len()).min(slots.saturating_sub(real.len()))
            } else if gathering.is_public() == Some(false) {
                // Stand-ins invited through the virtual friend stay in a
                // private lobby until a real player displaces them or the
                // inviter removes the friend.
                present.len()
            } else {
                0
            };
            // Pool stand-ins not currently in any lobby.
            let in_use: std::collections::HashSet<u32> = self
                .gatherings
                .values()
                .flat_map(|g| g.participants.iter().copied())
                .collect();
            let free: Vec<Standin> = standins
                .iter()
                .filter(|s| !in_use.contains(&s.pid))
                .cloned()
                .collect();
            let at = gathering
                .participants
                .iter()
                .position(|&p| p == gathering.host)
                .map_or(0, |index| index + 1);
            (gathering.host, at, desired, present, real, free)
        };
        let need = desired.saturating_sub(present.len());
        // Delayed top-up (see the `standin_delay` field): until
        // the due time passes, add nobody - the lobby stays in
        // WAITING so a real guest can join and sync with the
        // host first. `refresh_due_standins` re-runs this when
        // the due time passes. (Nothing can need removing
        // before then: no stand-in has been added yet.)
        if need > 0
            && self
                .standin_due
                .get(&id)
                .is_some_and(|due| Instant::now() < *due)
        {
            return;
        }
        // Add the missing stand-ins right after the host, in pool order,
        // allocating new ones if the free ones run out.
        let mut additions: Vec<Standin> = free.iter().take(need).cloned().collect();
        while additions.len() < need {
            match self.alloc_standin() {
                Some(standin) => additions.push(standin),
                None => break,
            }
        }
        if additions.len() < need {
            match self.standin_limit {
                Some(limit) if self.standins.len() >= limit => log_warn!(
                    "Lobby {id} needs a stand-in but the stand-in cap \
                     (SPLITSECPC_MAX_STANDIN_COUNT={limit}) is reached; it gets {} of \
                     its {} stand-in(s) (already present: {})",
                    additions.len(),
                    need,
                    present.len()
                ),
                _ => log_warn!(
                    "Lobby {id} needs {} stand-in(s) but only {} could be allocated",
                    need,
                    additions.len()
                ),
            }
        }
        for (inserted, standin) in additions.iter().enumerate() {
            if let Some(gathering) = self.gatherings.get_mut(&id) {
                let at = (at + inserted).min(gathering.participants.len());
                gathering.participants.insert(at, standin.pid);
            }
            // Give it a real, answering address: the host's own. A synthetic
            // URL here made the game ask the stand-in to probe and, with no
            // game behind it, the real clients left the lobby. A peer's
            // lobby has no local host: the stand-in's station URL is made
            // per peer in `local_player`.
            if !is_peer_pid(host) {
                if let Some(urls) = self.stations.get(&host).cloned() {
                    self.stations.insert(standin.pid, urls);
                }
            }
            // The game resolves a participant's name through the player list;
            // a PID with no name is not counted as a player.
            self.names.insert(standin.pid, standin.name.clone());
            // A pooled stand-in starts each lobby with no peer
            // sessions: stray datagrams on its ports recreate peer
            // state while it sits idle between lobbies (the games
            // resend the previous lobby's data for a while), and a
            // half-open session formed then blocks the fresh
            // handshake this lobby needs (lobbies 30-32, 2026-12-13).
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.forget_standin(standin.pid);
            }
            // Peer players hear about it from their own server when the
            // stand-in's shadow joins there; only ours need the notice.
            for other in real.iter().filter(|other| !is_peer_pid(**other)) {
                self.notify(
                    *other,
                    standin.pid,
                    NOTIFY_JOIN,
                    [id, standin.pid],
                    &standin.name,
                );
            }
            log_info!(
                "Lobby {id}: added the stand-in {} (PID {}) for {} real players",
                standin.name,
                standin.pid,
                real.len()
            );
        }
        // Remove any beyond the desired count, last added first.
        for standin in present.iter().skip(desired).rev() {
            self.remove_one_standin(id, standin, true);
        }
        // Stand-ins in the same room are stations to each other: pair
        // them (and drop the sessions of any that left) so the host sees
        // a full room, not one of them stuck at SYNCING.
        let standins_now: Vec<u32> = self
            .gatherings
            .get(&id)
            .map(|gathering| {
                gathering
                    .participants
                    .iter()
                    .copied()
                    .filter(|pid| self.is_standin(*pid))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.set_standin_peers(&standins_now);
        }
    }

    /// Removes every stand-in from one lobby, telling the others if asked.
    fn remove_standin(&mut self, id: u32, announce: bool) {
        let present: Vec<Standin> = self
            .gatherings
            .get(&id)
            .map(|gathering| {
                gathering
                    .participants
                    .iter()
                    .filter_map(|p| self.standins.iter().find(|s| s.pid == *p).cloned())
                    .collect()
            })
            .unwrap_or_default();
        for standin in present.iter().rev() {
            self.remove_one_standin(id, standin, announce);
        }
    }

    /// Removes one stand-in from one lobby and, if no lobby has it any more,
    /// its station and name.
    fn remove_one_standin(&mut self, id: u32, standin: &Standin, announce: bool) {
        let removed = self
            .gatherings
            .get_mut(&id)
            .and_then(|gathering| {
                gathering
                    .participants
                    .iter()
                    .position(|&p| p == standin.pid)
                    .map(|index| gathering.participants.remove(index))
            })
            .is_some();
        if removed && announce {
            let others = self
                .gatherings
                .get(&id)
                .map(|gathering| gathering.participants.clone())
                .unwrap_or_default();
            for other in others {
                if !self.is_standin(other) && !is_peer_pid(other) && self.joining != Some(other) {
                    self.notify(other, standin.pid, NOTIFY_LEAVE, [id, standin.pid], "");
                }
            }
        }
        if removed {
            self.standin_added_by.remove(&standin.pid);
            log_info!(
                "Lobby {id}: removed the stand-in {} (PID {})",
                standin.name,
                standin.pid
            );
        }
        if removed
            && self
                .gatherings
                .values()
                .all(|gathering| !gathering.participants.contains(&standin.pid))
        {
            self.stations.remove(&standin.pid);
            self.names.remove(&standin.pid);
            // Its tunnel ports stay open: a real player who displaced it
            // still probes the address it was given, and freeing the port
            // at once made that probe time out and the joiner abandon the
            // lobby. The fake station clears its session state when the
            // peer disconnects, which is what keeps lobby leave fast.
            // Its peer sessions go too, though: keeping the old
            // handshake state made a returning stand-in believe a
            // session was live, so it never initiated a fresh one in
            // the next lobby (2026-12-12: a recreated lobby waited
            // forever with the stand-ins allocated but silent).
            if let Some(tunnel) = &mut self.race_tunnel {
                tunnel.forget_standin(standin.pid);
            }
        }
    }

    /// A player left: their gatherings go and their participations end.
    pub fn player_gone(&mut self, pid: u32) {
        if let Some(peering) = &self.peering {
            if !is_peer_pid(pid) {
                let _ = peering.intents.send(peer::Intent::Gone { pid });
            }
        }
        if let Some(tunnel) = &mut self.race_tunnel {
            tunnel.forget(pid);
        }
        self.stations.remove(&pid);
        self.tunnelled.remove(&pid);
        self.invitations.retain(|i| i.guest != pid);
        self.remove_owned_by(pid);
        for id in self.gatherings.keys().copied().collect::<Vec<_>>() {
            self.leave(pid, id);
        }
    }

    /// The open public lobbies, for the website's live page: who is in
    /// each and, while known, its last match. Private lobbies are never
    /// listed.
    pub fn public_lobbies(&self) -> Vec<PublicLobby> {
        let mut lobbies: Vec<PublicLobby> = self
            .gatherings
            .values()
            .filter(|gathering| gathering.is_public() == Some(true))
            .map(|gathering| PublicLobby {
                id: gathering.id,
                mode: gathering.mode().map(|mode| match mode {
                    0 => "race",
                    1 => "elimination",
                    _ => "survival",
                }),
                min: gathering.min,
                max: gathering.max,
                players: gathering
                    .participants
                    .iter()
                    .filter_map(|pid| {
                        let standin = self.is_standin(*pid);
                        let name = self
                            .names
                            .get(pid)
                            .cloned()
                            .or_else(|| self.peer_players.get(pid).map(|p| p.name.clone()))
                            .or_else(|| {
                                self.standins
                                    .iter()
                                    .find(|standin| standin.pid == *pid)
                                    .map(|standin| standin.name.clone())
                            })?;
                        Some(PublicLobbyPlayer { name, standin })
                    })
                    .collect(),
                match_id: self.matches.get(&gathering.id).copied(),
            })
            .collect();
        lobbies.sort_by_key(|lobby| lobby.id);
        lobbies
    }

    /// Every lobby and registered player at once, for the operator
    /// snapshot (`GET /api/v1/state`, the `status` command). Station
    /// URLs hold addresses, so this stays behind the API token.
    pub fn snapshot(&self) -> StateSnapshot {
        let mut lobby_of: HashMap<u32, u32> = HashMap::new();
        let mut lobbies = Vec::new();
        for gathering in self.gatherings.values() {
            for pid in &gathering.participants {
                lobby_of.insert(*pid, gathering.id);
            }
            lobbies.push(LobbyState {
                id: gathering.id,
                kind: gathering.kind.clone(),
                owner: gathering.owner,
                host: gathering.host,
                description: gathering.description.clone(),
                min: gathering.min,
                max: gathering.max,
                settings: gathering.settings,
                public: gathering.is_public(),
                mode: gathering.mode().map(|mode| match mode {
                    0 => "race",
                    1 => "elimination",
                    _ => "survival",
                }),
                attributes: (0..10).filter_map(|i| gathering.attribute(i)).collect(),
                participants: gathering.participants.clone(),
                match_id: self.matches.get(&gathering.id).copied(),
            });
        }
        let mut pids: HashSet<u32> = HashSet::new();
        pids.extend(self.names.keys().copied());
        pids.extend(self.stations.keys().copied());
        pids.extend(lobby_of.keys().copied());
        pids.extend(self.standins.iter().map(|standin| standin.pid));
        let mut players: Vec<PlayerState> = pids
            .into_iter()
            .map(|pid| PlayerState {
                pid,
                name: self.names.get(&pid).cloned().or_else(|| {
                    self.standins
                        .iter()
                        .find(|standin| standin.pid == pid)
                        .map(|standin| standin.name.clone())
                }),
                stations: self.stations.get(&pid).cloned().unwrap_or_default(),
                lobby: lobby_of.get(&pid).copied(),
                standin: self.is_standin(pid),
                tunnelled: self.tunnelled.contains_key(&pid),
                peer: self.peer_players.get(&pid).map(|p| p.peer),
            })
            .collect();
        players.sort_by_key(|player| player.pid);
        StateSnapshot {
            lobbies,
            players,
            invitations: self
                .invitations
                .iter()
                .map(|invitation| InvitationState {
                    gathering: invitation.gathering,
                    guest: invitation.guest,
                    message: invitation.message.clone(),
                })
                .collect(),
            newest_lobby: self.last_id,
        }
    }

    /// Open lobbies, the players in them, and the ID of the newest lobby.
    pub fn totals(&self) -> (usize, Vec<u32>, u32) {
        let mut players: Vec<u32> = self
            .gatherings
            .values()
            .flat_map(|g| g.participants.iter().copied())
            .filter(|&pid| !self.is_standin(pid))
            .collect();
        players.sort_unstable();
        (self.gatherings.len(), players, self.last_id)
    }

    /// The open lobbies and who owns them, for telling whose new lobbies these
    /// are in the daily statistics.
    pub fn owners(&self) -> Vec<(u32, u32)> {
        self.gatherings
            .values()
            .map(|gathering| (gathering.id, gathering.owner))
            .collect()
    }

    /// The players in public and in private lobbies, by mode: race,
    /// elimination and survival. Lobbies whose tail is not understood are left
    /// out, but still count in `totals`.
    pub fn mode_players(&self) -> [ModeCounts; 3] {
        let mut modes = [ModeCounts::default(); 3];
        for gathering in self.gatherings.values() {
            let (Some(mode), Some(public)) = (gathering.mode(), gathering.is_public()) else {
                continue;
            };
            let counts = &mut modes[mode];
            let real = gathering
                .participants
                .iter()
                .filter(|&&pid| !self.is_standin(pid))
                .count();
            if public {
                counts.public += real;
            } else {
                counts.private += real;
            }
        }
        modes
    }

    pub fn report_gauges(&self) {
        let players = self
            .gatherings
            .values()
            .map(|g| {
                g.participants
                    .iter()
                    .filter(|&&p| !self.is_standin(p))
                    .count()
            })
            .sum();
        metrics::set("splitsecpc_lobbies", "", self.gatherings.len());
        metrics::set("splitsecpc_lobby_players", "", players);
        // A separate tunnels process reports its own.
        if let Some(ports) = self.race_tunnel.as_ref().and_then(|tunnel| tunnel.ports()) {
            metrics::set("splitsecpc_race_tunnel_ports", "", ports);
        }
    }

    /// Whether the player shares a gathering with somebody else.
    pub fn in_game(&self, pid: u32) -> bool {
        self.gatherings
            .values()
            .any(|g| g.participants.len() > 1 && g.participants.contains(&pid))
    }

    fn list(&self, offset: u32, size: u32, wanted: impl Fn(&Gathering) -> bool) -> Vec<u8> {
        let found: Vec<&Gathering> = self
            .gatherings
            .values()
            .filter(|g| wanted(g))
            .skip(offset as usize)
            .take(size.min(MAX_RESULTS) as usize)
            .collect();
        found
            .iter()
            .fold(Writer::default().u32(found.len() as u32), |w, g| g.write(w))
            .0
    }

    /// Answers a MatchMaking call by `pid`: the response data or an error code.
    /// `None` if the method is unknown or the parameters are malformed.
    pub fn call(
        &mut self,
        pid: u32,
        method: u32,
        parameters: &[u8],
    ) -> Option<Result<Vec<u8>, u32>> {
        let mut reader = Reader(parameters);
        let data = match method {
            // RegisterGathering
            1 => {
                let mut gathering = Gathering::read(&mut reader)?;
                self.remove_owned_by(pid);
                if self.gatherings.len() >= MAX_GATHERINGS {
                    return Some(Err(ERROR_ACCESS_DENIED));
                }
                self.last_id += 1;
                (gathering.id, gathering.owner, gathering.host) = (self.last_id, pid, pid);
                let rejoining = self
                    .seat_warmer_rejoin
                    .iter()
                    .find_map(|(&mode, rejoin)| (rejoin.guest == pid).then_some(mode));
                let public = gathering.is_public() == Some(true);
                if let Some(mode) = rejoining {
                    self.seat_warmer_rejoin.remove(&mode);
                    if public {
                        log_info!(
                            "Public lobby: seat-warmer guest PID {pid} created lobby {}; adding fresh stand-ins at once",
                            self.last_id
                        );
                    } else {
                        log_info!(
                            "Public lobby: seat-warmer guest PID {pid} created a non-public lobby {}; not adding stand-ins",
                            self.last_id
                        );
                    }
                }
                // Delayed top-up (see the `standin_delay` field):
                // a public lobby's stand-ins arrive only after
                // the delay, so a real guest can join during
                // WAITING and sync with the host first. A guest whose
                // seat-warmer lobby just handed over gets its stand-ins
                // back at once instead.
                if rejoining.is_none() && !self.standin_delay.is_zero() && public {
                    self.standin_due
                        .insert(self.last_id, Instant::now() + self.standin_delay);
                }
                self.gatherings.insert(self.last_id, gathering);
                self.refresh_standin(self.last_id);
                Writer::default().u32(self.last_id).0
            }
            // UnregisterGathering
            2 => {
                let id = reader.u32()?;
                let owned = self.gatherings.get(&id).is_some_and(|g| g.owner == pid);
                if owned {
                    self.remove(id);
                }
                boolean(owned)
            }
            // UpdateGathering
            4 => {
                let new = Gathering::read(&mut reader)?;
                let id = new.id;
                let result = match self.gatherings.get_mut(&new.id) {
                    Some(old) if old.owner == pid && old.kind == new.kind => {
                        *old = Gathering {
                            owner: old.owner,
                            host: old.host,
                            participants: std::mem::take(&mut old.participants),
                            ..new
                        };
                        boolean(true)
                    }
                    // Joiners send it back unchanged after joining.
                    Some(old) => boolean(old.participants.contains(&pid)),
                    None => boolean(false),
                };
                self.refresh_standin(id);
                result
            }
            // Invite: only those already in the gathering, or its owner, may.
            5 => {
                let id = reader.u32()?;
                let guests = read_pids(&mut reader)?;
                let message = reader.string().unwrap_or_default();
                let Some(gathering) = self.gatherings.get(&id) else {
                    return Some(Err(ERROR_INVALID_GID));
                };
                let allowed = gathering.owner == pid || gathering.participants.contains(&pid);
                // False also tells that a block kept it from being sent.
                let mut sent = allowed;
                if allowed && message.len() <= 256 {
                    for guest in guests {
                        if guest == VIRTUAL_STANDIN_PID {
                            // The virtual friend accepts for itself: one
                            // stand-in per invitation, into a private lobby.
                            sent &= self.invite_standin(pid, id, &message);
                            continue;
                        }
                        sent &= !self.blocked(pid, guest);
                        self.invitations
                            .retain(|i| (i.gathering, i.guest) != (id, guest));
                        let online =
                            self.stations.contains_key(&guest) && !self.blocked(pid, guest);
                        if online && self.invitations.len() < MAX_INVITATIONS {
                            self.invitations.push(Invitation {
                                gathering: id,
                                guest,
                                message: message.clone(),
                            });
                        }
                    }
                }
                boolean(sent)
            }
            // AcceptInvitation joins: the game sends no Participate after it.
            // DeclineInvitation only forgets the invitation.
            6 | 7 => {
                let id = reader.u32()?;
                let message = reader.string().unwrap_or_default();
                let before = self.invitations.len();
                self.invitations
                    .retain(|i| (i.gathering, i.guest) != (id, pid));
                let invited = self.invitations.len() != before;
                if invited && method == 6 {
                    if let Err(code) = self.join(pid, id, &message) {
                        return Some(Err(code));
                    }
                }
                boolean(invited)
            }
            // CancelInvitation
            8 => {
                let id = reader.u32()?;
                let guests = read_pids(&mut reader)?;
                let owned = self.gatherings.get(&id).is_some_and(|g| g.owner == pid);
                if owned {
                    self.invitations
                        .retain(|i| i.gathering != id || !guests.contains(&i.guest));
                }
                boolean(owned)
            }
            // GetInvitationsSent
            9 => {
                let id = reader.u32()?;
                let owned = self.gatherings.get(&id).is_some_and(|g| g.owner == pid);
                invitation_list(
                    self.invitations
                        .iter()
                        .filter(|i| owned && i.gathering == id),
                )
            }
            // GetInvitationsReceived
            10 => invitation_list(self.invitations.iter().filter(|i| i.guest == pid)),
            // Participate
            11 => {
                let id = reader.u32()?;
                let message = reader.string().unwrap_or_default();
                if let Err(code) = self.join(pid, id, &message) {
                    return Some(Err(code));
                }
                boolean(true)
            }
            // CancelParticipation
            12 => {
                let id = reader.u32()?;
                boolean(self.leave(pid, id))
            }
            // GetParticipantsURLs: those who joined before the caller, host
            // first, then always the caller's own. The game stops reading at
            // its own PID, and crashes if it is missing.
            16 => {
                let Some(gathering) = self.gatherings.get(&reader.u32()?) else {
                    return Some(Err(ERROR_INVALID_GID));
                };
                let mut earlier: Vec<u32> = gathering.participants.clone();
                earlier.sort_by_key(|&p| p != gathering.host);
                if let Some(own) = earlier.iter().position(|&p| p == pid) {
                    earlier.truncate(own);
                }
                earlier.push(pid);
                let urls: Vec<String> = earlier
                    .into_iter()
                    .flat_map(|other| self.stations_for(pid, other).unwrap_or_default())
                    .collect();
                urls.iter()
                    .fold(Writer::default().u32(urls.len() as u32), |w, url| {
                        w.string(url)
                    })
                    .0
            }
            // FindByType: the public lobby search. Private rooms are only
            // reachable by their single ID (or an invitation), never listed.
            17 => {
                let kind = reader.string()?;
                let (offset, size) = (reader.u32()?, reader.u32()?);
                self.list(offset, size, |g| {
                    g.kind == kind && g.is_public() == Some(true) && self.same_pool(pid, g.owner)
                })
            }
            // FindByDescription
            18 => {
                let text = reader.string()?;
                let (offset, size) = (reader.u32()?, reader.u32()?);
                self.list(offset, size, |g| {
                    g.description == text
                        && g.is_public() == Some(true)
                        && self.same_pool(pid, g.owner)
                })
            }
            // FindBySingleID
            21 => {
                let Some(gathering) = self.gatherings.get(&reader.u32()?) else {
                    return Some(Err(ERROR_INVALID_GID));
                };
                gathering.write(Writer::default().u8(1)).0
            }
            // LaunchSession
            26 => {
                let id = reader.u32()?;
                if !self
                    .gatherings
                    .get(&id)
                    .is_some_and(|gathering| gathering.owner == pid)
                {
                    return Some(Ok(boolean(false)));
                }
                // The game calls this as soon as a public lobby exists, before
                // anyone has joined, so it is session registration, not the
                // start signal. Answer it and leave the lobby open; the race
                // starts between the games when enough players are in it.
                self.start_lobby_match(id);
                boolean(true)
            }
            // SetState
            30 => {
                let (id, state) = (reader.u32()?, reader.u32()?);
                match self.gatherings.get_mut(&id).filter(|g| g.owner == pid) {
                    Some(gathering) => {
                        gathering.settings[3] = state;
                        boolean(true)
                    }
                    None => boolean(false),
                }
            }
            _ => return None,
        };
        Some(Ok(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standin_display_names() {
        assert_eq!(standin_display_name(0), "ARMSTRONG");
        assert_eq!(standin_display_name(1), "SMITH");
        assert_eq!(standin_display_name(5), "NEUER");
        assert_eq!(standin_display_name(91), "PARRISH");
        assert_eq!(standin_display_name(92), "AI");
    }

    #[test]
    fn public_lobbies_list_only_public_ones_with_names() {
        let mut matchmaking = Matchmaking::default();
        matchmaking.names.insert(1000, "HOST".into());
        matchmaking.names.insert(1001, "GUEST".into());
        matchmaking
            .stations
            .insert(1001, vec!["prudp:/address=192.0.2.1;port=9103".into()]);
        matchmaking
            .gatherings
            .insert(7, gathering(7, 3, 2, &[1000]));
        matchmaking
            .gatherings
            .insert(8, gathering(8, 3, 1, &[1001]));
        let lobbies = matchmaking.public_lobbies();
        assert_eq!(lobbies.len(), 1);
        assert_eq!(lobbies[0].id, 8);
        assert_eq!(lobbies[0].mode, Some("elimination"));
        assert_eq!(lobbies[0].players[0].name, "GUEST");
        assert!(!serde_json::to_string(&lobbies)
            .unwrap()
            .contains("192.0.2.1"));
    }

    #[test]
    fn snapshot_lists_players_and_lobbies() {
        let mut matchmaking = Matchmaking::default();
        matchmaking.names.insert(1000, "HOST".into());
        matchmaking.names.insert(1001, "GUEST".into());
        matchmaking
            .stations
            .insert(1001, vec!["prudp:/address=192.0.2.1;port=9103".into()]);
        // Event 3 (elimination), visibility 2 (private).
        matchmaking
            .gatherings
            .insert(7, gathering(7, 3, 2, &[1000, 1001]));
        matchmaking.last_id = 7;
        matchmaking.set_standin();
        let snapshot = matchmaking.snapshot();
        assert_eq!(snapshot.newest_lobby, 7);
        assert_eq!(snapshot.lobbies.len(), 1);
        let lobby = &snapshot.lobbies[0];
        assert_eq!(lobby.id, 7);
        assert_eq!(lobby.host, 1000);
        assert_eq!(lobby.mode, Some("elimination"));
        assert_eq!(lobby.public, Some(false));
        assert_eq!(lobby.participants, vec![1000, 1001]);
        assert_eq!(lobby.attributes.len(), 10);
        let host = snapshot
            .players
            .iter()
            .find(|player| player.pid == 1000)
            .expect("host player");
        assert_eq!(host.name.as_deref(), Some("HOST"));
        assert_eq!(host.lobby, Some(7));
        assert!(!host.standin && !host.tunnelled);
        let guest = snapshot
            .players
            .iter()
            .find(|player| player.pid == 1001)
            .expect("guest player");
        assert_eq!(guest.stations.len(), 1);
        let standin = snapshot
            .players
            .iter()
            .find(|player| player.pid == STANDIN_PID)
            .expect("stand-in player");
        assert!(standin.standin);
        assert_eq!(standin.name.as_deref(), Some("ARMSTRONG"));
        assert_eq!(standin.lobby, None);
    }

    /// The game's own RegisterGathering parameters.
    const REGISTER: &str = "0f0041545647616d6553657373696f6e00590000005500000000000000000000000000000002000800010000000000000000000000000000000b0057656e74546865466f780001000000000000000000000000000000000000000000000001000000000000000000000000000000";

    fn gathering(id: u32, event: u32, visibility: u32, players: &[u32]) -> Gathering {
        Gathering {
            kind: "ATVGameSession".into(),
            id,
            owner: 1000,
            host: 1000,
            min: 2,
            max: 8,
            settings: [1, 0, 0, 0],
            description: "test".into(),
            tail: [visibility, event, 0, 0, 0, 0, 1, 0, 0, 0]
                .into_iter()
                .fold(Writer::default(), Writer::u32)
                .0,
            participants: players.to_vec(),
        }
    }

    #[derive(Default)]
    struct RecordingAccounts(
        std::sync::Mutex<Vec<String>>,
        std::sync::Mutex<std::collections::HashSet<i16>>,
    );

    impl crate::accounts::Accounts for RecordingAccounts {
        fn by_name(&self, name: &str) -> Result<Option<crate::accounts::Account>, String> {
            let names = self.0.lock().unwrap();
            Ok(names
                .iter()
                .position(|recorded| recorded == name)
                .map(|index| crate::accounts::Account {
                    pid: 6000 + index as u32,
                    key: [0; 16],
                }))
        }

        fn create(&self, name: &str, _hash: [u8; 16]) -> Result<bool, String> {
            let mut names = self.0.lock().unwrap();
            if names.iter().any(|recorded| recorded == name) {
                return Ok(false);
            }
            names.push(name.to_string());
            Ok(true)
        }

        fn by_pid(&self, _pid: u32) -> Result<Option<crate::accounts::Account>, String> {
            Ok(None)
        }

        fn road_folded_matches(&self, track: i16) -> Result<u32, String> {
            Ok(u32::from(self.1.lock().unwrap().contains(&track)))
        }

        fn match_started(
            &self,
            lobby: u32,
            host: u32,
            mode: Option<u8>,
            visibility: Option<u8>,
            players: &[u32],
        ) -> Result<Uuid, String> {
            self.0.lock().unwrap().push(format!(
                "start {lobby} {host} {mode:?} {visibility:?} {players:?}"
            ));
            Ok(Uuid::from_u128(7))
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
    }

    #[derive(Default)]
    struct RecordedTunnel {
        ready: Option<u32>,
        configs: Vec<(u32, SeatWarmerConfig)>,
        retired: Vec<u32>,
        forgotten: Vec<u32>,
        paired: Vec<Vec<u32>>,
        peers: HashSet<u32>,
    }

    struct RecordingTunnel {
        state: Arc<std::sync::Mutex<RecordedTunnel>>,
    }

    impl RecordingTunnel {
        fn new() -> (Self, Arc<std::sync::Mutex<RecordedTunnel>>) {
            let state = Arc::new(std::sync::Mutex::new(RecordedTunnel::default()));
            (
                RecordingTunnel {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl RaceTunnels for RecordingTunnel {
        fn ip(&self) -> std::net::Ipv4Addr {
            std::net::Ipv4Addr::new(192, 0, 2, 30)
        }
        fn set_player(&mut self, _pid: u32, _address: SocketAddr) {}
        fn forget(&mut self, pid: u32) {
            self.state.lock().unwrap().peers.remove(&pid);
        }
        fn port(&mut self, viewer: u32, target: u32) -> std::io::Result<u16> {
            let mut state = self.state.lock().unwrap();
            state.peers.insert(viewer);
            state.peers.insert(target);
            Ok(31200)
        }
        fn target(&mut self, _viewer: u32, _number: u16) -> Option<u32> {
            None
        }
        fn start_match(
            &mut self,
            _id: Uuid,
            _participants: &[u32],
            _info: crate::racetunnel::MatchInfo,
        ) {
        }
        fn add_player(&mut self, _session: Uuid, _pid: u32) {}
        fn end_match(&mut self, _session: Uuid) {}
        fn enable_fake_station(&mut self, pid: u32, _name: &str) {
            self.state.lock().unwrap().peers.insert(pid);
        }
        fn enable_seat_warmer(&mut self, pid: u32, _name: &str, config: SeatWarmerConfig) {
            let mut state = self.state.lock().unwrap();
            state.configs.push((pid, config));
            state.peers.insert(pid);
        }
        fn seat_warmer_ready(&mut self) -> Option<u32> {
            self.state.lock().unwrap().ready
        }
        fn retire_seat_warmer(&mut self, pid: u32) {
            let mut state = self.state.lock().unwrap();
            state.retired.push(pid);
            state.peers.remove(&pid);
        }
        fn forget_standin(&mut self, pid: u32) {
            self.state.lock().unwrap().forgotten.push(pid);
        }
        fn set_standin_peers(&mut self, present: &[u32]) {
            self.state.lock().unwrap().paired.push(present.to_vec());
        }
        fn ports(&self) -> Option<usize> {
            Some(self.state.lock().unwrap().peers.len())
        }
        fn save(&self) -> Vec<u8> {
            Vec::new()
        }
        fn restore(&mut self, _data: &[u8]) -> Option<()> {
            Some(())
        }
        fn lobby_stopping(&mut self) {}
    }

    #[test]
    fn seat_warmer_prehosts_a_public_lobby_and_hands_it_over() {
        let (tunnel, tunnel_state) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(
                Arc::new(RecordingAccounts::default()) as Arc<dyn crate::accounts::Accounts>
            ),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        let settings = SeatWarmerSettings {
            mode: 0,
            track: Some(7),
            difficulty: 1,
            grace: Duration::from_secs(5),
        };
        assert!(lobby.ensure_seat_warmer(settings));
        assert_eq!(lobby.gatherings.len(), 1);
        let (id, seat) = {
            let (&id, gathering) = lobby.gatherings.iter().next().unwrap();
            (
                id,
                (
                    gathering.owner,
                    gathering.host,
                    gathering.participants.clone(),
                ),
            )
        };
        assert_eq!(seat, (seat.0, seat.1, vec![seat.0]));
        assert_eq!(lobby.gatherings[&id].kind, "ATVGameSession");
        assert_eq!(lobby.gatherings[&id].is_public(), Some(true));
        assert_eq!(lobby.gatherings[&id].mode(), Some(0));
        assert_eq!(lobby.gatherings[&id].description, "ARMSTRONG");
        assert!(lobby.is_seat_warmer(seat.0));
        assert!(lobby.is_standin(seat.0));
        assert_eq!(lobby.public_lobbies().len(), 1);
        assert!(lobby.public_lobbies()[0].players[0].standin);

        // A real guest joins; no guest stand-ins are topped up into the
        // pre-hosted lobby, and a second real guest is refused.
        assert_eq!(lobby.join(1001, id, "").unwrap(), ());
        assert_eq!(lobby.gatherings[&id].participants, [seat.0, 1001]);
        let urls = lobby.stations_for(1001, seat.0).expect("seat warmer URL");
        assert!(urls[0].contains("192.0.2.30") && urls[0].contains("port=31200"));
        assert_eq!(lobby.join(1002, id, ""), Err(ERROR_SESSION_FULL));

        // The guest leaves before the handoff: the fake host's session is
        // forgotten, the lobby stays pre-hosted for the next guest.
        assert!(lobby.leave(1001, id));
        assert_eq!(lobby.gatherings[&id].participants, [seat.0]);

        // A new guest joins and stays; once the tunnel reports the seat
        // warmer ready, the lobby is removed, its guest is told it is gone,
        // and the fake host's identity is retired rather than reused in the
        // guest's next lobby.
        assert_eq!(lobby.join(1003, id, "").unwrap(), ());
        tunnel_state.lock().unwrap().ready = Some(seat.0);
        lobby.tick_seat_warmer();
        assert!(!lobby.gatherings.contains_key(&id));
        assert!(!lobby.seat_warmers.contains_key(&0));
        assert!(!lobby.is_seat_warmer(seat.0));
        assert!(!lobby.is_standin(seat.0), "not reused in the guest lobby");
        assert!(lobby.standins.is_empty());
        assert!(!lobby.names.contains_key(&seat.0));
        assert!(!lobby.stations.contains_key(&seat.0));
        assert!(lobby.take_notices().iter().any(|notice| {
            notice.to == 1003 && notice.kind == NOTIFY_GONE && notice.source == seat.0
        }));
        let retired = tunnel_state.lock().unwrap().retired.clone();
        assert!(retired.contains(&seat.0));
        assert!(
            !tunnel_state.lock().unwrap().peers.contains(&seat.0),
            "the retired seat warmer is not re-enabled"
        );
        // No fresh seat-warmer lobby is armed while waiting for the guest.
        lobby.tick_seat_warmer();
        assert!(lobby.seat_warmers.is_empty());
        assert!(lobby.public_lobbies().is_empty());

        // The guest creates its own public lobby: two fresh AI stand-ins
        // join immediately (no 12 s top-up delay), not the former host.
        let register = gathering(0, 0, 1, &[]).write(Writer::default()).0;
        let answer = lobby.call(1003, 1, &register).unwrap().unwrap();
        let new_id = u32::from_le_bytes(answer[..4].try_into().unwrap());
        // The host joins its own new lobby right after registering it.
        lobby.join(1003, new_id, "").unwrap();
        let participants = lobby.gatherings[&new_id].participants.clone();
        assert_eq!(participants.len(), 3);
        assert_eq!(participants[0], 1003, "guest host first");
        let (first, second) = (participants[1], participants[2]);
        assert!(lobby.is_standin(first) && lobby.is_standin(second));
        assert_ne!(first, seat.0);
        assert_ne!(second, seat.0);
        assert_eq!(lobby.names[&first], "SMITH");
        assert_eq!(lobby.names[&second], "KNOWLER");
        assert!(lobby.standin_due.is_empty(), "no delayed top-up needed");
        // The stand-ins leave as real players fill the lobby (one goes when
        // a second real player joins, the other at the third), and remain in
        // the stand-in pool for another lobby.
        for real in [1004, 1005] {
            lobby.register_stations(real, vec![format!("prudp:/address=10.0.0.{real};port=1")]);
        }
        lobby.join(1004, new_id, "").unwrap();
        assert_eq!(lobby.gatherings[&new_id].participants, [1003, first, 1004]);
        lobby.join(1005, new_id, "").unwrap();
        assert_eq!(lobby.gatherings[&new_id].participants, [1003, 1004, 1005]);
        assert!(
            lobby.standins.iter().any(|standin| standin.pid == first)
                && lobby.standins.iter().any(|standin| standin.pid == second),
            "the fresh stand-ins stay in the pool"
        );
        // The real public lobby keeps a fresh seat-warmer lobby from arming.
        lobby.tick_seat_warmer();
        assert!(lobby.seat_warmers.is_empty());
        // Once the guest's lobby closes, the next seat-warmer is armed.
        lobby.close_lobby(new_id);
        lobby.tick_seat_warmer();
        let next = lobby.seat_warmers[&0];
        assert_ne!(next.pid, seat.0);
        assert_ne!(next.gathering, new_id);
        assert_eq!(lobby.public_lobbies().len(), 1);
        assert_eq!(lobby.public_lobbies()[0].id, next.gathering);
        let configs = tunnel_state.lock().unwrap().configs.clone();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1].0, next.pid);
        assert_eq!(configs[1].1.track, 7);
    }

    #[test]
    fn seat_warmer_rearms_after_the_rejoin_window_or_a_private_lobby() {
        // Wait window: no guest lobby appears, so the next seat warmer arms
        // once the window expires (not before).
        let (tunnel, tunnel_state) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(
                Arc::new(RecordingAccounts::default()) as Arc<dyn crate::accounts::Accounts>
            ),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        let settings = SeatWarmerSettings {
            mode: 0,
            track: Some(7),
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        assert!(lobby.ensure_seat_warmer(settings));
        let seat = lobby.seat_warmers[&0];
        let id = seat.gathering;
        lobby.join(1003, id, "").unwrap();
        tunnel_state.lock().unwrap().ready = Some(seat.pid);
        lobby.tick_seat_warmer();
        assert!(lobby.seat_warmer_rejoin.contains_key(&0));
        assert!(lobby.seat_warmers.is_empty());
        lobby.tick_seat_warmer();
        assert!(
            lobby.seat_warmers.is_empty(),
            "no fresh seat warmer while waiting for the guest's lobby"
        );
        lobby.seat_warmer_rejoin.get_mut(&0).unwrap().until = Instant::now();
        lobby.tick_seat_warmer();
        assert!(!lobby.seat_warmer_rejoin.contains_key(&0));
        let next = lobby.seat_warmers[&0];
        assert_ne!(next.pid, seat.pid);
        assert_eq!(next.config.track, 7);

        // A guest who creates a private lobby instead releases the wait at
        // once, so a fresh public seat-warmer lobby opens (private lobbies
        // are not public lobbies).
        let (tunnel, tunnel_state) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(
                Arc::new(RecordingAccounts::default()) as Arc<dyn crate::accounts::Accounts>
            ),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        assert!(lobby.ensure_seat_warmer(settings));
        let seat = lobby.seat_warmers[&0];
        let id = seat.gathering;
        lobby.join(1003, id, "").unwrap();
        tunnel_state.lock().unwrap().ready = Some(seat.pid);
        lobby.tick_seat_warmer();
        let register = gathering(0, 0, 2, &[]).write(Writer::default()).0;
        let answer = lobby.call(1003, 1, &register).unwrap().unwrap();
        let private_id = u32::from_le_bytes(answer[..4].try_into().unwrap());
        assert_eq!(lobby.gatherings[&private_id].is_public(), Some(false));
        assert!(!lobby.seat_warmer_rejoin.contains_key(&0));
        lobby.tick_seat_warmer();
        let next = lobby.seat_warmers[&0];
        assert_ne!(next.pid, seat.pid);
        assert_eq!(lobby.public_lobbies().len(), 1);
        assert_eq!(lobby.public_lobbies()[0].id, next.gathering);
    }

    #[test]
    fn ensure_seat_warmer_leaves_a_real_public_lobby_alone() {
        let (tunnel, _) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(
                Arc::new(RecordingAccounts::default()) as Arc<dyn crate::accounts::Accounts>
            ),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        let mut real = gathering(99, 0, 1, &[1000]);
        real.id = 99;
        real.owner = 1000;
        real.host = 1000;
        lobby.gatherings.insert(99, real);
        let settings = SeatWarmerSettings {
            mode: 0,
            track: Some(7),
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        assert!(lobby.ensure_seat_warmer(settings));
        assert!(lobby.seat_warmers.is_empty());
        lobby.tick_seat_warmer();
        assert!(lobby.seat_warmers.is_empty());
        lobby.gatherings.remove(&99);
        lobby.tick_seat_warmer();
        assert!(lobby.seat_warmers.contains_key(&0));
    }

    #[test]
    fn seat_warmer_prefers_tracks_without_road_data() {
        let accounts = Arc::new(RecordingAccounts::default());
        accounts.1.lock().unwrap().extend([0, 2, 4, 7, 9, 12]);
        let (tunnel, _tunnel_state) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        let settings = SeatWarmerSettings {
            mode: 0,
            track: None,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        assert!(lobby.ensure_seat_warmer(settings));
        let first = lobby.seat_warmers[&0];
        assert_eq!(first.config.track, 1, "first race track without data");
        // Once track 1 gets road data while the pre-hosted lobby is idle, the
        // next tick rotates the seat warmer to the next track without data.
        accounts.1.lock().unwrap().insert(1);
        lobby.tick_seat_warmer();
        let second = lobby.seat_warmers[&0];
        assert_eq!(second.config.track, 3);
        assert_ne!(second.pid, first.pid);
        assert!(!lobby.gatherings.contains_key(&first.gathering));
        // Closing that lobby re-arms on tick with the same track (still no data).
        let id = second.gathering;
        lobby.close_lobby(id);
        assert!(lobby.seat_warmers.is_empty());
        lobby.tick_seat_warmer();
        let third = lobby.seat_warmers[&0];
        assert_eq!(third.config.track, 3);
        assert_eq!(lobby.public_lobbies().len(), 1);
        // Once every race track has equal data, the first track is the
        // deterministic choice.
        accounts.1.lock().unwrap().extend(0..=10);
        let mut fallback = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(RecordingTunnel::new().0)),
            ..Default::default()
        };
        assert!(fallback.ensure_seat_warmer(settings));
        assert_eq!(fallback.seat_warmers[&0].config.track, 0);
        // Survival keeps to survival tracks and prefers those without data.
        accounts.1.lock().unwrap().extend([11, 12, 13]);
        let survival = SeatWarmerSettings {
            mode: 7,
            track: None,
            grace: Duration::from_secs(4),
            ..settings
        };
        let mut lobby = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(RecordingTunnel::new().0)),
            ..Default::default()
        };
        assert!(lobby.ensure_seat_warmer(survival));
        assert_eq!(lobby.seat_warmers[&7].config.track, 14);
        accounts.1.lock().unwrap().insert(14);
        lobby.close_lobby(lobby.seat_warmers[&7].gathering);
        lobby.tick_seat_warmer();
        assert_eq!(lobby.seat_warmers[&7].config.track, 11, "fallback track");
    }

    #[test]
    fn a_seat_warmer_rotates_its_track_on_the_fly_when_its_map_has_data() {
        let accounts = Arc::new(RecordingAccounts::default());
        accounts.1.lock().unwrap().extend([0, 2, 4, 7, 9, 12]);
        let (tunnel, tunnel_state) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        let settings = SeatWarmerSettings {
            mode: 0,
            track: None,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        assert!(lobby.ensure_seat_warmer(settings));
        let first = lobby.seat_warmers[&0];
        assert_eq!(first.config.track, 1);
        // While the pre-hosted lobby is idle, a folded race adds road data for
        // its track: the next check retires it and arms another track.
        accounts.1.lock().unwrap().insert(1);
        lobby.rotate_idle_seat_warmer(0);
        assert!(
            !lobby.gatherings.contains_key(&first.gathering),
            "old idle lobby removed"
        );
        lobby.tick_seat_warmer();
        assert_eq!(lobby.seat_warmers[&0].config.track, 3);
        assert_ne!(lobby.seat_warmers[&0].pid, first.pid);
        assert!(tunnel_state.lock().unwrap().retired.contains(&first.pid));

        // A real guest in the lobby stops rotation even if its map gets data.
        let second = lobby.seat_warmers[&0];
        lobby
            .gatherings
            .get_mut(&second.gathering)
            .unwrap()
            .participants
            .push(1003);
        accounts.1.lock().unwrap().insert(3);
        lobby.rotate_idle_seat_warmer(0);
        assert!(
            lobby.gatherings.contains_key(&second.gathering),
            "lobby with a real guest is not rotated"
        );

        // A fixed track from the environment never rotates automatically.
        let mut fixed = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(RecordingTunnel::new().0)),
            ..Default::default()
        };
        let fixed_settings = SeatWarmerSettings {
            track: Some(5),
            ..settings
        };
        assert!(fixed.ensure_seat_warmer(fixed_settings));
        let chosen = fixed.seat_warmers[&0];
        assert_eq!(chosen.config.track, 5);
        accounts.1.lock().unwrap().insert(5);
        fixed.rotate_idle_seat_warmer(0);
        assert!(fixed.gatherings.contains_key(&chosen.gathering));
    }

    #[test]
    fn seat_warmer_runs_for_each_race_type() {
        let accounts = Arc::new(RecordingAccounts::default());
        accounts.1.lock().unwrap().extend([0, 2, 4, 7, 9, 12]);
        let mut lobby = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(RecordingTunnel::new().0)),
            ..Default::default()
        };
        for mode in [0u8, 3, 7] {
            assert!(lobby.ensure_seat_warmer(SeatWarmerSettings {
                mode,
                track: None,
                difficulty: 1,
                grace: Duration::from_secs(4),
            }));
        }
        assert_eq!(lobby.seat_warmers.len(), 3);
        assert_eq!(lobby.public_lobbies().len(), 3);
        assert_eq!(lobby.seat_warmers[&0].config.track, 1);
        assert_eq!(
            lobby.seat_warmers[&3].config.track, 3,
            "elimination does not reuse the race lobby's track"
        );
        assert_eq!(lobby.seat_warmers[&7].config.track, 11);
        let modes: Vec<_> = lobby.public_lobbies().iter().map(|l| l.mode).collect();
        assert_eq!(modes, [Some("race"), Some("elimination"), Some("survival")]);
        // A real public race lobby keeps that mode's seat warmer from
        // re-arming while the other modes keep theirs.
        let race_pid = lobby.seat_warmers[&0].pid;
        let race_lobby = lobby.seat_warmers[&0].gathering;
        lobby.close_lobby(race_lobby);
        lobby.gatherings.insert(99, gathering(99, 0, 1, &[1000]));
        lobby.tick_seat_warmer();
        assert!(!lobby.seat_warmers.contains_key(&0));
        assert!(lobby.seat_warmers.contains_key(&3));
        assert!(lobby.seat_warmers.contains_key(&7));
        // Once the real race lobby is gone, the race seat warmer returns.
        lobby.gatherings.remove(&99);
        lobby.tick_seat_warmer();
        assert!(lobby.seat_warmers.contains_key(&0));
        assert_ne!(lobby.seat_warmers[&0].pid, race_pid);
    }

    #[test]
    fn a_seat_warmer_state_survives_save_and_restore() {
        let mut lobby = Matchmaking {
            accounts: Some(
                Arc::new(RecordingAccounts::default()) as Arc<dyn crate::accounts::Accounts>
            ),
            race_tunnel: Some(Box::new(RecordingTunnel::new().0)),
            ..Default::default()
        };
        let settings = SeatWarmerSettings {
            mode: 3,
            track: Some(2),
            difficulty: 2,
            grace: Duration::from_secs(4),
        };
        let config = SeatWarmerConfig {
            mode: 3,
            track: 2,
            difficulty: 2,
            grace: Duration::from_secs(4),
        };
        assert!(lobby.ensure_seat_warmer(settings));
        assert!(lobby.ensure_seat_warmer(SeatWarmerSettings {
            mode: 7,
            track: Some(12),
            difficulty: 1,
            grace: Duration::from_secs(4),
        }));
        let saved = lobby.save();
        let mut restored = Matchmaking {
            race_tunnel: Some(Box::new(RecordingTunnel::new().0)),
            ..Default::default()
        };
        restored.restore(&saved).unwrap();
        assert_eq!(restored.seat_warmers.len(), 2);
        let seat = restored.seat_warmers[&3];
        assert_eq!(seat.config, config);
        assert!(restored.gatherings.contains_key(&seat.gathering));
        assert!(restored.is_seat_warmer(seat.pid));
        assert_eq!(restored.seat_warmers[&7].config.track, 12);
        assert_eq!(restored.standins.len(), 2);
        // Starting the restored server again keeps those lobbies rather
        // than creating duplicates.
        restored.accounts = lobby.accounts.clone();
        assert!(restored.ensure_seat_warmer(settings));
        assert_eq!(restored.gatherings.len(), 2);
        assert_eq!(restored.seat_warmers[&3].pid, seat.pid);
    }

    #[test]
    fn a_launch_records_the_match_and_its_end() {
        let mut lobby = Matchmaking::default();
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        let accounts = Arc::new(RecordingAccounts::default());
        lobby.accounts = Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>);
        let launch = Writer::default().u32(1).0;
        assert_eq!(lobby.call(1000, 26, &launch), Some(Ok(vec![1])));
        lobby.remove(1);
        assert_eq!(
            *accounts.0.lock().unwrap(),
            [
                "start 1 1000 Some(0) Some(1) [1000, 1001]".to_string(),
                format!("end {} none", Uuid::from_u128(7))
            ]
        );
    }

    #[test]
    fn a_lobby_never_launched_gets_its_match_when_a_second_player_joins() {
        // A game that took over a lobby whose host left: it created a new
        // one and invited the other player, but never called LaunchSession.
        let mut lobby = Matchmaking::default();
        lobby.gatherings.insert(1, gathering(1, 0, 2, &[1000]));
        let accounts = Arc::new(RecordingAccounts::default());
        lobby.accounts = Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>);
        assert_eq!(lobby.join(1001, 1, ""), Ok(()));
        assert_eq!(
            *accounts.0.lock().unwrap(),
            ["start 1 1000 Some(0) Some(2) [1000, 1001]".to_string()]
        );
    }

    #[test]
    fn a_launched_lobby_keeps_its_one_match_when_players_join() {
        let mut lobby = Matchmaking::default();
        lobby.gatherings.insert(1, gathering(1, 0, 2, &[1000]));
        let accounts = Arc::new(RecordingAccounts::default());
        lobby.accounts = Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>);
        let launch = Writer::default().u32(1).0;
        assert_eq!(lobby.call(1000, 26, &launch), Some(Ok(vec![1])));
        assert_eq!(lobby.join(1001, 1, ""), Ok(()));
        let log = accounts.0.lock().unwrap();
        assert_eq!(
            log.iter().filter(|line| line.starts_with("start")).count(),
            1
        );
    }

    #[test]
    fn players_are_counted_by_mode_and_visibility() {
        let mut lobby = Matchmaking::default();
        // Race, race, elimination, survival, and one event nobody knows yet.
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.gatherings.insert(2, gathering(2, 0, 2, &[1002]));
        lobby.gatherings.insert(3, gathering(3, 3, 1, &[1003]));
        lobby
            .gatherings
            .insert(4, gathering(4, 7, 2, &[1004, 1005]));
        lobby.gatherings.insert(5, gathering(5, 99, 1, &[1006]));

        assert_eq!(
            lobby.mode_players(),
            [
                ModeCounts {
                    public: 2,
                    private: 1
                },
                ModeCounts {
                    public: 1,
                    private: 0
                },
                ModeCounts {
                    public: 0,
                    private: 2
                }
            ]
        );
    }

    #[test]
    fn a_move_updates_the_address_others_are_given() {
        let mut lobby = Matchmaking::default();
        let own = "prudp:/address=10.0.0.5;port=9103;sid=15".to_string();
        let seen = "prudp:/address=203.0.113.1;port=9103;sid=15;type=3".to_string();
        lobby.register_stations(1000, vec![own.clone(), seen]);
        let old = "203.0.113.1:9103".parse().unwrap();
        lobby.moved(1000, old, "198.51.100.4:5000".parse().unwrap());
        let moved = "prudp:/address=198.51.100.4;port=5000;sid=15;type=3".to_string();
        assert_eq!(lobby.stations[&1000], [own, moved]);
    }

    #[test]
    fn a_block_stops_friends_and_invitations_only() {
        let register = crate::prudp::hex(REGISTER);
        let mut lobby = Matchmaking::default();
        for pid in [1000, 1001] {
            lobby.register_stations(pid, Vec::new());
            lobby.set_name(pid, format!("player {pid}"));
        }
        let id = lobby.call(1000, 1, &register).unwrap().unwrap();
        let invite = Writer::default().bytes(&id).u32(1).u32(1001).string("hi");
        lobby.call(1000, 5, &invite.0).unwrap().unwrap();
        let nobody = Writer::default().u32(0).0;

        lobby.set_block(1001, 1000, true);
        assert_eq!(lobby.friends_of(1000, 1), nobody);
        assert_eq!(lobby.friends_of(1001, 1), nobody);
        assert_eq!(lobby.call(1001, 10, &[]).unwrap().unwrap(), nobody);
        assert_eq!(lobby.call(1000, 5, &invite.0), Some(Ok(vec![0])));
        assert_eq!(lobby.call(1001, 10, &[]).unwrap().unwrap(), nobody);
        assert!(lobby.hidden_by(1000, 1001) && !lobby.hidden_by(1001, 1000));
        let join = Writer::default().bytes(&id).string("");
        // Public lobbies are not affected.
        assert_eq!(lobby.call(1001, 11, &join.0), Some(Ok(vec![1])));

        // Only the player who blocked can lift it.
        lobby.set_block(1000, 1001, false);
        assert_eq!(lobby.friends_of(1000, 1), nobody);
        lobby.set_block(1001, 1000, false);
        assert_ne!(lobby.friends_of(1000, 1), nobody);
        assert_ne!(lobby.friends_of(1001, 1), nobody);
    }

    #[test]
    fn an_invitation_reaches_its_guest_until_answered() {
        let register = crate::prudp::hex(REGISTER);
        let mut lobby = Matchmaking::default();
        lobby.register_stations(1001, Vec::new());
        let id = lobby.call(1000, 1, &register).unwrap().unwrap();

        let invite = Writer::default().bytes(&id).u32(1).u32(1001).string("hi");
        assert_eq!(lobby.call(1002, 5, &invite.0).unwrap().unwrap(), [0]);
        assert_eq!(lobby.call(1000, 5, &invite.0).unwrap().unwrap(), [1]);

        let received = lobby.call(1001, 10, &[]).unwrap().unwrap();
        let expected = Writer::default().u32(1).bytes(&id).u32(1001).string("hi");
        assert_eq!(received, expected.0);

        lobby.set_name(1001, "Guest".into());
        let friends = lobby.friends_of(1000, 2);
        let expected = Writer::default().u32(1).u32(1001).string("Guest");
        assert_eq!(friends, expected.u8(2).u32(0).string("Online").0);

        assert!(lobby.accept_friend(1000, 1001));
        assert_eq!(lobby.friends_of(1000, 2), [0; 4]);
        assert_eq!(lobby.friends_of(1000, 1)[..4], 1u32.to_le_bytes());

        assert_eq!(lobby.call(1001, 6, &id).unwrap().unwrap(), [1]);
        assert!(lobby.gatherings[&1].participants.contains(&1001));
        assert_eq!(lobby.call(1001, 10, &[]).unwrap().unwrap(), [0; 4]);
    }

    #[test]
    fn a_hosted_lobby_is_found_and_joined() {
        let register = crate::prudp::hex(REGISTER);
        let mut lobby = Matchmaking::default();
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);

        let id = lobby.call(1000, 1, &register).unwrap().unwrap();
        assert_eq!(id, 1u32.to_le_bytes());
        assert_eq!(lobby.call(1000, 11, &id).unwrap().unwrap(), [1]);

        let find = Writer::default().string("ATVGameSession").u32(0).u32(20);
        let found = lobby.call(1001, 17, &find.0).unwrap().unwrap();
        let mut found = Reader(&found);
        assert_eq!(found.u32(), Some(1));
        let gathering = Gathering::read(&mut found).unwrap();
        assert_eq!((gathering.id, gathering.owner), (1, 1000));
        assert_eq!((gathering.min, gathering.max), (2, 8));
        // Writing it back gives what the game sent, apart from the IDs.
        let written = gathering.write(Writer::default()).0;
        assert_eq!(written.len(), register.len());

        lobby.call(1001, 11, &id).unwrap().unwrap();
        let urls = lobby.call(1001, 16, &id).unwrap().unwrap();
        let mut urls = Reader(&urls);
        assert_eq!(urls.u32(), Some(2));
        assert!(urls.string().unwrap().ends_with("PID=1000;RVCID=1000"));
        assert!(urls.string().unwrap().ends_with("PID=1001;RVCID=1001"));

        let pairs = lobby
            .probe(1001, &["prudp:/address=10.0.0.1;port=1;sid=15".into()])
            .unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, 1000);
        assert!(pairs[0]
            .1
            .starts_with("prudp:/address=10.0.0.2;port=2;PID=1001"));

        let notices = lobby.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!((notices[0].to, notices[0].kind), (1000, NOTIFY_JOIN));

        lobby.player_gone(1000);
        assert_eq!(lobby.call(1001, 11, &id), Some(Err(ERROR_INVALID_GID)));
        assert_eq!(lobby.call(1001, 1, &[1, 2]), None);
    }

    #[test]
    fn private_lobbies_stay_out_of_public_search_but_can_be_joined_by_id() {
        let mut lobby = Matchmaking::default();
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.gatherings.insert(2, gathering(2, 0, 2, &[1000]));
        lobby.last_id = 2;

        let by_type = Writer::default().string("ATVGameSession").u32(0).u32(20);
        let found = lobby.call(1001, 17, &by_type.0).unwrap().unwrap();
        let ids: Vec<u32> = read_gatherings(&found)
            .unwrap()
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, [1]);

        let by_description = Writer::default().string("test").u32(0).u32(20);
        let found = lobby.call(1001, 18, &by_description.0).unwrap().unwrap();
        let ids: Vec<u32> = read_gatherings(&found)
            .unwrap()
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, [1]);

        // The private room is still reachable by its single ID and joinable.
        let single = lobby.call(1001, 21, &2u32.to_le_bytes()).unwrap().unwrap();
        let mut r = Reader(&single);
        assert_eq!(r.u8(), Some(1));
        assert_eq!(Gathering::read(&mut r).unwrap().id, 2);
        let join = Writer::default().u32(2).string("").0;
        assert_eq!(lobby.call(1001, 11, &join), Some(Ok(vec![1])));
        assert!(lobby.gatherings[&2].participants.contains(&1001));
    }

    #[test]
    fn a_probe_combines_tunnel_targets_and_direct_station_targets() {
        use std::net::{Ipv4Addr, SocketAddr};
        let tunnel_ip = Ipv4Addr::LOCALHOST;
        let mut tunnel = crate::racetunnel::RaceTunnel::new(tunnel_ip, 41750);
        let mut lobby = Matchmaking::default();
        lobby.set_standin_peers(&[(1024, "Stand-in".into())]);
        let host_url = "prudp:/address=10.254.1.5;port=9103;sid=15";
        let caller_url = "prudp:/address=192.0.2.77;port=9103;sid=15";
        lobby.register_stations(1000, vec![host_url.into()]);
        lobby.register_stations(1002, vec![caller_url.into()]);
        lobby.register_stations(
            1024,
            vec!["prudp:/address=192.0.2.88;port=9103;sid=15".into()],
        );
        tunnel.set_player(1002, SocketAddr::from(([127, 0, 0, 1], 40000)));
        tunnel.set_player(1000, SocketAddr::from(([127, 0, 0, 1], 40001)));
        tunnel.enable_fake_station(1024, "Stand-in");
        let port = tunnel.port(1002, 1024).unwrap();
        lobby.race_tunnel = Some(Box::new(tunnel));

        let targets = vec![
            format!("prudp:/address={tunnel_ip};port={port};sid=15"),
            host_url.into(),
        ];
        let pairs = lobby.probe(1002, &targets).unwrap();
        let by_pid: HashMap<u32, String> = pairs.into_iter().collect();
        assert_eq!(by_pid.len(), 2, "both target stations must be asked");
        assert!(by_pid.contains_key(&1024));
        assert!(by_pid.contains_key(&1000));
        assert!(by_pid[&1000].starts_with("prudp:/address=192.0.2.77;port=9103;sid=15"));
    }

    #[test]
    fn a_peer_public_lobby_is_only_topped_up_when_it_holds_an_allowlisted_player() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin_peers(&[(1024, "ARMSTRONG".into())]);
        let gid = crate::peer::synthetic_gid(0, 5);
        let host = crate::peer::PEER_PID_BASE + 7;
        lobby.register_stations(host, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        let mut gathering = gathering(gid, 0, 1, &[host]);
        gathering.owner = host;
        gathering.host = host;
        lobby.gatherings.insert(gid, gathering);

        lobby.refresh_standin(gid);
        assert_eq!(lobby.gatherings[&gid].participants, [host]);

        lobby.allowed_peer_lobbies.insert(gid);
        lobby.refresh_standin(gid);
        assert_eq!(lobby.gatherings[&gid].participants, [host, 1024]);
    }

    #[test]
    fn a_standins_shadow_registers_its_own_tunnel_port_without_a_pid() {
        use std::net::Ipv4Addr;
        let mut tunnel = crate::racetunnel::RaceTunnel::new(Ipv4Addr::LOCALHOST, 41700);
        tunnel.enable_fake_station(1024, "ARMSTRONG");
        let mut lobby = Matchmaking {
            race_tunnel: Some(Box::new(tunnel)),
            ..Matchmaking::default()
        };
        lobby.set_standin_peers(&[(1024, "ARMSTRONG".into())]);
        let host_url = "prudp:/address=10.0.0.1;port=1".to_string();
        let remote = crate::peer::PEER_PID_BASE + 7;
        lobby.register_stations(1000, vec![host_url.clone()]);
        lobby.register_stations(remote, vec![host_url.clone()]);

        // Our lobby mirrored to a peer, and a peer's own lobby.
        for (gid, host) in [(1, 1000), (crate::peer::synthetic_gid(0, 5), remote)] {
            let mut gathering = gathering(gid, 0, 1, &[host, 1024]);
            gathering.host = host;
            let player = lobby.local_player(1024, &gathering).unwrap();
            assert!(player.standin);
            let [url] = &player.urls[..] else {
                panic!("one address: {:?}", player.urls);
            };
            assert!(
                url.starts_with("prudp:/address=127.0.0.1;port=417"),
                "{url}"
            );
            assert!(!url.contains("PID="), "{url}");
        }
    }

    #[test]
    fn our_games_and_a_peers_are_only_given_each_other_through_the_tunnel() {
        use std::net::Ipv4Addr;
        let tunnel = crate::racetunnel::RaceTunnel::new(Ipv4Addr::LOCALHOST, 41900);
        let (events, events_in) = std::sync::mpsc::channel();
        let (intents, intents_in) = std::sync::mpsc::channel();
        let mut lobby = Matchmaking {
            race_tunnel: Some(Box::new(tunnel)),
            ..Matchmaking::default()
        };
        lobby.set_peering(crate::peer::Handle {
            intents,
            events: events_in,
            stats: Default::default(),
        });
        let remote = crate::peer::PEER_PID_BASE + 3;
        let remote_url = "prudp:/address=10.9.9.9;port=9103;sid=15".to_string();
        lobby.set_name(1000, "Ann".into());
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=9103".into()]);
        lobby.signed_in_from(1000, "127.0.0.1:5000".parse().unwrap());

        // The peers are told our player is at the tunnel.
        let Ok(crate::peer::Intent::Present(player)) = intents_in.try_recv() else {
            panic!("no shadow asked for");
        };
        let [entry] = &player.urls[..] else {
            panic!("one address: {:?}", player.urls);
        };
        assert!(
            entry.starts_with("prudp:/address=127.0.0.1;port=419"),
            "{entry}"
        );

        // And our player is told a peer's is there too.
        let gid = crate::peer::synthetic_gid(0, 5);
        let mut hosted = gathering(gid, 0, 1, &[1000]);
        hosted.owner = remote;
        hosted.host = remote;
        lobby.gatherings.insert(gid, hosted);
        lobby.sync_remote_participants(
            gid,
            0,
            &[crate::peer::RemoteParticipant {
                pid: remote,
                urls: vec![remote_url.clone()],
            }],
        );
        let given = lobby.stations_for(1000, remote).unwrap().remove(0);
        assert!(
            given.starts_with("prudp:/address=127.0.0.1;port=419"),
            "{given}"
        );

        // A probe asked of their player goes to their own address there.
        let asked = lobby.probe(1000, std::slice::from_ref(&given)).unwrap();
        assert!(asked.is_empty(), "{asked:?}");
        let targets = std::iter::from_fn(|| intents_in.try_recv().ok())
            .find_map(|intent| match intent {
                crate::peer::Intent::Probe { targets, .. } => Some(targets),
                _ => None,
            })
            .expect("passed to the peer");
        assert_eq!(targets, std::slice::from_ref(&remote_url));

        // And theirs of our player names the tunnel port.
        events
            .send(crate::peer::Event::Probe {
                pid: 1000,
                url: remote_url,
            })
            .unwrap();
        lobby.apply_peer_events();
        assert_eq!(lobby.take_probes(), [(1000, given)]);
    }

    #[test]
    fn a_public_lobby_accepts_the_early_launch_call() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);

        // The game calls this as soon as a public lobby exists, before anyone
        // has joined; it is registration, so it is answered and the lobby stays.
        let launched = lobby.call(1000, 26, &Writer::default().u32(1).0).unwrap();
        assert_eq!(launched, Ok(vec![1]));
        assert!(!lobby.gatherings[&1].participants.contains(&STANDIN_PID));
    }

    #[test]
    fn a_public_lobby_of_two_keeps_the_standin_through_the_launch() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);

        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID, 1001]);
        assert_eq!(lobby.stations[&STANDIN_PID], lobby.stations[&1000]);
        let urls = lobby
            .call(1001, 16, &Writer::default().u32(1).0)
            .unwrap()
            .unwrap();
        let mut urls = Reader(&urls);
        let count = urls.u32().unwrap();
        let seen: Vec<String> = (0..count).filter_map(|_| urls.string()).collect();
        assert_eq!(count, 3);
        assert!(seen
            .iter()
            .any(|url| url.ends_with(&format!("PID={STANDIN_PID};RVCID={STANDIN_PID}"))));
        let notices = lobby.take_notices();
        assert_eq!(notices.len(), 2);
        assert!(notices
            .iter()
            .all(|notice| notice.kind == NOTIFY_JOIN && notice.source == STANDIN_PID));

        // The launch starts the match with the two real players, but the
        // stand-in stays so the game still counts three while starting.
        let launched = lobby.call(1000, 26, &Writer::default().u32(1).0).unwrap();
        assert_eq!(launched, Ok(vec![1]));
        assert!(lobby.gatherings[&1].participants.contains(&STANDIN_PID));
        let notices = lobby.take_notices();
        assert!(!notices
            .iter()
            .any(|notice| notice.kind == NOTIFY_LEAVE && notice.source == STANDIN_PID));
    }

    #[test]
    fn a_solo_host_gets_the_standin_too() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);

        // A solo host gets the stand-in right away (this mode has one),
        // so its public lobby can count toward the game's three. The
        // host is told it joined.
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID]);
        let notices = lobby.take_notices();
        assert!(notices.iter().any(|notice| notice.to == 1000
            && notice.kind == NOTIFY_JOIN
            && notice.source == STANDIN_PID));

        // A second real player takes the third slot; the stand-in stays.
        lobby.join(1001, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID, 1001]);
    }

    #[test]
    fn the_standin_pool_survives_a_save_and_restore() {
        // A restart keeps the lobby's stand-in participants, so the pool
        // has to know them as stand-ins: otherwise they count as real
        // players (no top-up, no removal, no pairing) and the tunnel's
        // restored stations are orphaned.
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(STANDIN_PID, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID]);

        let saved = lobby.save();
        let mut restored = Matchmaking::default();
        restored.restore(&saved).expect("restores");
        assert_eq!(restored.standins.len(), 1);
        assert_eq!(restored.standins[0].pid, STANDIN_PID);
        assert_eq!(restored.standins[0].name, "ARMSTRONG");
        assert!(restored.is_standin(STANDIN_PID));
        // A refresh keeps the same single stand-in, and it can be removed.
        restored.refresh_standin(1);
        assert_eq!(restored.gatherings[&1].participants, [1000, STANDIN_PID]);
        restored.remove_standin(1, false);
        assert_eq!(restored.gatherings[&1].participants, [1000]);
    }

    #[test]
    fn the_standin_topup_can_be_delayed() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby.standin_delay = Duration::from_secs(60);
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby
            .standin_due
            .insert(1, Instant::now() + lobby.standin_delay);

        // Not yet due: nobody is added.
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001]);

        // Due: the stand-in joins as the third participant.
        lobby.refresh_due_standins(Instant::now() + Duration::from_secs(61));
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID, 1001]);
    }

    #[test]
    fn standins_are_a_pool_shared_between_lobbies() {
        let mut lobby = Matchmaking::default();
        let peers: Vec<(u32, String)> = (0..5)
            .map(|i| (1024 + i, format!("Stand-in {}", i + 1)))
            .collect();
        lobby.set_standin_peers(&peers);
        for (pid, _) in &peers {
            lobby.register_stations(*pid, vec!["prudp:/address=10.0.0.9;port=9".into()]);
        }
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.4;port=4".into()]);
        let mut second = gathering(2, 0, 1, &[2000, 2001]);
        second.host = 2000;
        second.owner = 2000;
        lobby.gatherings.insert(2, second);
        lobby.register_stations(2000, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.register_stations(2001, vec!["prudp:/address=10.0.0.5;port=5".into()]);
        let mut third = gathering(3, 0, 1, &[3000, 3001]);
        third.host = 3000;
        third.owner = 3000;
        lobby.gatherings.insert(3, third);
        lobby.register_stations(3000, vec!["prudp:/address=10.0.0.3;port=3".into()]);
        lobby.register_stations(3001, vec!["prudp:/address=10.0.0.6;port=6".into()]);

        // One stand-in per lobby with two real players, taken from the
        // pool in order.
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1024, 1001]);
        lobby.refresh_standin(2);
        assert_eq!(lobby.gatherings[&2].participants, [2000, 1025, 2001]);
        // The third lobby gets only what is left of the pool.
        lobby.refresh_standin(3);
        assert_eq!(lobby.gatherings[&3].participants, [3000, 1026, 3001]);

        // A third real player joining lobby 1 frees its stand-in back
        // to the pool.
        lobby.register_stations(1002, vec!["prudp:/address=10.0.0.7;port=7".into()]);
        lobby.join(1002, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001, 1002]);
        assert!(!lobby.stations.contains_key(&1024));
    }

    #[test]
    fn standins_leave_as_players_join_and_return_when_they_leave() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin_peers(&[(1024, String::new()), (1025, String::new())]);
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.register_stations(1002, vec!["prudp:/address=10.0.0.3;port=3".into()]);

        // Host alone: both stand-ins join to reach the three the game
        // wants, so a solo host can start a public race.
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1024, 1025]);

        // A second real player joining leaves one stand-in as third.
        lobby.join(1001, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1024, 1001]);

        // When they leave, the second stand-in returns.
        lobby.leave(1001, 1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1025, 1024]);

        // Two real players again bring a stand-in back; a third real
        // player frees them both.
        lobby.join(1001, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1025, 1001]);
        lobby.join(1002, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001, 1002]);
        assert!(!lobby.stations.contains_key(&1024));
        assert!(!lobby.stations.contains_key(&1025));
    }

    #[test]
    fn a_joiner_is_not_told_that_a_stand_in_it_never_saw_has_left() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin_peers(&[(1024, String::new()), (1025, String::new())]);
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.refresh_standin(1);
        lobby.take_notices();

        // The second player's join displaces a stand-in: the host hears
        // of it, the joiner (whose game crashed on that notice, seen
        // 2026-12-16) does not.
        lobby.join(1001, 1, "").unwrap();
        let notices = lobby.take_notices();
        assert!(notices
            .iter()
            .any(|n| n.to == 1000 && n.kind == NOTIFY_LEAVE));
        assert!(!notices
            .iter()
            .any(|n| n.to == 1001 && n.kind == NOTIFY_LEAVE));
    }

    #[test]
    fn standins_are_allocated_lazily_up_to_the_cap() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin_pool(Some(2));
        let accounts = Arc::new(RecordingAccounts::default());
        lobby.accounts = Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>);
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.4;port=4".into()]);
        let mut second = gathering(2, 0, 1, &[2000, 2001]);
        second.host = 2000;
        second.owner = 2000;
        lobby.gatherings.insert(2, second);
        lobby.register_stations(2000, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.register_stations(2001, vec!["prudp:/address=10.0.0.5;port=5".into()]);
        let mut third = gathering(3, 0, 1, &[3000, 3001]);
        third.host = 3000;
        third.owner = 3000;
        lobby.gatherings.insert(3, third);
        lobby.register_stations(3000, vec!["prudp:/address=10.0.0.3;port=3".into()]);
        lobby.register_stations(3001, vec!["prudp:/address=10.0.0.6;port=6".into()]);

        // One allocated for each of the first two lobbies (the cap),
        // none for the third; names come from the AI driver table.
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants.len(), 3);
        lobby.refresh_standin(2);
        assert_eq!(lobby.gatherings[&2].participants.len(), 3);
        lobby.refresh_standin(3);
        assert_eq!(lobby.gatherings[&3].participants, [3000, 3001]);
        assert_eq!(lobby.standins.len(), 2);
        assert_eq!(lobby.standins[0].name, "ARMSTRONG");
        assert_eq!(lobby.standins[1].name, "SMITH");
        assert_eq!(
            *accounts.0.lock().unwrap(),
            ["Stand-in".to_string(), "Stand-in 2".to_string()]
        );
    }

    #[test]
    fn pool_standins_are_named_from_the_ai_driver_table() {
        // Stand-ins are always named from the AI driver table, one surname
        // per station, while their accounts keep the "Stand-in N" series.
        let mut lobby = Matchmaking::default();
        lobby.set_standin_pool(None);
        let accounts = Arc::new(RecordingAccounts::default());
        lobby.accounts = Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>);
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants.len(), 3);
        let names: Vec<&str> = lobby.standins.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["ARMSTRONG", "SMITH"]);
        assert_eq!(
            *accounts.0.lock().unwrap(),
            ["Stand-in".to_string(), "Stand-in 2".to_string()]
        );
    }

    #[test]
    fn an_unlimited_pool_allocates_as_needed() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin_pool(None);
        lobby.accounts =
            Some(Arc::new(RecordingAccounts::default()) as Arc<dyn crate::accounts::Accounts>);
        for id in 1..=3u32 {
            let host = 1000 * id;
            let mut game = gathering(id, 0, 1, &[host, host + 1]);
            game.host = host;
            game.owner = host;
            lobby.gatherings.insert(id, game);
            lobby.register_stations(host, vec![format!("prudp:/address=10.0.0.{id};port={id}")]);
            lobby.register_stations(
                host + 1,
                vec![format!("prudp:/address=10.0.1.{id};port={id}")],
            );
            lobby.refresh_standin(id);
            assert_eq!(lobby.gatherings[&id].participants.len(), 3);
        }
        assert_eq!(lobby.standins.len(), 3);
        assert_eq!(lobby.standins[0].name, "ARMSTRONG");
        assert_eq!(lobby.standins[2].name, "KNOWLER");
    }

    #[test]
    fn closing_a_lobby_frees_its_standins() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID, 1001]);

        // The operator closes it: the lobby goes, its stand-in is freed
        // for another room, and the players are returned for the caller
        // to end their connections.
        let closed = lobby.close_lobby(1).expect("the lobby was closed");
        assert_eq!(closed, [1000, STANDIN_PID, 1001]);
        assert!(!lobby.gatherings.contains_key(&1));
        assert!(!lobby.stations.contains_key(&STANDIN_PID));
        assert!(!lobby.names.contains_key(&STANDIN_PID));
        assert_eq!(lobby.close_lobby(1), None);
    }

    #[test]
    fn standins_wait_for_the_host_to_be_counted() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin_peers(&[(1024, String::new()), (1025, String::new())]);
        // As registered by the game: no participants yet.
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[]));
        lobby.refresh_standin(1);
        assert!(lobby.gatherings[&1].participants.is_empty());
        assert!(lobby.take_notices().is_empty());

        // Once the host is counted, both join and the host is told.
        lobby
            .gatherings
            .get_mut(&1)
            .unwrap()
            .participants
            .push(1000);
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1024, 1025]);
        assert!(lobby
            .take_notices()
            .iter()
            .any(|notice| notice.to == 1000 && notice.kind == NOTIFY_JOIN));

        // A second real player joining leaves one stand-in as third.
        lobby
            .gatherings
            .get_mut(&1)
            .unwrap()
            .participants
            .push(1001);
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1024, 1001]);
    }

    #[test]
    fn suffixed_names_stay_numbered() {
        assert_eq!(suffixed("Stand-in", 0), "Stand-in");
        assert_eq!(suffixed("Stand-in", 1), "Stand-in 2");
    }

    #[test]
    fn a_lobby_that_already_launched_gets_the_standin_back() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        // A previous launch left a match record, e.g. the first, failed attempt.
        lobby.matches.insert(1, Uuid::from_u128(1));

        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, STANDIN_PID, 1001]);
    }

    #[test]
    fn a_third_real_player_replaces_the_standin() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 1, &[1000, 1001]));
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.register_stations(1002, vec!["prudp:/address=10.0.0.3;port=3".into()]);

        lobby.refresh_standin(1);
        assert!(lobby.gatherings[&1].participants.contains(&STANDIN_PID));

        lobby.join(1002, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001, 1002]);
        assert!(!lobby.stations.contains_key(&STANDIN_PID));
    }

    #[test]
    fn a_private_lobby_gets_no_standin() {
        let mut lobby = Matchmaking::default();
        lobby.set_standin();
        lobby
            .gatherings
            .insert(1, gathering(1, 0, 2, &[1000, 1001]));

        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001]);
    }

    fn parse_friends(data: &[u8]) -> Vec<(u32, String, u8, u32, String)> {
        let mut r = Reader(data);
        let count = r.u32().expect("count");
        (0..count)
            .map(|_| {
                (
                    r.u32().expect("pid"),
                    r.string().expect("name"),
                    r.u8().expect("relationship"),
                    r.u32().expect("details"),
                    r.string().expect("status"),
                )
            })
            .collect()
    }

    fn invite_standin_call(lobby: &mut Matchmaking, from: u32, id: u32) -> Option<Vec<u8>> {
        let invite = Writer::default()
            .u32(id)
            .u32(1)
            .u32(VIRTUAL_STANDIN_PID)
            .string("hi")
            .0;
        lobby.call(from, 5, &invite).and_then(|result| result.ok())
    }

    fn invites_standin_lobby() -> (
        Matchmaking,
        Arc<RecordingAccounts>,
        Arc<std::sync::Mutex<RecordedTunnel>>,
    ) {
        let accounts = Arc::new(RecordingAccounts::default());
        let (tunnel, state) = RecordingTunnel::new();
        let mut lobby = Matchmaking {
            accounts: Some(Arc::clone(&accounts) as Arc<dyn crate::accounts::Accounts>),
            race_tunnel: Some(Box::new(tunnel)),
            ..Default::default()
        };
        lobby.set_standin_pool(Some(8));
        lobby.set_standin_invites(true);
        lobby.register_stations(1000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.set_name(1000, "HOST".into());
        lobby.register_stations(1001, vec!["prudp:/address=10.0.0.2;port=2".into()]);
        lobby.set_name(1001, "GUEST".into());
        lobby.gatherings.insert(1, gathering(1, 0, 2, &[1000]));
        (lobby, accounts, state)
    }

    #[test]
    fn the_virtual_standin_friend_is_listed_and_kept_when_removed() {
        let (mut lobby, _accounts, _state) = invites_standin_lobby();
        let listed = parse_friends(&lobby.friends_of(1000, 1));
        assert!(
            listed
                .iter()
                .any(|(pid, name, relationship, details, status)| {
                    *pid == VIRTUAL_STANDIN_PID
                        && name == VIRTUAL_STANDIN_NAME
                        && *relationship == 1
                        && *details == 0
                        && status == "Online"
                }),
            "stand-in friend entry in {listed:?}"
        );
        assert!(!parse_friends(&lobby.friends_of(1000, 2))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));
        assert!(lobby.accept_friend(1000, VIRTUAL_STANDIN_PID));

        // Removing the friend only dismisses its lobby stand-ins; the
        // virtual entry stays listed for every player.
        lobby.remove_virtual_friend(1000);
        assert!(parse_friends(&lobby.friends_of(1000, 1))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));
        assert!(parse_friends(&lobby.friends_of(1001, 1))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));

        // The feature stays off without the opt-in.
        lobby.set_standin_invites(false);
        assert!(!parse_friends(&lobby.friends_of(1000, 1))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));
    }

    #[test]
    fn fake_stations_are_never_listed_as_friends() {
        let (mut lobby, _accounts, _state) = invites_standin_lobby();
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        let listed = parse_friends(&lobby.friends_of(1000, 1));
        assert!(
            listed
                .iter()
                .all(|(pid, name, ..)| *pid != 6000 && name != "ARMSTRONG"),
            "fake station in friends list: {listed:?}"
        );
        assert!(parse_friends(&lobby.friends_of(1001, 1))
            .iter()
            .all(|(pid, name, ..)| *pid != 6000 && name != "ARMSTRONG"));
        assert!(parse_friends(&lobby.friends_of(1000, 2))
            .iter()
            .all(|(pid, name, ..)| *pid != 6000 && name != "ARMSTRONG"));
        assert!(!lobby.accept_friend(1000, 6000));
        assert!(lobby.friendships.is_empty());
    }

    #[test]
    fn standin_display_names_resolve_to_their_station_pids() {
        let (mut lobby, _accounts, _state) = invites_standin_lobby();
        assert_eq!(lobby.standin_pid_by_name("ARMSTRONG"), None);
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(lobby.standin_pid_by_name("ARMSTRONG"), Some(6000));
        assert_eq!(lobby.standin_pid_by_name("armstrong"), Some(6000));
        assert_eq!(lobby.standin_pid_by_name("SMITH"), Some(6001));
        assert_eq!(lobby.standin_pid_by_name("HOST"), None);
        assert_eq!(lobby.standin_pid_by_name("Stand-in"), None);
    }

    #[test]
    fn adding_a_lobby_standin_as_a_friend_ejects_that_exact_standin_only_for_the_host() {
        let (mut lobby, _accounts, _state) = invites_standin_lobby();
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(lobby.join(1001, 1, ""), Ok(()));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 6001, 1001]);
        lobby.take_notices();

        // The host can pick either stand-in by its published name and eject
        // just that one.
        let first = lobby.standin_pid_by_name("SMITH").unwrap();
        assert_eq!(first, 6001);
        assert!(!lobby.dismiss_standin(1001, first));
        assert!(lobby.gatherings[&1].participants.contains(&6001));
        assert!(lobby.dismiss_standin(1000, first));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 1001]);
        assert!(lobby.stations.contains_key(&6000));
        assert!(!lobby.stations.contains_key(&6001));
        assert!(lobby.take_notices().iter().any(|notice| notice.to == 1000
            && notice.kind == NOTIFY_LEAVE
            && notice.source == 6001));

        // The other stand-in stays until picked too; the virtual friend
        // stays listed and no block is recorded.
        assert!(parse_friends(&lobby.friends_of(1000, 1))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));
        assert!(lobby.blocks.is_empty());
        let second = lobby.standin_pid_by_name("ARMSTRONG").unwrap();
        assert_eq!(second, 6000);
        assert!(lobby.dismiss_standin(1000, second));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001]);
        assert!(!lobby.dismiss_standin(1000, second));

        // Public lobbies are not affected by the player-row action.
        lobby
            .gatherings
            .insert(2, gathering(2, 0, 1, &[1000, 1001]));
        lobby
            .gatherings
            .get_mut(&2)
            .unwrap()
            .participants
            .push(6000);
        lobby
            .stations
            .insert(6000, vec!["prudp:/address=10.0.0.1;port=1".into()]);
        lobby.names.insert(6000, "ARMSTRONG".into());
        assert!(!lobby.dismiss_standin(1000, 6000));
        assert!(lobby.gatherings[&2].participants.contains(&6000));
    }

    #[test]
    fn a_private_invite_of_the_standin_friend_adds_one_standin_each_time() {
        let (mut lobby, _accounts, state) = invites_standin_lobby();
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000]);
        assert_eq!(lobby.names[&6000], "ARMSTRONG");
        assert_eq!(lobby.stations[&6000], lobby.stations[&1000]);
        assert!(lobby.invitations.is_empty());
        assert_eq!(lobby.standin_added_by.get(&6000), Some(&1000));
        let notices = lobby.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(
            (
                notices[0].to,
                notices[0].source,
                notices[0].kind,
                notices[0].parameters,
                notices[0].text.as_str()
            ),
            (1000, 6000, NOTIFY_JOIN, [1, 6000], "ARMSTRONG")
        );
        assert!(
            state.lock().unwrap().forgotten.contains(&6000),
            "stale session forgotten"
        );
        assert!(state.lock().unwrap().paired.contains(&vec![6000]));

        // A second invite adds another pooled stand-in, not a duplicate.
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 6001]);
        assert_eq!(lobby.names[&6001], "SMITH");
        assert_eq!(lobby.take_notices().len(), 1);
        assert!(state.lock().unwrap().paired.contains(&vec![6000, 6001]));

        // Refreshing and real players coming and going keep them in the
        // private lobby.
        lobby.refresh_standin(1);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 6001]);
        assert_eq!(lobby.join(1001, 1, ""), Ok(()));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 6001, 1001]);
        assert!(lobby.leave(1001, 1));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 6001]);

        // Removing the host's virtual friend ejects just the last stand-in
        // (SMITH); a second removal ejects the other (ARMSTRONG). Stations
        // and names drop as the pool frees, and the virtual friend stays
        // listed.
        lobby.remove_virtual_friend(1000);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000]);
        assert!(lobby.stations.contains_key(&6000));
        assert!(!lobby.stations.contains_key(&6001));
        assert!(!lobby.names.contains_key(&6001));
        assert_eq!(lobby.standin_added_by.get(&6000), Some(&1000));
        assert!(lobby.take_notices().iter().any(|notice| notice.to == 1000
            && notice.kind == NOTIFY_LEAVE
            && notice.source == 6001));
        assert!(parse_friends(&lobby.friends_of(1000, 1))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));

        lobby.remove_virtual_friend(1000);
        assert_eq!(lobby.gatherings[&1].participants, [1000]);
        assert!(!lobby.stations.contains_key(&6000));
        assert!(!lobby.names.contains_key(&6000));
        assert!(lobby.standin_added_by.is_empty());
        assert!(lobby.take_notices().iter().any(|notice| notice.to == 1000
            && notice.kind == NOTIFY_LEAVE
            && notice.source == 6000));
        assert!(parse_friends(&lobby.friends_of(1000, 1))
            .iter()
            .any(|(pid, ..)| *pid == VIRTUAL_STANDIN_PID));

        // Once the host opens another private lobby, the freed stand-in is
        // reusable.
        lobby.gatherings.insert(2, gathering(2, 0, 2, &[1000]));
        assert_eq!(invite_standin_call(&mut lobby, 1000, 2), Some(vec![1]));
        assert_eq!(lobby.gatherings[&2].participants, [1000, 6000]);
    }

    #[test]
    fn only_the_lobby_host_removes_one_standin_when_removing_the_friend() {
        let (mut lobby, _accounts, _state) = invites_standin_lobby();
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(lobby.join(1001, 1, ""), Ok(()));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 1001]);
        lobby.take_notices();

        // A guest's Remove Friend changes no lobby.
        lobby.remove_virtual_friend(1001);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000, 1001]);
        assert!(lobby.stations.contains_key(&6000));
        assert!(!lobby
            .take_notices()
            .iter()
            .any(|notice| notice.source == 6000));

        // The host's Remove Friend ejects the stand-in.
        lobby.remove_virtual_friend(1000);
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001]);
        assert!(!lobby.stations.contains_key(&6000));
        assert!(lobby
            .take_notices()
            .iter()
            .any(|notice| notice.source == 6000 && notice.kind == NOTIFY_LEAVE));
    }

    #[test]
    fn inviting_the_standin_friend_outside_a_private_lobby_is_refused() {
        let (mut lobby, accounts, state) = invites_standin_lobby();
        // Public lobby: out of scope, no allocation or join.
        lobby.gatherings.insert(1, gathering(1, 0, 1, &[1000]));
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![0]));
        assert_eq!(lobby.gatherings[&1].participants, [1000]);
        assert!(lobby.standins.is_empty());
        assert!(accounts.0.lock().unwrap().is_empty());

        // Full private lobby: refused rather than displacing anyone.
        let mut full = gathering(2, 0, 2, &[1000, 1001]);
        full.max = 2;
        lobby.gatherings.insert(2, full);
        assert_eq!(invite_standin_call(&mut lobby, 1000, 2), Some(vec![0]));
        assert_eq!(lobby.gatherings[&2].participants, [1000, 1001]);
        assert!(lobby.standins.is_empty());

        // Feature off: refused; beyond the cap: refused.
        lobby.gatherings.insert(3, gathering(3, 0, 2, &[1000]));
        lobby.set_standin_invites(false);
        assert_eq!(invite_standin_call(&mut lobby, 1000, 3), Some(vec![0]));
        lobby.set_standin_invites(true);
        lobby.standin_limit = Some(1);
        assert_eq!(invite_standin_call(&mut lobby, 1000, 3), Some(vec![1]));
        assert_eq!(invite_standin_call(&mut lobby, 1000, 3), Some(vec![0]));
        assert_eq!(lobby.gatherings[&3].participants, [1000, 6000]);
        assert!(state.lock().unwrap().forgotten.contains(&6000));
    }

    #[test]
    fn a_real_player_displaces_an_invited_standin_and_closing_frees_it() {
        let (mut lobby, _accounts, state) = invites_standin_lobby();
        lobby.gatherings.get_mut(&1).unwrap().max = 2;
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert_eq!(lobby.gatherings[&1].participants, [1000, 6000]);
        lobby.take_notices();

        lobby.join(1001, 1, "").unwrap();
        assert_eq!(lobby.gatherings[&1].participants, [1000, 1001]);
        assert!(!lobby.stations.contains_key(&6000));
        assert!(!lobby.names.contains_key(&6000));
        assert!(lobby.standin_added_by.is_empty());
        let notices = lobby.take_notices();
        assert!(notices
            .iter()
            .any(|notice| notice.to == 1000 && notice.kind == NOTIFY_LEAVE));
        assert!(!notices
            .iter()
            .any(|notice| notice.to == 1001 && notice.kind == NOTIFY_LEAVE));

        // A fresh invited stand-in goes away when the lobby is closed.
        lobby.gatherings.get_mut(&1).unwrap().max = 8;
        assert_eq!(invite_standin_call(&mut lobby, 1000, 1), Some(vec![1]));
        assert!(lobby.gatherings[&1].participants.contains(&6000));
        let closed = lobby.call(1000, 2, &1u32.to_le_bytes());
        assert_eq!(closed, Some(Ok(vec![1])));
        assert!(!lobby.gatherings.contains_key(&1));
        assert!(!lobby.stations.contains_key(&6000));
        assert!(!lobby.names.contains_key(&6000));
        assert!(lobby.standin_added_by.is_empty());
        assert!(state.lock().unwrap().forgotten.contains(&6000));
    }
}
