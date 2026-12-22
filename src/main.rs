#[macro_use]
extern crate splitsecpclive_protocol;

mod accounts;
mod aidrivers;
mod api;
mod classes;
mod fakestation;
mod gates;
mod health;
mod hello;
mod limits;
mod live;
mod mapfeed;
mod matchmaking;
mod metrics;
mod migrate;
mod peer;
mod peerclient;
mod raceprotocol;
mod racetunnel;
mod replay;
mod roads;
mod sealed;
mod server;
mod standin_drive;
mod stats;
mod trace;
mod tunnel;
mod tunnelcontrol;
mod tunnels;

// The protocol code lives in `protocol/` and is shared with the tray app.
pub use splitsecpclive_protocol::{crypto, describe, is_transient, prudp, relay, rmc};

use std::io;
use std::process::ExitCode;

const DEFAULT_PORT: u16 = 31120;

const USAGE: &str = "Usage:
  splitsecpclive server [listen]          default: 0.0.0.0:31120
  splitsecpclive tunnels                  both tunnels in their own process, so
                                          races outlive a server restart (see
                                          src/tunnels.rs for its environment)
  splitsecpclive tunnels stop             ask it to stop after its races
  splitsecpclive health [address]         exit 0 if both server ports answer
                                          the game's opening packet; default
                                          127.0.0.1:31120
  splitsecpclive status [api-address]     one snapshot of the running
                                          server's lobbies and players
                                          (GET /api/v1/state on
                                          SPLITSECPC_API, default
                                          127.0.0.1:9470; needs
                                          SPLITSECPC_API_TOKEN). With a
                                          second argument raw, the JSON
                                          exactly as answered.
  splitsecpclive relay <remote> [listen]  default: 127.0.0.1:31120
  splitsecpclive account <username> [-]   create or reset a game password;
                                          with -, read it from standard input
  splitsecpclive peer-spike <address> <name> [password]
                                          sign in on another server as a client
                                          and print what it answers (peering)
  splitsecpclive migrate                  create or update the game database
  splitsecpclive replay <file> [cell]     decoded car frames as CSV;
                                          default cell 512, 0 for raw
  splitsecpclive roads update             fold every stored replay not yet in
                                          the road totals and rebuild those
                                          tracks' maps (needs the database and
                                          SPLITSECPC_REPLAY_DIR)
  splitsecpclive roads rebuild <track>    rebuild one track's map from its totals
  splitsecpclive matches tracks           give ended matches without a track
                                          the one their replay holds, then fold
                                          them as roads update does
  splitsecpclive roads build <track> <file.race|file.csv>...
                                          a map from files alone, as JSON
  splitsecpclive drive rebuild <track|all>
                                          compile track driving profiles for
                                          AI stand-ins from stored replays
                                          (needs the database and
                                          SPLITSECPC_REPLAY_DIR)

Addresses are host:port. The secure server uses the next port up.

