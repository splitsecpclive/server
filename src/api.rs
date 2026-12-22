//! The private HTTP API the website uses for game accounts, blocks and
//! statistics. The game server serves it in its own process; the website is the
//! only client. See `docs/game-web-split.md`.
//!
//! It never logs a name, a password, a key or an address. Errors are JSON and
//! carry a message for the website to show.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::accounts::{AccountError, Accounts, Database, LiveRow, MatchRow, NowRow};
use crate::live::{LiveBatch, LiveCar, LiveFrame, LiveMeta, LivePoll, LiveSource, PHASE_ENDED};
use crate::replay;
use crate::server::Config;
use crate::stats::ModeCounts;
use crate::tunnel::{virtual_address, VirtualAddress};
use uuid::Uuid;

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;

#[derive(Clone)]
pub struct State {
    pub database: Arc<Database>,
    pub config: Arc<Config>,
    /// Where live batches come from: this process's hub, or the tunnels
    /// process over its control connection (`tunnelcontrol::LiveClient`).
    pub live: Arc<dyn LiveSource>,
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Deserialize)]
struct CreateRequest {
    user_id: i64,
    username: String,
    password: Option<String>,
}

#[derive(Deserialize)]
struct ClaimRequest {
    user_id: i64,
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct ClaimKeyRequest {
    user_id: i64,
    tag: String,
    password: String,
}

#[derive(Deserialize)]
struct PasswordRequest {
    user_id: i64,
    password: Option<String>,
}

#[derive(Deserialize)]
struct UserRequest {
    user_id: i64,
}

#[derive(Deserialize)]
struct UnblockRequest {
    user_id: i64,
    pid: i32,
    blocked_pid: i32,
}

#[derive(Serialize)]
struct AccountView {
    pid: i32,
    username: String,
}

#[derive(Serialize)]
struct CreatedView {
    pid: i32,
    username: String,
    password: String,
}

#[derive(Serialize)]
struct PasswordView {
    username: String,
    password: String,
}

#[derive(Serialize)]
struct BlockView {
    pid: i32,
    blocked_pid: i32,
    account: String,
    blocked: String,
}

#[derive(Serialize)]
struct ModeView {
    public: i32,
    private: i32,
}

#[derive(Serialize)]
struct ModesView {
    race: ModeView,
    elimination: ModeView,
    survival: ModeView,
}

#[derive(Serialize)]
struct PeerView {
    label: String,
    online: bool,
    players: u32,
    lobbies: u32,
}

#[derive(Serialize)]
struct NowView {
    players: i32,
    lobbies: i32,
    lobby_players: i32,
    modes: ModesView,
    /// How many players the race tunnel can carry at once; 0 when unknown.
    capacity: usize,
    /// Other community servers' live numbers from the peer observer, only
    /// when peering is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<Vec<PeerView>>,
}

/// The live per-peer numbers for the API, absent while peering is off.
fn peer_views(matchmaking: &crate::matchmaking::Matchmaking) -> Option<Vec<PeerView>> {
    matchmaking.peer_stats().map(|stats| {
        stats
            .into_iter()
            .map(|peer| PeerView {
                label: peer.label,
                online: peer.online,
                players: peer.players,
                lobbies: peer.lobbies,
            })
            .collect()
    })
}

fn mode_view(counts: ModeCounts) -> ModeView {
    ModeView {
        public: i32::try_from(counts.public).unwrap_or(i32::MAX),
        private: i32::try_from(counts.private).unwrap_or(i32::MAX),
    }
}

fn now_view(now: NowRow, capacity: usize, peers: Option<Vec<PeerView>>) -> NowView {
    NowView {
        players: now.players,
        lobbies: now.lobbies,
        lobby_players: now.lobby_players,
        modes: ModesView {
            race: mode_view(now.modes[0]),
            elimination: mode_view(now.modes[1]),
            survival: mode_view(now.modes[2]),
        },
        capacity,
        peers,
    }
}

#[derive(Serialize)]
struct DayView {
    day: String,
    players: i64,
    peak_players: i32,
    sign_ins: i32,
    lobbies: i32,
    new_accounts: i64,
}

#[derive(Serialize)]
struct StatisticsView {
    now: Option<NowView>,
    days: Vec<DayView>,
}

#[derive(Serialize)]
struct MatchPlayerView {
    pid: u32,
    name: String,
    car: Option<String>,
}

#[derive(Serialize)]
struct MatchView {
    id: Uuid,
    lobby: u32,
    host: String,
    mode: Option<i16>,
    visibility: Option<i16>,
    track: Option<i16>,
    #[serde(rename = "startedAt")]
    started_at: String,
    #[serde(rename = "hasReplay")]
    has_replay: bool,
    players: Vec<MatchPlayerView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    standings: Option<serde_json::Value>,
}

/// Where a match's replay file is, if this server has a replay folder and the file is still in it
/// (files can be lost or removed while the row stays). None for a name that could leave the folder.
fn stored_replay(file: &str) -> Option<std::path::PathBuf> {
    let directory = std::env::var("SPLITSECPC_REPLAY_DIR")
        .ok()
        .filter(|directory| !directory.is_empty())?;
    replay_in(Path::new(&directory), file)
}

fn replay_in(directory: &Path, file: &str) -> Option<std::path::PathBuf> {
    if file.is_empty() || file.contains(['/', '\\']) || file.contains("..") {
        return None;
    }
    Some(directory.join(file)).filter(|path| path.is_file())
}

fn match_view(row: MatchRow) -> MatchView {
    MatchView {
        id: row.id,
        lobby: row.lobby,
        host: row.host,
        mode: row.mode,
        visibility: row.visibility,
        track: row.track,
        started_at: row.started_at,
        has_replay: row.replay_file.as_deref().and_then(stored_replay).is_some(),
        standings: row
            .standings
            .and_then(|text| serde_json::from_str(&text).ok()),
        players: row
            .players
            .into_iter()
            .map(|player| MatchPlayerView {
                pid: player.pid,
                name: player.name,
                car: player.car,
            })
            .collect(),
    }
}

#[derive(Serialize)]
struct ReplayFrameView {
    t: u32,
    sender: u32,
    car: u32,
    x: f32,
    y: f32,
    z: f32,
    steering: u8,
    place: u8,
    /// The tile variant; the same `place` can occur more than once per lap.
    extra: u8,
}

#[derive(Serialize)]
struct ReplayEventView {
    t: u32,
    kind: &'static str,
    car: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<u8>,
}

#[derive(Serialize)]
struct ReplayCarView {
    number: u8,
    object: u32,
    /// The game that runs the car (its player's or one of its AI cars).
    sender: u32,
    /// Who drives it, only when the games said so; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    driver: Option<u32>,
    /// Known to be an AI car.
    ai: bool,
    /// An AI car's driver, as the games picked them (`aidrivers`); absent when
    /// the race's seed, difficulty or a player's car was not recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'static str>,
}

/// The AI drivers' names by car number. The AI slots come after the players'
/// and take the picks in order (verified against the game's memory,
/// 2026-12-08), so car number `players + n` is pick `n`.
fn ai_names(
    row: &crate::accounts::ReplayRow,
    cars: &[replay::Car],
) -> std::collections::HashMap<u8, &'static str> {
    let Some(models) = row
        .players
        .iter()
        .map(|player| player.car.as_deref())
        .collect::<Option<Vec<&str>>>()
    else {
        return std::collections::HashMap::new();
    };
    let numbered: Vec<(u8, bool)> = cars.iter().map(|car| (car.number, car.ai)).collect();
    ai_names_for(row.ai_seed, row.difficulty, &models, &numbered)
}

