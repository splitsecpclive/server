#[macro_use]
extern crate splitsecpclive_protocol;

mod accounts;
mod api;
mod limits;
mod matchmaking;
mod metrics;
mod migrate;
mod raceprotocol;
mod racetunnel;
mod replay;
mod server;
mod stats;
mod tunnel;

// The protocol code lives in `protocol/` and is shared with the tray app.
pub use splitsecpclive_protocol::{crypto, describe, is_transient, prudp, relay, rmc};

use std::io;
use std::process::ExitCode;

const DEFAULT_PORT: u16 = 31120;

const USAGE: &str = "Usage:
  splitsecpclive server [listen]          default: 0.0.0.0:31120
  splitsecpclive relay <remote> [listen]  default: 127.0.0.1:31120
  splitsecpclive account <username> [-]   create or reset a game password;
                                          with -, read it from standard input
  splitsecpclive migrate                  create or update the game database
  splitsecpclive replay <file> [cell]     decoded car frames as CSV;
                                          default cell 512, 0 for raw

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
                       debug builds)";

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
    server::run(
        listen,
        &database_url(),
        &env("SPLITSECPC_ADDRESS", "127.0.0.1"),
    )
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["account", name] => account(name, false),
        ["account", name, "-"] => account(name, true),
        ["migrate"] => migrate::run(&database_url()).map_err(io::Error::other),
        ["server"] => server(&format!("0.0.0.0:{DEFAULT_PORT}")),
        ["server", listen] => server(listen),
        ["relay", remote] => relay::run(&format!("127.0.0.1:{DEFAULT_PORT}"), remote),
        ["relay", remote, listen] => relay::run(listen, remote),
        ["replay", file] => replay_csv(file, None),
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
