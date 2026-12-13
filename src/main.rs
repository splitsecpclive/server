#[macro_use]
extern crate splitsecpclive_protocol;

mod accounts;
mod aidrivers;
mod api;
mod classes;
mod fakestation;
mod health;
mod limits;
mod live;
mod matchmaking;
mod metrics;
mod migrate;
mod raceprotocol;
mod racetunnel;
mod replay;
mod roads;
mod sealed;
mod server;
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
  splitsecpclive relay <remote> [listen]  default: 127.0.0.1:31120
  splitsecpclive account <username> [-]   create or reset a game password;
                                          with -, read it from standard input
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
  SPLITSECPC_STANDIN   name for a fake third player in public lobbies
                       (default: an invisible zero-width space);
                       with SPLITSECPC_STANDIN_PEER=1 it is a real station
                       the server answers for (needs its own account)
  SPLITSECPC_STANDIN_NAME
                       the stand-in's name, overriding SPLITSECPC_STANDIN
                       (may be empty: the stand-in then shows with no name)
  SPLITSECPC_MAX_STANDIN_COUNT
                       maximum stand-in stations that may exist on the
                       server in total; unset is unlimited. At most two
                       join any one public lobby, allocated as needed
  SPLITSECPC_STANDIN_PEER
                       answer the stand-in as a peer station (needs
                       SPLITSECPC_STANDIN and the in-process race tunnel)";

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
    let account = accounts::Database::connect(&database_url())
        .and_then(|database| database.set_password(name, &password))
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
        ["health"] => health(&format!("127.0.0.1:{DEFAULT_PORT}")),
        ["health", address] => health(address),
        ["relay", remote] => relay::run(&format!("127.0.0.1:{DEFAULT_PORT}"), remote),
        ["relay", remote, listen] => relay::run(listen, remote),
        ["replay", file] => replay_csv(file, None),
        ["roads", "update"] => roads_update(),
        ["matches", "tracks"] => matches_tracks(),
        ["roads", "rebuild", track] => roads_rebuild(track),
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