/// The names behind `ai_names`, for a live match's cars as they are answered
/// mid-race: `numbered` is each car's (number, is-AI).
fn ai_names_for(
    seed: Option<u32>,
    difficulty: Option<u8>,
    models: &[&str],
    numbered: &[(u8, bool)],
) -> std::collections::HashMap<u8, &'static str> {
    let mut names = std::collections::HashMap::new();
    let (Some(seed), Some(difficulty)) = (seed, difficulty) else {
        return names;
    };
    let Some(picks) = crate::aidrivers::pick(models, difficulty, seed) else {
        return names;
    };
    let players = numbered.iter().filter(|&&(_, ai)| !ai).count();
    // Only when the numbering came from the slots: the players' cars first.
    if players != models.len()
        || numbered
            .iter()
            .any(|&(number, ai)| ai != (usize::from(number) >= players))
    {
        return names;
    }
    for &(number, _) in numbered.iter().filter(|&&(_, ai)| ai) {
        if let Some(driver) = picks.get(usize::from(number) - players) {
            names.insert(number, driver.name);
        }
    }
    names
}

#[derive(Serialize)]
struct ReplayView {
    id: Uuid,
    cell: f32,
    /// The track byte from the tunnel, 0 to 14, or unknown.
    track: Option<i16>,
    players: Vec<MatchPlayerView>,
    frames: Vec<ReplayFrameView>,
    events: Vec<ReplayEventView>,
    cars: Vec<ReplayCarView>,
}

#[derive(Serialize)]
struct LiveFrameView {
    t: u32,
    sender: u32,
    car: u32,
    x: f32,
    y: f32,
    z: f32,
    steering: u8,
    place: u8,
    extra: u8,
}

impl From<&LiveFrame> for LiveFrameView {
    fn from(frame: &LiveFrame) -> Self {
        LiveFrameView {
            t: frame.t,
            sender: frame.sender,
            car: frame.car,
            x: frame.x,
            y: frame.y,
            z: frame.z,
            steering: frame.steering,
            place: frame.place,
            extra: frame.extra,
        }
    }
}

#[derive(Serialize)]
struct LiveEventView {
    t: u32,
    kind: &'static str,
    car: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<u8>,
}

fn live_event_kind(kind: u8) -> &'static str {
    match kind {
        crate::live::EVENT_POWERPLAY => "powerplay",
        crate::live::EVENT_WRECK => "wreck",
        crate::live::EVENT_TAKEDOWN => "takedown",
        _ => "reset",
    }
}

#[derive(Serialize)]
struct LiveCarView {
    number: u8,
    object: u32,
    sender: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    driver: Option<u32>,
    ai: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'static str>,
}

/// The live cars with their AI drivers' names when the race recorded what
/// they were picked from, as in a replay.
fn live_car_views(row: Option<&LiveRow>, cars: &[LiveCar]) -> Vec<LiveCarView> {
    let names = match row {
        Some(row) => match row
            .players
            .iter()
            .map(|player| player.car.as_deref())
            .collect::<Option<Vec<&str>>>()
        {
            Some(models) => {
                let numbered: Vec<(u8, bool)> =
                    cars.iter().map(|car| (car.number, car.ai)).collect();
                ai_names_for(row.ai_seed, row.difficulty, &models, &numbered)
            }
            None => std::collections::HashMap::new(),
        },
        None => std::collections::HashMap::new(),
    };
    cars.iter()
        .map(|car| LiveCarView {
            number: car.number,
            object: car.object,
            sender: car.sender,
            driver: car.driver,
            ai: car.ai,
            name: names.get(&car.number).copied(),
        })
        .collect()
}