Environment:
  SPLITSECPC_DATABASE  PostgreSQL connection string (default: local socket,
                       user and database splitsecpclive)
  SPLITSECPC_ADDRESS   address the game reaches the server at (default: 127.0.0.1)
  SPLITSECPC_METRICS   host:port to serve Prometheus metrics on (default: off;
                       keep it private)
  SPLITSECPC_API       host:port for the website's private API (default: off)
  SPLITSECPC_API_TOKEN the token that API requires (unset means off)
  SPLITSECPC_LOG       error, warn, info or debug (default: warn; debug in
                       debug builds)
  SPLITSECPC_TUNNELS   host:port of a tunnels process's control listener: the
                       server then leaves both tunnels to it (default: off)
  SPLITSECPC_TUNNELS_TOKEN
                       the token both sides share for that
  SPLITSECPC_PEERS     comma-separated [label=]host:port of peer servers
                       (Revised, Back on Air) to peer with; needs
                       SPLITSECPC_RACE_TUNNEL (default: off)
  SPLITSECPC_PEER_PASSWORD
                       their shared login password (default: password)
  SPLITSECPC_PEER_PASSWORD_<LABEL>
                       one peer's own password
  SPLITSECPC_PEER_RELAY_<LABEL>
                       host:port of that peer's Back on Air relay, so the
                       observer registers a virtual station and sees the
                       relay pool its patched clients use
  SPLITSECPC_PEER_ALLOWLIST
                       comma-separated account names that may trigger
                       peering; unset or empty allows every local account
  SPLITSECPC_RACE_TUNNEL_PORT
                       first race tunnel port (default: 31200)
  SPLITSECPC_STANDIN   enable a fake third player in public lobbies
                       (names always come from the fixed AI driver table,
                       one surname per stand-in)
  SPLITSECPC_MAX_STANDIN_COUNT
                       maximum stand-in stations that may exist on the
                       server in total; unset is unlimited. At most two
                       join any one public lobby, allocated as needed
  SPLITSECPC_STANDIN_PEER
                       answer the stand-in as a peer station; names still
                       come from the fixed AI driver table (one surname
                       each)
  SPLITSECPC_STANDIN_AI
                       clear the stand-in slot's human byte so the host
                       remaps it onto an AI driver (experiment)
  SPLITSECPC_STANDIN_INVITES
                       add a virtual Stand-in friend that accepts
                       private-lobby invites by adding a pooled stand-in;
                       fake stations are not listed as friends
                       (needs SPLITSECPC_STANDIN_PEER and a race tunnel)
  SPLITSECPC_SEAT_WARMER
                       pre-host public lobbies with server-chosen maps
                       using fake host stations; by default one for each
                       game mode, re-armed when a mode has no real public
                       lobby open (needs the race tunnel)
  SPLITSECPC_SEAT_WARMER_MODE
                       all (default: race, elimination and survival), or
                       one of race, elimination, survival
  SPLITSECPC_SEAT_WARMER_TRACK
                       fixed track id 0-14; unset picks the track of each
                       mode with the fewest folded road-map matches and
                       rotates idle seat warmers as new map data arrives
  SPLITSECPC_SEAT_WARMER_DIFFICULTY
                       AI difficulty 0-2 (default 1)
  SPLITSECPC_SEAT_WARMER_GRACE_SECS
                       how long the guest must stay after syncing before the
                       seat warmer leaves (default 4)";

fn spike(address: &str, name: &str, password: &str) -> io::Result<()> {
    peer::spike(address, name, password).map_err(|error| io::Error::other(error.to_string()))
}

/// Parses a hex string, as used by the captures and the tests.
fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

fn database_url() -> String {
    env("SPLITSECPC_DATABASE", accounts::DEFAULT_DATABASE)
}

fn account(name: &str, from_stdin: bool) -> io::Result<()> {
    let password = if from_stdin {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_string()
    } else {
        accounts::generate_password()
    };
    if password.is_empty() || password.len() > accounts::MAX_PASSWORD {
        return Err(io::Error::other("the password must be 1 to 16 characters"));
    }
    let database = accounts::Database::connect(&database_url()).map_err(io::Error::other)?;
    // New accounts must not take a name an AI car or a stand-in
    // publishes (the game and the website refuse those too); an
    // existing account keeps its name, so password resets still work
    // for accounts made before the reservation.
    if accounts::Accounts::by_name(&database, name)
        .map_err(io::Error::other)?
        .is_none()
        && !accounts::valid_name(name)
    {
        return Err(io::Error::other(accounts::name_refusal(name)));
    }
    let account = database
        .set_password(name, &password)
        .map_err(io::Error::other)?;
    println!("Account {name:?} (PID {}) saved.", account.pid);
    if !from_stdin {
        println!("Game password, shown only now: {password}");
    }
    Ok(())
}

fn server(listen: &str) -> io::Result<()> {
    trace::init();
    server::run(
        listen,
        &database_url(),
        &env("SPLITSECPC_ADDRESS", "127.0.0.1"),
    )
}

