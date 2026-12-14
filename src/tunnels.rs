//! `splitsecpclive tunnels`: both tunnels in a process of their own, so that a
//! restart of the lobby server leaves races running (a gap of a few seconds in
//! game-to-game traffic froze a guest when leaving its lobby, 2026-12-08).
//!
//! The lobby server tells it who is signed in and which sessions to record
//! over the control connection (`tunnelcontrol.rs`); it records the matches
//! itself. On `SIGTERM`/`SIGINT` or `splitsecpclive tunnels stop` it waits
//! for the races under way to end (at most `SPLITSECPC_TUNNELS_DRAIN`
//! seconds), then saves its players and ports and exits; a restart within
//! 5 minutes reopens them.
//!
//! Environment: `SPLITSECPC_DATABASE`, `SPLITSECPC_RACE_TUNNEL` (the IPv4
//! address players are told), `SPLITSECPC_TUNNELS_CONTROL` (listen address,
//! default `0.0.0.0:9466`), `SPLITSECPC_TUNNELS_TOKEN`, `SPLITSECPC_METRICS`,
//! `SPLITSECPC_REPLAY_DIR`; for the patched-game tunnel `SPLITSECPC_TUNNEL=1`,
//! `SPLITSECPC_TUNNEL_ONLY`, `SPLITSECPC_TUNNEL_LISTEN` (default
//! `0.0.0.0:31122`), and `SPLITSECPC_LOBBY_API` with `SPLITSECPC_API_TOKEN` to
//! ask the lobby whether two players share a lobby.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::accounts::{Accounts, Database, TUNNELS_STATE};
use crate::metrics;
use crate::racetunnel::RaceTunnel;
use crate::server::{race_tunnel_ip, race_tunnel_port, serve_tunnel, switched_on, tunnels_token};
use crate::tunnel::VirtualAddress;
use crate::tunnelcontrol;

const DEFAULT_CONTROL: &str = "0.0.0.0:9466";
/// How long a stop waits for races to end, by default.
const DEFAULT_DRAIN: Duration = Duration::from_secs(600);
/// How long the lobby's answer about a pair is reused. The tunnel itself
/// keeps an approved pair for 30 minutes; this spares the lobby a question
/// for every datagram of a pair it refused, or while it is down.
const PAIR_ANSWER: Duration = Duration::from_secs(2);
const LOBBY_TIMEOUT: Duration = Duration::from_millis(300);

/// Set once, by a signal or a shutdown request; waited on without a timer.
#[derive(Default)]
struct Stop {
    stopped: Mutex<bool>,
    changed: Condvar,
    /// For the patched-game tunnel's loop, which already wakes twice a second.
    flag: AtomicBool,
}

impl Stop {
    fn request(&self) {
        self.flag.store(true, Ordering::Relaxed);
        *self.stopped.lock().expect("stop lock") = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let mut stopped = self.stopped.lock().expect("stop lock");
        while !*stopped {
            stopped = self.changed.wait(stopped).expect("stop lock");
        }
    }
}

pub fn run(database: &str) -> io::Result<()> {
    let accounts = Arc::new(Database::connect(database).map_err(io::Error::other)?);
    if let Ok(listen) = std::env::var("SPLITSECPC_METRICS") {
        let address = metrics::serve(listen.as_str())?;
        log_info!("Metrics on http://{address}/metrics");
    }
    let ip = race_tunnel_ip()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "SPLITSECPC_RACE_TUNNEL is needed for the tunnels",
        )
    })?;
    let token = tunnels_token()?;
    let mut tunnel = RaceTunnel::new(ip, race_tunnel_port());
    tunnel.set_accounts(Arc::clone(&accounts) as Arc<dyn Accounts>);
    if let Some(saved) = accounts
        .take_state_as(TUNNELS_STATE)
        .map_err(io::Error::other)?
    {
        match tunnel.restore(&saved) {
            Some(()) => log_info!(
                "Tunnels: restored {} players and {} ports",
                tunnel.players().len(),
                tunnel.ports()
            ),
            None => log_warn!("Tunnels: the saved state is damaged; it is discarded"),
        }
    }
    log_info!("Race tunnel on {ip}, from port {}", race_tunnel_port());
    let tunnel = Arc::new(Mutex::new(tunnel));

    let stop = Arc::new(Stop::default());
    let listen =
        std::env::var("SPLITSECPC_TUNNELS_CONTROL").unwrap_or_else(|_| DEFAULT_CONTROL.to_string());
    let stopping = Arc::clone(&stop);
    let address = tunnelcontrol::serve(
        &listen,
        token,
        Arc::clone(&tunnel),
        Arc::new(move || stopping.request()),
    )?;
    log_info!("Tunnels: control on {address}");
    #[cfg(unix)]
    {
        use signal_hook::consts::{SIGINT, SIGTERM};
        let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
        let stopping = Arc::clone(&stop);
        thread::spawn(move || {
            if signals.forever().next().is_some() {
                stopping.request();
            }
        });
    }

    if switched_on("SPLITSECPC_TUNNEL") {
        let listen = std::env::var("SPLITSECPC_TUNNEL_LISTEN")
            .unwrap_or_else(|_| "0.0.0.0:31122".to_string());
        let socket = UdpSocket::bind(&listen)?;
        let tunnel_only = switched_on("SPLITSECPC_TUNNEL_ONLY");
        let how = if tunnel_only { ", all traffic" } else { "" };
        log_info!("Tunnel for patched games on {listen}{how}");
        let lobby = LobbyApi::from_env();
        if lobby.is_none() {
            log_warn!(
                "Tunnels: no SPLITSECPC_LOBBY_API and SPLITSECPC_API_TOKEN, so no patched pair is ever allowed"
            );
        }
        let stopping = Arc::clone(&stop);
        thread::spawn(move || {
            let answers = RefCell::new(HashMap::new());
            let together = |a, b| {
                lobby
                    .as_ref()
                    .is_some_and(|lobby| lobby.together(&answers, a, b))
            };
            if let Err(error) = serve_tunnel(socket, &stopping.flag, tunnel_only, &together) {
                log_error!("Tunnel stopped: {error}");
            }
        });
    }

    stop.wait();
    drain(&tunnel);
    let mut tunnel = tunnel.lock().expect("tunnels lock");
    tunnel.finish_matches();
    accounts
        .save_state_as(TUNNELS_STATE, &tunnel.save())
        .map_err(io::Error::other)?;
    log_info!(
        "Tunnels: stopped; saved {} players and {} ports",
        tunnel.players().len(),
        tunnel.ports()
    );
    Ok(())
}