fn live_phase(phase: u8) -> &'static str {
    if phase == PHASE_ENDED {
        "ended"
    } else {
        "racing"
    }
}

#[derive(Serialize)]
struct LiveMetaView {
    track: Option<i16>,
    mode: Option<i16>,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    roads: Option<serde_json::Value>,
}

fn live_meta_view(meta: &LiveMeta) -> LiveMetaView {
    LiveMetaView {
        track: meta.track.map(i16::from),
        mode: meta.mode.map(i16::from),
        phase: live_phase(meta.phase),
        next: meta.next,
        roads: meta
            .roads
            .as_deref()
            .and_then(|roads| serde_json::from_str(roads).ok()),
    }
}

#[derive(Serialize)]
struct LiveBatchView {
    seq: u64,
    frames: Vec<LiveFrameView>,
    events: Vec<LiveEventView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cars: Option<Vec<LiveCarView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<LiveMetaView>,
}

fn live_batch_view(row: Option<&LiveRow>, batch: &LiveBatch) -> LiveBatchView {
    LiveBatchView {
        seq: batch.seq,
        frames: batch.frames.iter().map(LiveFrameView::from).collect(),
        events: batch
            .events
            .iter()
            .map(|event| LiveEventView {
                t: event.t,
                kind: live_event_kind(event.kind),
                car: event.car,
                by: event.by,
            })
            .collect(),
        cars: batch.cars.as_ref().map(|cars| live_car_views(row, cars)),
        meta: batch.meta.as_ref().map(live_meta_view),
    }
}

#[derive(Serialize)]
struct LiveSnapshotView {
    id: Uuid,
    track: Option<i16>,
    mode: Option<i16>,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<Uuid>,
    frames: Vec<LiveFrameView>,
    events: Vec<LiveEventView>,
    cars: Vec<LiveCarView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    roads: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct LivePollView {
    seq: u64,
    ended: bool,
    reset: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<LiveSnapshotView>,
    batches: Vec<LiveBatchView>,
    players: Vec<MatchPlayerView>,
    track: Option<i16>,
    mode: Option<i16>,
}

fn live_players_view(row: &LiveRow) -> Vec<MatchPlayerView> {
    row.players
        .iter()
        .map(|player| MatchPlayerView {
            pid: player.pid,
            name: player.name.clone(),
            car: player.car.clone(),
        })
        .collect()
}

#[derive(Serialize)]
struct LiveListView {
    id: Uuid,
    track: Option<i16>,
    mode: Option<i16>,
    visibility: Option<i16>,
    #[serde(rename = "startedAt")]
    started_at: String,
    players: Vec<MatchPlayerView>,
}

fn json<T: Serialize>(status: u16, value: &T) -> (u16, String) {
    (
        status,
        serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn error(status: u16, code: &str, message: &str) -> (u16, String) {
    json(
        status,
        &serde_json::json!({ "error": message, "code": code }),
    )
}

/// `code` is a fixed word the website may branch on; `message` is for a player.
fn account_error(cause: AccountError) -> (u16, String) {
    match cause {
        AccountError::Invalid(message) => error(400, "invalid", &message),
        AccountError::Taken => error(409, "taken", "That name is taken."),
        AccountError::TooMany => error(
            409,
            "too_many",
            "You already have the most game accounts one user may hold.",
        ),
        AccountError::NotFound => error(404, "not_found", "Not found."),
        AccountError::Database(message) => {
            log_error!("API: database error: {message}");
            error(500, "unavailable", "The game database is unavailable.")
        }
    }
}

/// A patched game in a tunnel-pair query: `10.254.x.y/real-ip`.
fn tunnelled_game(query: &str, key: &str) -> Option<(VirtualAddress, std::net::IpAddr)> {
    let value = query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    })?;
    let (virtual_ip, ip) = value.split_once('/')?;
    Some((virtual_address(virtual_ip)?, ip.parse().ok()?))
}

fn user_id(query: &str) -> Option<i64> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "user_id").then(|| value.parse().ok()).flatten()
    })
}