/// Checks that both server ports answer the game's opening packet.
fn health(address: &str) -> io::Result<()> {
    use std::net::ToSocketAddrs;
    let address = address
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other("no such address"))?;
    health::check(address).map_err(io::Error::other)?;
    println!("Healthy: both ports of {address} answer.");
    Ok(())
}

/// One operator snapshot from the running server's private API: every
/// registered player and open lobby at once (`GET /api/v1/state`).
/// `address` is the API's host:port; the token comes from
/// `SPLITSECPC_API_TOKEN`.
fn status(address: &str, raw: bool) -> io::Result<()> {
    use serde_json::Value;
    use std::io::{Read, Write};
    let token = std::env::var("SPLITSECPC_API_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            io::Error::other("SPLITSECPC_API_TOKEN is not set (run-local.ps1 uses 'test' locally)")
        })?;
    let mut stream = std::net::TcpStream::connect(address)
        .map_err(|error| io::Error::new(error.kind(), format!("{address}: {error}")))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    write!(
        stream,
        "GET /api/v1/state HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| io::Error::other("the API answered without a body"))?;
    let status_line = head.lines().next().unwrap_or_default();
    if !status_line.contains(" 200 ") {
        return Err(io::Error::other(format!(
            "the API at {address} answered {status_line}: {}",
            body.chars().take(200).collect::<String>()
        )));
    }
    let value: Value = serde_json::from_str(body)
        .map_err(|error| io::Error::other(format!("the API's answer is not JSON: {error}")))?;
    if raw {
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(io::Error::other)?
        );
        return Ok(());
    }
    fn text<'a>(field: &'a Value, key: &str) -> &'a str {
        field.get(key).and_then(Value::as_str).unwrap_or("")
    }
    fn number(field: &Value, key: &str) -> u64 {
        field.get(key).and_then(Value::as_u64).unwrap_or(0)
    }
    fn flag(field: &Value, key: &str) -> bool {
        field.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
    fn list<'a>(field: &'a Value, key: &str) -> &'a [Value] {
        field
            .get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    let players = list(&value, "players");
    let name_of = |pid: u64| {
        players
            .iter()
            .find(|player| number(player, "pid") == pid)
            .map(|player| text(player, "name"))
            .filter(|name| !name.is_empty())
            .unwrap_or("?")
    };
    println!("Players ({}):", players.len());
    for player in players {
        let stations = list(player, "stations");
        let station = stations
            .first()
            .and_then(Value::as_str)
            .map(|station| {
                if stations.len() > 1 {
                    format!("{station} (+{})", stations.len() - 1)
                } else {
                    station.to_string()
                }
            })
            .unwrap_or_default();
        let mut marks = String::new();
        if flag(player, "standin") {
            marks.push_str(" stand-in");
        }
        if let Some(peer) = player.get("peer").and_then(Value::as_u64) {
            marks.push_str(&format!(" peer {peer}"));
        }
        if flag(player, "tunnelled") {
            marks.push_str(" tunnelled");
        }
        println!(
            "  {:<7} {:<18} lobby={} {}{}",
            number(player, "pid"),
            text(player, "name"),
            player
                .get("lobby")
                .and_then(Value::as_u64)
                .map_or("-".to_string(), |lobby| lobby.to_string()),
            station,
            marks,
        );
    }
    let lobbies = list(&value, "lobbies");
    println!(
        "Lobbies ({}), newest {}:",
        lobbies.len(),
        number(&value, "newest_lobby")
    );
    for lobby in lobbies {
        let host = number(lobby, "host");
        let members: Vec<String> = list(lobby, "participants")
            .iter()
            .filter_map(Value::as_u64)
            .map(|pid| format!("{} {}", pid, name_of(pid)))
            .collect();
        let visibility = match lobby.get("public").and_then(Value::as_bool) {
            Some(true) => "public",
            Some(false) => "private",
            None => "?",
        };
        let state = lobby
            .get("settings")
            .and_then(Value::as_array)
            .and_then(|settings| settings.get(3))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        println!(
            "  #{} host {} ({}) {:?} {} {} state={} players: {}{}",
            number(lobby, "id"),
            host,
            name_of(host),
            text(lobby, "description"),
            visibility,
            text(lobby, "mode"),
            state,
            members.join(", "),
            lobby
                .get("match_id")
                .and_then(Value::as_str)
                .map_or(String::new(), |id| format!(" match={id}")),
        );
    }
    let invitations = list(&value, "invitations");
    if !invitations.is_empty() {
        println!("Invitations ({}):", invitations.len());
        for invitation in invitations {
            println!(
                "  lobby {} -> guest {} ({}) {:?}",
                number(invitation, "gathering"),
                number(invitation, "guest"),
                name_of(number(invitation, "guest")),
                text(invitation, "message"),
            );
        }
    }
    Ok(())
}

