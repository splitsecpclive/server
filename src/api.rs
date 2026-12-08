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

use crate::accounts::{AccountError, Accounts, Database, MatchRow, NowRow};
use crate::replay;
use crate::server::Config;
use crate::stats::ModeCounts;
use crate::tunnel::{virtual_address, VirtualAddress};

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;

#[derive(Clone)]
pub struct State {
    pub database: Arc<Database>,
    pub config: Arc<Config>,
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
struct NowView {
    players: i32,
    lobbies: i32,
    lobby_players: i32,
    modes: ModesView,
    /// How many players the race tunnel can carry at once; 0 when unknown.
    capacity: usize,
}

fn mode_view(counts: ModeCounts) -> ModeView {
    ModeView {
        public: i32::try_from(counts.public).unwrap_or(i32::MAX),
        private: i32::try_from(counts.private).unwrap_or(i32::MAX),
    }
}

fn now_view(now: NowRow, capacity: usize) -> NowView {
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
    id: i64,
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
    let mut names = std::collections::HashMap::new();
    let (Some(seed), Some(difficulty)) = (row.ai_seed, row.difficulty) else {
        return names;
    };
    let Some(models) = row
        .players
        .iter()
        .map(|player| player.car.as_deref())
        .collect::<Option<Vec<&str>>>()
    else {
        return names;
    };
    let Some(picks) = crate::aidrivers::pick(&models, difficulty, seed) else {
        return names;
    };
    let players = cars.iter().filter(|car| !car.ai).count();
    // Only when the numbering came from the slots: the players' cars first.
    if players != models.len()
        || cars
            .iter()
            .any(|car| car.ai != (usize::from(car.number) >= players))
    {
        return names;
    }
    for car in cars.iter().filter(|car| car.ai) {
        if let Some(driver) = picks.get(usize::from(car.number) - players) {
            names.insert(car.number, driver.name);
        }
    }
    names
}

#[derive(Serialize)]
struct ReplayView {
    id: i64,
    cell: f32,
    /// The track byte from the tunnel, 0 to 14, or unknown.
    track: Option<i16>,
    players: Vec<MatchPlayerView>,
    frames: Vec<ReplayFrameView>,
    events: Vec<ReplayEventView>,
    cars: Vec<ReplayCarView>,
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
            let Ok(id) = id.parse::<i64>() else {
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
                                        crate::raceprotocol::RaceEvent::PowerPlay { car } => {
                                            ("powerplay", car, None)
                                        }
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
            Ok((now, days)) => json(
                200,
                &StatisticsView {
                    now: now.map(|now| now_view(now, state.config.capacity)),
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
            ),
            Err(message) => account_error(AccountError::Database(message)),
        },
        ("GET", ["api", "v1", "statistics", "now"]) => match state.database.statistics_now() {
            Ok(now) => json(
                200,
                &serde_json::json!({
                    "now": now.map(|now| now_view(now, state.config.capacity))
                }),
            ),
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
/// connection.
fn answer(stream: &mut TcpStream, state: &State, token: &str) -> io::Result<()> {
    let Some(request) = read_request(stream)? else {
        return Ok(());
    };
    let (status, body) = handle(&request, state, token);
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
}