fn handle(request: &Request, state: &State, token: &str) -> (u16, String) {
    if request.method == "GET" && request.path == "/health" {
        return json(200, &serde_json::json!({ "ok": true }));
    }
    let expected = format!("Bearer {token}");
    if request.header("authorization") != Some(expected.as_str()) {
        return error(401, "unauthorized", "unauthorized");
    }

    let path = request.path.trim_matches('/');
    let parts: Vec<&str> = path.split('/').collect();
    match (request.method.as_str(), parts.as_slice()) {
        ("GET", ["api", "v1", "status"]) => {
            let (lobbies, players, _) = state
                .config
                .matchmaking
                .lock()
                .expect("matchmaking lock")
                .totals();
            json(
                200,
                &serde_json::json!({ "lobbies": lobbies, "players": players }),
            )
        }
        // The operator snapshot behind the `status` command: every open
        // lobby and registered player at once. Station URLs hold
        // addresses, so this stays behind the token like the rest here.
        ("GET", ["api", "v1", "state"]) => {
            let snapshot = state
                .config
                .matchmaking
                .lock()
                .expect("matchmaking lock")
                .snapshot();
            json(200, &snapshot)
        }
        // Closing a lobby by force, for a stuck room: the lobby goes and
        // its players' connections are ended, so their games leave on
        // their own. A "lobby closed" notification alone does not make a
        // game leave (seen 2026-12-12).
        ("POST", ["api", "v1", "lobbies", id, "close"]) => {
            let Ok(id) = id.parse::<u32>() else {
                return error(400, "invalid", "the lobby id is not a number");
            };
            let players = state
                .config
                .matchmaking
                .lock()
                .expect("matchmaking lock")
                .close_lobby(id);
            match players {
                Some(players) => {
                    state
                        .config
                        .closed
                        .lock()
                        .expect("closed lock")
                        .extend(players.iter().copied());
                    json(
                        200,
                        &serde_json::json!({ "closed": id, "players": players }),
                    )
                }
                None => error(404, "not-found", "no such lobby"),
            }
        }
        // For a separate tunnels process: may these two patched games talk?
        ("GET", ["api", "v1", "tunnel-pair"]) => {
            let (Some(a), Some(b)) = (
                tunnelled_game(&request.query, "a"),
                tunnelled_game(&request.query, "b"),
            ) else {
                return error(400, "invalid", "a and b are required");
            };
            let pair = state
                .config
                .matchmaking
                .lock()
                .expect("matchmaking lock")
                .tunnel_pair(a, b);
            json(200, &serde_json::json!({ "pair": pair }))
        }
        ("POST", ["api", "v1", "shutdown"]) => {
            log_info!("API: asked to stop and save");
            state
                .config
                .stop
                .store(true, std::sync::atomic::Ordering::Relaxed);
            json(200, &serde_json::json!({ "ok": true, "stopping": true }))
        }
        ("GET", ["api", "v1", "accounts"]) => {
            let Some(user_id) = user_id(&request.query) else {
                return error(400, "invalid", "user_id is required");
            };
            match state.database.accounts_of(user_id) {
                Ok(accounts) => json(
                    200,
                    &serde_json::json!({
                        "accounts": accounts
                            .into_iter()
                            .map(|(pid, username)| AccountView { pid, username })
                            .collect::<Vec<_>>()
                    }),
                ),
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        ("POST", ["api", "v1", "accounts"]) => {
            let Some(body) = parse::<CreateRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state.database.create_for_user(
                body.user_id,
                &body.username,
                body.password.as_deref(),
            ) {
                Ok((account, password)) => json(
                    201,
                    &CreatedView {
                        pid: account.pid as i32,
                        username: body.username,
                        password,
                    },
                ),
                Err(error) => account_error(error),
            }
        }
        ("POST", ["api", "v1", "accounts", "claim"]) => {
            let Some(body) = parse::<ClaimRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state
                .database
                .claim_for_user(body.user_id, &body.username, &body.password)
            {
                Ok((pid, username)) => json(200, &AccountView { pid, username }),
                Err(error) => account_error(error),
            }
        }
        ("POST", ["api", "v1", "accounts", "claim-key"]) => {
            let Some(body) = parse::<ClaimKeyRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state
                .database
                .claim_by_tag(body.user_id, &body.tag, &body.password)
            {
                Ok((pid, username)) => json(200, &AccountView { pid, username }),
                Err(error) => account_error(error),
            }
        }
        ("POST", ["api", "v1", "accounts", pid, "password"]) => {
            let Ok(pid) = pid.parse::<i32>() else {
                return error(400, "invalid", "invalid PID");
            };
            let Some(body) = parse::<PasswordRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state.database.reset_password_for_user(
                body.user_id,
                pid,
                body.password.as_deref(),
            ) {
                Ok((username, password)) => {
                    state
                        .config
                        .signed_out
                        .lock()
                        .expect("sign-out lock")
                        .push(pid as u32);
                    json(200, &PasswordView { username, password })
                }
                Err(error) => account_error(error),
            }
        }
        ("GET", ["api", "v1", "blocks"]) => {
            let Some(user_id) = user_id(&request.query) else {
                return error(400, "invalid", "user_id is required");
            };
            match state.database.blocks_of(user_id) {
                Ok(blocks) => json(
                    200,
                    &serde_json::json!({
                        "blocks": blocks
                            .into_iter()
                            .map(|block| BlockView {
                                pid: block.pid,
                                blocked_pid: block.blocked_pid,
                                account: block.account,
                                blocked: block.blocked,
                            })
                            .collect::<Vec<_>>()
                    }),
                ),
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        ("POST", ["api", "v1", "blocks", "unblock"]) => {
            let Some(body) = parse::<UnblockRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state
                .database
                .unblock_for_user(body.user_id, body.pid, body.blocked_pid)
            {
                Ok(()) => {
                    let (Ok(pid), Ok(blocked)) =
                        (u32::try_from(body.pid), u32::try_from(body.blocked_pid))
                    else {
                        return error(400, "invalid", "invalid PID");
                    };
                    state
                        .config
                        .matchmaking
                        .lock()
                        .expect("lobby lock")
                        .set_block(pid, blocked, false);
                    json(200, &serde_json::json!({ "ok": true }))
                }
                Err(error) => account_error(error),
            }
        }
        // A website user deleted one of their game accounts: as below, for that one only.
        ("POST", ["api", "v1", "accounts", pid, "anonymize"]) => {
            let Ok(pid) = pid.parse::<i32>() else {
                return error(400, "invalid", "invalid PID");
            };
            let Some(body) = parse::<UserRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state.database.anonymize(body.user_id, Some(pid)) {
                Ok(pids) if pids.is_empty() => account_error(AccountError::NotFound),
                Ok(pids) => {
                    state
                        .config
                        .signed_out
                        .lock()
                        .expect("sign-out lock")
                        .extend(pids.iter().map(|&pid| pid as u32));
                    json(200, &serde_json::json!({ "anonymized": pids.len() }))
                }
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        // A website user's data export: everything about their game accounts.
        ("GET", ["api", "v1", "data"]) => {
            let Some(user_id) = user_id(&request.query) else {
                return error(400, "invalid", "user_id is required");
            };
            match state.database.data_of(user_id) {
                Ok(data) => json(200, &data),
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        // A website user deleted their account: their game accounts stay in the match history
        // under an anonymous name, and nobody can sign in with them again.
        ("POST", ["api", "v1", "accounts", "anonymize"]) => {
            let Some(body) = parse::<UserRequest>(&request.body) else {
                return error(400, "invalid", "invalid JSON");
            };
            match state.database.anonymize(body.user_id, None) {
                Ok(pids) => {
                    state
                        .config
                        .signed_out
                        .lock()
                        .expect("sign-out lock")
                        .extend(pids.iter().map(|&pid| pid as u32));
                    json(200, &serde_json::json!({ "anonymized": pids.len() }))
                }
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        ("GET", ["api", "v1", "tracks", track, "roads"]) => {
            let Ok(track) = track.parse::<i16>() else {
                return error(400, "invalid", "invalid track");
            };
            match state.database.road_map(track) {
                // Stored as the JSON it is served as.
                Ok(Some(map)) => (200, map),
                Ok(None) => error(404, "not_found", "No road map for that track yet."),
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        // Open public lobbies, so the website can show a lobby before its
        // race starts. A lobby's last match is named only while that match
        // is in the live list, so the link always leads to a live view.
        ("GET", ["api", "v1", "lobbies", "public"]) => {
            let live: std::collections::HashSet<Uuid> =
                if crate::server::switched_on("SPLITSECPC_NO_LIVE") {
                    Default::default()
                } else {
                    state.live.live_list().into_iter().map(|e| e.id).collect()
                };
            let mut lobbies = state
                .config
                .matchmaking
                .lock()
                .expect("matchmaking lock")
                .public_lobbies();
            for lobby in &mut lobbies {
                if lobby.match_id.is_some_and(|id| !live.contains(&id)) {
                    lobby.match_id = None;
                }
            }
            json(200, &serde_json::json!({ "lobbies": lobbies }))
        }
        ("GET", ["api", "v1", "matches", "live"]) => {
            if crate::server::switched_on("SPLITSECPC_NO_LIVE") {
                return error(404, "not_live", "Live viewing is off.");
            }
            // Only public races are listed. A private race's UUID is its
            // capability: watchable by link, advertised nowhere while it
            // runs (it joins the public history once it has ended, like
            // replays do).
            let mut listed = Vec::new();
            for entry in state.live.live_list() {
                if entry.visibility != Some(1) {
                    continue;
                }
                match state.database.match_live(entry.id) {
                    Ok(Some(row)) => listed.push(LiveListView {
                        id: entry.id,
                        track: row.track,
                        mode: row.mode,
                        visibility: row.visibility,
                        started_at: row.started_at.clone(),
                        players: live_players_view(&row),
                    }),
                    Ok(None) => continue,
                    Err(message) => return account_error(AccountError::Database(message)),
                }
            }
            json(200, &serde_json::json!({ "matches": listed }))
        }
        ("GET", ["api", "v1", "matches"]) => {
            let number = |name: &str| {
                request.query.split('&').find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    (key == name).then(|| value.parse::<i64>().ok()).flatten()
                })
            };
            let limit = number("limit").unwrap_or(20).clamp(1, 100);
            // Past the end gives an empty page; the website stops at `total`.
            let offset = number("offset").unwrap_or(0).clamp(0, 1_000_000);
            let listed = state
                .database
                .matches(limit, offset)
                .and_then(|matches| Ok((matches, state.database.match_count()?)));
            match listed {
                Ok((matches, total)) => json(
                    200,
                    &serde_json::json!({
                        "matches": matches.into_iter().map(match_view).collect::<Vec<_>>(),
                        "total": total,
                    }),
                ),
                Err(message) => account_error(AccountError::Database(message)),
            }
        }
        ("GET", ["api", "v1", "matches", id, "replay"]) => {
            let Ok(id) = id.parse::<Uuid>() else {
                return error(400, "invalid", "invalid match ID");
            };
            let row = match state.database.match_replay(id) {
                Ok(row) => row,
                Err(message) => return account_error(AccountError::Database(message)),
            };
            let Some(row) = row else {
                return error(404, "not_found", "No replay for that match.");
            };
            let Some(path) = stored_replay(&row.file) else {
                return error(404, "not_found", "No replay is stored.");
            };
            let cell = request
                .query
                .split('&')
                .find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    (key == "cell").then(|| value.parse::<f32>().ok()).flatten()
                })
                .unwrap_or(replay::DEFAULT_CELL)
                .clamp(0.0, 100_000.0);
            match replay::read_with_cell(&path, cell) {
                Ok(replay) => {
                    let names = ai_names(&row, &replay.cars);
                    json(
                        200,
                        &ReplayView {
                            id,
                            cell,
                            track: row.track,
                            players: row
                                .players
                                .into_iter()
                                .map(|player| MatchPlayerView {
                                    pid: player.pid,
                                    name: player.name,
                                    car: player.car,
                                })
                                .collect(),
                            frames: replay
                                .frames
                                .into_iter()
                                .map(|frame| ReplayFrameView {
                                    t: frame.time_ms,
                                    sender: frame.sender,
                                    car: frame.object,
                                    x: frame.position[0],
                                    y: frame.position[1],
                                    z: frame.position[2],
                                    steering: frame.steering,
                                    place: frame.place,
                                    extra: frame.extra,
                                })
                                .collect(),
                            events: replay
                                .events
                                .into_iter()
                                .map(|event| {
                                    let (kind, car, by) = match event.event {
                                        crate::raceprotocol::RaceEvent::PowerPlay {
                                            car, ..
                                        } => ("powerplay", car, None),
                                        crate::raceprotocol::RaceEvent::Wreck { car } => {
                                            ("wreck", car, None)
                                        }
                                        crate::raceprotocol::RaceEvent::Reset { car } => {
                                            ("reset", car, None)
                                        }
                                        crate::raceprotocol::RaceEvent::Takedown { by, car } => {
                                            ("takedown", car, Some(by))
                                        }
                                    };
                                    ReplayEventView {
                                        t: event.time_ms,
                                        kind,
                                        car,
                                        by,
                                    }
                                })
                                .collect(),
                            cars: replay
                                .cars
                                .into_iter()
                                .map(|car| ReplayCarView {
                                    number: car.number,
                                    object: car.object,
                                    sender: car.sender,
                                    driver: car.driver,
                                    ai: car.ai,
                                    name: names.get(&car.number).copied(),
                                })
                                .collect(),
                        },
                    )
                }
                Err(cause) => {
                    log_warn!("API: reading the replay for match {id} failed: {cause}");
                    error(500, "unavailable", "The replay could not be read.")
                }
            }
        }
        ("GET", ["api", "v1", "statistics"]) => match state.database.statistics() {
            Ok((now, days)) => {
                let peers = peer_views(&state.config.matchmaking.lock().expect("matchmaking lock"));
                json(
                    200,
                    &StatisticsView {
                        now: now.map(|now| now_view(now, state.config.capacity, peers)),
                        days: days
                            .into_iter()
                            .map(|day| DayView {
                                day: day.day,
                                players: day.players,
                                peak_players: day.peak_players,
                                sign_ins: day.sign_ins,
                                lobbies: day.lobbies,
                                new_accounts: day.new_accounts,
                            })
                            .collect(),
                    },
                )
            }
            Err(message) => account_error(AccountError::Database(message)),
        },
        ("GET", ["api", "v1", "statistics", "now"]) => match state.database.statistics_now() {
            Ok(now) => {
                let peers = peer_views(&state.config.matchmaking.lock().expect("matchmaking lock"));
                json(
                    200,
                    &serde_json::json!({
                        "now": now.map(|now| now_view(now, state.config.capacity, peers))
                    }),
                )
            }
            Err(message) => account_error(AccountError::Database(message)),
        },
        _ => error(404, "not_found", "not found"),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Option<T> {
    serde_json::from_slice(body).ok()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_request(stream: &mut TcpStream) -> io::Result<Option<Request>> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut data = Vec::new();
    let mut buffer = [0u8; 1024];
    let header_end = loop {
        if let Some(at) = find(&data, b"\r\n\r\n") {
            break at + 4;
        }
        if data.len() > MAX_HEADER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
        let length = stream.read(&mut buffer)?;
        if length == 0 {
            return Ok(None);
        }
        data.extend_from_slice(&buffer[..length]);
    };
    let head = std::str::from_utf8(&data[..header_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "request is not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no request line"))?;
    let mut words = line.split_whitespace();
    let method = words
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no method"))?
        .to_string();
    let target = words
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no path"))?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let request = Request {
        method,
        path: path.to_string(),
        query: query.to_string(),
        headers,
        body: Vec::new(),
    };
    let length: usize = request
        .header("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request body too large",
        ));
    }
    let mut body = data[header_end..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(length);
    Ok(Some(Request { body, ..request }))
}

/// Reads the request line and headers, then the body. One request per
fn write_response(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// `GET /api/v1/matches/{id}/live?since=N&wait_ms=M`: one held poll for the
/// batches after `since`, released by the next published batch or after
/// `wait_ms`. The website chains these (one per watched match, shared by
/// its viewers) and relays them over SSE; holding a poll here holds only
/// this connection's thread, never a lock: the hub wait is on its own
/// condition variable, and the database row is read after it.
fn handle_live(
    stream: &mut TcpStream,
    state: &State,
    token: &str,
    request: &Request,
    id_text: &str,
) -> io::Result<()> {
    let expected = format!("Bearer {token}");
    if request.header("authorization") != Some(expected.as_str()) {
        let (status, body) = error(401, "unauthorized", "unauthorized");
        return write_response(stream, status, &body);
    }
    if crate::server::switched_on("SPLITSECPC_NO_LIVE") {
        let (status, body) = error(404, "not_live", "Live viewing is off.");
        return write_response(stream, status, &body);
    }
    let Ok(id) = id_text.parse::<Uuid>() else {
        let (status, body) = error(400, "invalid", "invalid match ID");
        return write_response(stream, status, &body);
    };
    let number = |name: &str| {
        request.query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| value.parse().ok()).flatten()
        })
    };
    let since: u64 = number("since").unwrap_or(0);
    let wait_ms = number("wait_ms").unwrap_or(900).min(5000);
    let poll = state
        .live
        .live_poll(id, since, Duration::from_millis(wait_ms));
    let (status, body) = match poll {
        LivePoll::Unknown => {
            crate::metrics::count("splitsecpc_live_polls_total", "result=\"unknown\"");
            error(404, "not_live", "That match is not live.")
        }
        LivePoll::Reset(snapshot) => match state.database.match_live(id) {
            Ok(Some(row)) => {
                crate::metrics::count("splitsecpc_live_polls_total", "result=\"reset\"");
                json(
                    200,
                    &LivePollView {
                        seq: snapshot.seq,
                        ended: snapshot.phase == PHASE_ENDED,
                        reset: true,
                        snapshot: Some(LiveSnapshotView {
                            id,
                            track: row.track.or(snapshot.track.map(i16::from)),
                            mode: row.mode.or(snapshot.mode.map(i16::from)),
                            phase: live_phase(snapshot.phase),
                            next: snapshot.next,
                            frames: snapshot.frames.iter().map(LiveFrameView::from).collect(),
                            events: snapshot
                                .events
                                .iter()
                                .map(|event| LiveEventView {
                                    t: event.t,
                                    kind: live_event_kind(event.kind),
                                    car: event.car,
                                    by: event.by,
                                })
                                .collect(),
                            cars: live_car_views(Some(&row), &snapshot.cars),
                            roads: snapshot
                                .roads
                                .as_deref()
                                .and_then(|roads| serde_json::from_str(roads).ok()),
                        }),
                        batches: Vec::new(),
                        players: live_players_view(&row),
                        track: row.track,
                        mode: row.mode,
                    },
                )
            }
            Ok(None) => error(404, "not_live", "That match is not live."),
            Err(message) => account_error(AccountError::Database(message)),
        },
        LivePoll::Batches {
            seq,
            ended,
            batches,
        } => match state.database.match_live(id) {
            Ok(row) => {
                crate::metrics::count(
                    "splitsecpc_live_polls_total",
                    if batches.is_empty() {
                        "result=\"wait\""
                    } else {
                        "result=\"frames\""
                    },
                );
                json(
                    200,
                    &LivePollView {
                        seq,
                        ended,
                        reset: false,
                        snapshot: None,
                        batches: batches
                            .iter()
                            .map(|batch| live_batch_view(row.as_ref(), batch))
                            .collect(),
                        players: row.as_ref().map(live_players_view).unwrap_or_default(),
                        track: row.as_ref().and_then(|row| row.track),
                        mode: row.as_ref().and_then(|row| row.mode),
                    },
                )
            }
            Err(message) => account_error(AccountError::Database(message)),
        },
    };
    write_response(stream, status, &body)
}

/// connection.
fn answer(stream: &mut TcpStream, state: &State, token: &str) -> io::Result<()> {
    let Some(request) = read_request(stream)? else {
        return Ok(());
    };
    // The live poll waits on the hub before it can answer, so it is served
    // here rather than through `handle`'s buffered reply.
    if request.method == "GET" {
        let parts: Vec<&str> = request.path.trim_matches('/').split('/').collect();
        if matches!(parts.as_slice(), ["api", "v1", "matches", _id, "live"]) {
            return handle_live(stream, state, token, &request, parts[3]);
        }
    }
    let (status, body) = handle(&request, state, token);
    write_response(stream, status, &body)
}

/// Serves the API. There is no public listener: the token and the
/// NetworkPolicy are what keep it private.
pub fn serve(listen: impl ToSocketAddrs, token: String, state: State) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(listen)?;
    let address = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let state = state.clone();
            let token = token.clone();
            thread::spawn(move || {
                if let Err(error) = answer(&mut stream, &state, &token) {
                    log_warn!("API: {error}");
                }
            });
        }
    });
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_counts_only_while_its_file_is_in_the_folder() {
        let dir = std::env::temp_dir().join(format!("ssr-api-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("match-1.race"), b"x").unwrap();

        assert_eq!(
            replay_in(&dir, "match-1.race"),
            Some(dir.join("match-1.race"))
        );
        // The row outlives a lost or removed file.
        assert_eq!(replay_in(&dir, "match-2.race"), None);
        // Names that would leave the folder.
        assert_eq!(replay_in(&dir, "../match-1.race"), None);
        assert_eq!(replay_in(&dir, "sub/match-1.race"), None);
        assert_eq!(replay_in(&dir, r"sub\match-1.race"), None);
        assert_eq!(replay_in(&dir, ""), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn peer_stats_are_exposed_only_when_peering_is_enabled() {
        use crate::matchmaking::Matchmaking;
        use crate::peer::{Handle, PeerStats};
        use std::sync::mpsc::channel;
        use std::sync::{Arc, Mutex};

        let mut matchmaking = Matchmaking::default();
        let stats = Arc::new(Mutex::new(vec![PeerStats {
            label: "revised".into(),
            online: true,
            players: 3,
            lobbies: 1,
        }]));
        matchmaking.set_peer_stats(Arc::clone(&stats));
        assert!(matchmaking.peer_stats().is_none());

        let (intents, _intents_in) = channel();
        let (_events_out, events) = channel();
        matchmaking.set_peering(Handle {
            intents,
            events,
            stats,
        });
        let views = peer_views(&matchmaking).unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].label, "revised");
        assert!(views[0].online);
        assert_eq!(views[0].players, 3);
        assert_eq!(views[0].lobbies, 1);

        let modes = || ModesView {
            race: ModeView {
                public: 0,
                private: 0,
            },
            elimination: ModeView {
                public: 0,
                private: 0,
            },
            survival: ModeView {
                public: 0,
                private: 0,
            },
        };
        let without = NowView {
            players: 0,
            lobbies: 0,
            lobby_players: 0,
            modes: modes(),
            capacity: 0,
            peers: None,
        };
        let value = serde_json::to_value(&without).unwrap();
        assert!(value.get("peers").is_none());

        let with = NowView {
            players: 0,
            lobbies: 0,
            lobby_players: 0,
            modes: modes(),
            capacity: 0,
            peers: Some(views),
        };
        let value = serde_json::to_value(&with).unwrap();
        assert_eq!(value["peers"][0]["label"], "revised");
        assert_eq!(value["peers"][0]["players"], 3);
        assert_eq!(value["peers"][0]["lobbies"], 1);
        assert_eq!(value["peers"][0]["online"], true);
    }

    /// A live source with one canned snapshot, for the endpoint test.
    struct FakeLive(Uuid, u32);

    impl LiveSource for FakeLive {
        fn live_poll(&self, id: Uuid, _since: u64, _wait: Duration) -> LivePoll {
            if id != self.0 {
                return LivePoll::Unknown;
            }
            LivePoll::Reset(Box::new(crate::live::LiveSnapshot {
                seq: 1,
                track: Some(4),
                mode: Some(0),
                visibility: Some(1),
                phase: crate::live::PHASE_RACING,
                next: None,
                frames: vec![LiveFrame {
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
                events: Vec::new(),
                cars: vec![LiveCar {
                    number: 0,
                    object: 7,
                    sender: 1000,
                    driver: Some(self.1),
                    ai: false,
                }],
                roads: Some("{\"nodes\":[]}".into()),
                last_t: 0,
            }))
        }

        fn live_list(&self) -> Vec<crate::live::LiveListEntry> {
            vec![crate::live::LiveListEntry {
                id: self.0,
                track: Some(4),
                mode: Some(0),
                visibility: Some(1),
            }]
        }
    }

    fn get_json(address: std::net::SocketAddr, path: &str) -> serde_json::Value {
        use std::io::Read as _;
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-token\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let body = reply.split("\r\n\r\n").nth(1).unwrap_or("");
        serde_json::from_str(body).unwrap_or_else(|_| panic!("not JSON: {reply}"))
    }

    /// Needs a migrated database: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_live_poll_enriches_the_snapshot_with_the_match_row() {
        let url = std::env::var("SPLITSECPC_DATABASE")
            .unwrap_or_else(|_| crate::accounts::DEFAULT_DATABASE.to_string());
        let database = Arc::new(Database::connect(&url).unwrap());
        let user_id = 990_000_003;
        let (account, _) = database
            .create_for_user(user_id, "zz liveapi-Q7Z", Some("secret"))
            .unwrap();
        let id = database
            .match_started(9_000_004, account.pid, Some(0), Some(1), &[account.pid])
            .unwrap();
        database.match_car(id, account.pid, "Musclecar_01").unwrap();
        database.match_track(id, 0, 4).unwrap();

        let config = Arc::new(Config {
            accounts: Arc::clone(&database) as Arc<dyn Accounts>,
            secure_address: "127.0.0.1".into(),
            secure_port: 31121,
            ticket_key: [0; 16],
            matchmaking: std::sync::Mutex::new(crate::matchmaking::Matchmaking::default()),
            signed_out: std::sync::Mutex::new(Vec::new()),
            closed: std::sync::Mutex::new(Vec::new()),
            notifications: false,
            open_registration: false,
            capacity: 0,
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let state = State {
            database: Arc::clone(&database),
            config,
            live: Arc::new(FakeLive(id, account.pid)),
        };
        let address = serve("127.0.0.1:0", "test-token".into(), state).unwrap();

        let poll = get_json(
            address,
            &format!("/api/v1/matches/{id}/live?since=0&wait_ms=0"),
        );
        assert_eq!(poll["reset"], true);
        assert_eq!(poll["seq"], 1);
        assert_eq!(poll["snapshot"]["track"], 4);
        assert_eq!(poll["snapshot"]["phase"], "racing");
        assert_eq!(poll["snapshot"]["frames"][0]["car"], 7);
        assert_eq!(poll["snapshot"]["cars"][0]["driver"], account.pid);
        assert_eq!(poll["players"][0]["name"], "zz liveapi-Q7Z");
        assert_eq!(poll["players"][0]["car"], "Musclecar_01");

        let listed = get_json(address, "/api/v1/matches/live");
        assert_eq!(listed["matches"][0]["id"], id.to_string());
        assert_eq!(listed["matches"][0]["players"][0]["name"], "zz liveapi-Q7Z");

        let missing = get_json(
            address,
            &format!("/api/v1/matches/{}/live?since=0&wait_ms=0", Uuid::nil()),
        );
        assert_eq!(missing["code"], "not_live");

        database.match_discarded(id).unwrap();
        database
            .anonymize(user_id, Some(account.pid as i32))
            .unwrap();
    }
}