/// Asks the tunnels process at `SPLITSECPC_TUNNELS` to stop after its races.
fn tunnels_stop() -> io::Result<()> {
    let address = env("SPLITSECPC_TUNNELS", "127.0.0.1:9466");
    tunnelcontrol::request_shutdown(&address, &server::tunnels_token()?)
}

/// Writes a replay's decoded car frames as CSV, for track work. No packet,
/// address or station URL is printed.
fn replay_csv(path: &str, cell: Option<f32>) -> io::Result<()> {
    let path = std::path::Path::new(path);
    let replay = match cell {
        Some(cell) => replay::read_with_cell(path, cell),
        None => replay::read(path),
    }
    .map_err(io::Error::other)?;
    println!("match,time_ms,sender,car,x,y,z,steering,place,extra,clock,vx,vy,vz");
    for frame in replay.frames {
        println!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            replay.match_id,
            frame.time_ms,
            frame.sender,
            frame.object,
            frame.position[0],
            frame.position[1],
            frame.position[2],
            frame.steering,
            frame.place,
            frame.extra,
            frame.clock,
            frame.velocity[0],
            frame.velocity[1],
            frame.velocity[2]
        );
    }
    Ok(())
}

fn roads_update() -> io::Result<()> {
    let dir = std::env::var("SPLITSECPC_REPLAY_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| io::Error::other("SPLITSECPC_REPLAY_DIR is not set"))?;
    let database = accounts::Database::connect(&database_url()).map_err(io::Error::other)?;
    let tracks = roads::update(&database, std::path::Path::new(&dir)).map_err(io::Error::other)?;
    println!("Rebuilt the road maps of tracks {tracks:?}.");
    Ok(())
}

/// Gives ended matches without a track the one their replay says, then folds
/// them into the road maps. For races recorded before the tunnel read the
/// event a guest who joins late is sent.
fn matches_tracks() -> io::Result<()> {
    use crate::accounts::Accounts;
    let dir = std::env::var("SPLITSECPC_REPLAY_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| io::Error::other("SPLITSECPC_REPLAY_DIR is not set"))?;
    let dir = std::path::Path::new(&dir);
    let database = accounts::Database::connect(&database_url()).map_err(io::Error::other)?;
    let (mut found, mut none, mut missing) = (0, 0, 0);
    for (id, file) in database.untracked_replays().map_err(io::Error::other)? {
        if file.contains(['/', '\\']) || file.contains("..") {
            continue;
        }
        match replay::setup(&dir.join(&file)) {
            Ok(Some((mode, track))) => {
                database
                    .match_track(id, mode, track)
                    .map_err(io::Error::other)?;
                println!("Match {id}: mode {mode}, track {track}");
                found += 1;
            }
            Ok(None) => none += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing += 1,
            Err(error) => {
                eprintln!("Match {id}: {error}");
                none += 1;
            }
        }
    }
    println!("{found} given a track, {none} with none in the replay, {missing} replay files gone.");
    let tracks = roads::update(&database, dir).map_err(io::Error::other)?;
    println!("Rebuilt the road maps of tracks {tracks:?}.");
    Ok(())
}

fn roads_rebuild(track: &str) -> io::Result<()> {
    let track: i16 = track
        .parse()
        .map_err(|_| io::Error::other("the track is a number, 0 to 14"))?;
    let database = accounts::Database::connect(&database_url()).map_err(io::Error::other)?;
    let map = roads::rebuild(&database, track).map_err(io::Error::other)?;
    println!(
        "Track {track}: {} nodes, {} links from {} matches.",
        map.nodes.len(),
        map.links.len(),
        map.matches
    );
    Ok(())
}

fn drive_rebuild(target: &str) -> io::Result<()> {
    let dir = std::env::var("SPLITSECPC_REPLAY_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| io::Error::other("SPLITSECPC_REPLAY_DIR is not set"))?;
    let database = accounts::Database::connect(&database_url()).map_err(io::Error::other)?;
    let tracks: Vec<i16> = if target == "all" {
        (0..=14).collect()
    } else {
        vec![target
            .parse()
            .map_err(|_| io::Error::other("the track is a number, 0 to 14, or all"))?]
    };
    for track in tracks {
        match standin_drive::rebuild(&database, track, std::path::Path::new(&dir))
            .map_err(io::Error::other)?
        {
            Some(profile) => println!(
                "Track {track}: drive profile from {} replays, {} sectors.",
                profile.matches,
                profile.sectors.len()
            ),
            None => {
                println!("Track {track}: no drive profile (no road map or full-lap recording).")
            }
        }
    }
    Ok(())
}

fn roads_build(track: &str, files: &[&str]) -> io::Result<()> {
    let track: i16 = track
        .parse()
        .map_err(|_| io::Error::other("the track is a number, 0 to 14"))?;
    let mut totals = roads::Totals::default();
    for file in files {
        let replay = if file.ends_with(".csv") {
            roads::read_csv(&std::fs::read_to_string(file)?).map_err(io::Error::other)?
        } else {
            replay::read(std::path::Path::new(file))?
        };
        if !roads::has_full_lap(&replay) {
            eprintln!("{file}: skipped (no car completed a full lap)");
            continue;
        }
        totals.add(&roads::fold(&replay));
    }
    let map = roads::build(track, &totals);
    println!("{}", serde_json::to_string(&map).map_err(io::Error::other)?);
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["account", name] => account(name, false),
        ["account", name, "-"] => account(name, true),
        ["migrate"] => migrate::run(&database_url()).map_err(io::Error::other),
        ["server"] => server(&format!("0.0.0.0:{DEFAULT_PORT}")),
        ["server", listen] => server(listen),
        ["tunnels"] => tunnels::run(&database_url()),
        ["tunnels", "stop"] => tunnels_stop(),
        ["peer-spike", address, name] => spike(address, name, "password"),
        ["peer-spike", address, name, password] => spike(address, name, password),
        ["health"] => health(&format!("127.0.0.1:{DEFAULT_PORT}")),
        ["health", address] => health(address),
        ["status"] => status(&env("SPLITSECPC_API", "127.0.0.1:9470"), false),
        ["status", "raw"] => status(&env("SPLITSECPC_API", "127.0.0.1:9470"), true),
        ["status", address] => status(address, false),
        ["status", address, "raw"] => status(address, true),
        ["relay", remote] => relay::run(&format!("127.0.0.1:{DEFAULT_PORT}"), remote),
        ["relay", remote, listen] => relay::run(listen, remote),
        ["replay", file] => replay_csv(file, None),
        ["roads", "update"] => roads_update(),
        ["matches", "tracks"] => matches_tracks(),
        ["roads", "rebuild", track] => roads_rebuild(track),
        ["drive", "rebuild", target] => drive_rebuild(target),
        ["roads", "build", track, ref files @ ..] if !files.is_empty() => roads_build(track, files),
        ["replay", file, cell] => {
            replay_csv(file, Some(cell.parse().unwrap_or(replay::DEFAULT_CELL)))
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}