/// Waits until no race is under way, or the drain time is up. Each wait is
/// until the moment the last race would count as over; car traffic in the
/// meantime moves that moment, so it is looked at again then.
fn drain(tunnel: &Mutex<RaceTunnel>) {
    let limit = std::env::var("SPLITSECPC_TUNNELS_DRAIN")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .map_or(DEFAULT_DRAIN, Duration::from_secs);
    let deadline = Instant::now() + limit;
    let mut told = false;
    loop {
        let until = tunnel.lock().expect("tunnels lock").racing_until();
        let Some(until) = until else {
            return;
        };
        let now = Instant::now();
        if now >= deadline {
            log_warn!("Tunnels: stopping with a race still under way");
            return;
        }
        if !told {
            log_info!(
                "Tunnels: waiting for the races under way to end (at most {}s)",
                deadline.saturating_duration_since(now).as_secs()
            );
            told = true;
        }
        thread::sleep(until.min(deadline).saturating_duration_since(now));
    }
}

/// The lobby server's private API, for whether two patched games share a
/// lobby.
struct LobbyApi {
    address: String,
    token: String,
}

type PairAnswers = RefCell<HashMap<String, (bool, Instant)>>;

impl LobbyApi {
    fn from_env() -> Option<Self> {
        let address = std::env::var("SPLITSECPC_LOBBY_API").ok()?;
        let token = std::env::var("SPLITSECPC_API_TOKEN").ok()?;
        (!address.is_empty() && !token.is_empty()).then_some(LobbyApi { address, token })
    }

    fn together(
        &self,
        answers: &PairAnswers,
        a: (VirtualAddress, IpAddr),
        b: (VirtualAddress, IpAddr),
    ) -> bool {
        let query = format!("a={}&b={}", pair_part(a), pair_part(b));
        if let Some(&(answer, at)) = answers.borrow().get(&query) {
            if at.elapsed() < PAIR_ANSWER {
                return answer;
            }
        }
        let answer = match self.ask(&query) {
            Ok(answer) => answer,
            Err(error) => {
                log_warn!("Tunnels: the lobby could not say whether a pair may talk: {error}");
                false
            }
        };
        let mut answers = answers.borrow_mut();
        answers.retain(|_, (_, at)| at.elapsed() < PAIR_ANSWER);
        answers.insert(query, (answer, Instant::now()));
        answer
    }

    fn ask(&self, query: &str) -> io::Result<bool> {
        let address = self
            .address
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::other("the lobby API address does not resolve"))?;
        let mut stream = TcpStream::connect_timeout(&address, LOBBY_TIMEOUT)?;
        stream.set_read_timeout(Some(LOBBY_TIMEOUT))?;
        stream.set_write_timeout(Some(LOBBY_TIMEOUT))?;
        write!(
            stream,
            "GET /api/v1/tunnel-pair?{query} HTTP/1.1\r\nHost: lobby\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            self.token
        )?;
        let mut reply = String::new();
        stream.take(4096).read_to_string(&mut reply)?;
        if !reply.starts_with("HTTP/1.1 200") {
            return Err(io::Error::other(
                reply.lines().next().unwrap_or("no answer").to_string(),
            ));
        }
        Ok(reply.contains("\"pair\":true"))
    }
}

/// A patched game as the API's query names it: `10.254.x.y/real-ip`.
fn pair_part((virtual_address, ip): (VirtualAddress, IpAddr)) -> String {
    let [a, b, c, d] = virtual_address;
    format!("{a}.{b}.{c}.{d}/{ip}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_is_named_as_the_api_reads_it() {
        let part = pair_part(([10, 254, 3, 4], "198.51.100.7".parse().unwrap()));
        assert_eq!(part, "10.254.3.4/198.51.100.7");
    }

    #[test]
    fn a_stop_is_waited_for_without_a_timer() {
        let stop = Arc::new(Stop::default());
        let stopping = Arc::clone(&stop);
        let waiter = thread::spawn(move || stopping.wait());
        stop.request();
        waiter.join().unwrap();
        assert!(stop.flag.load(Ordering::Relaxed));
    }

    #[test]
    fn nothing_racing_means_no_wait() {
        let tunnel = Mutex::new(RaceTunnel::new("127.0.0.1".parse().unwrap(), 40400));
        let started = Instant::now();
        drain(&tunnel);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
