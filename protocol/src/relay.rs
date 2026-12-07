//! Forwards UDP datagrams between local game instances and a remote server.

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::describe::{self, Seen};
use crate::is_transient;

/// A client that hears nothing from either side for this long is forgotten.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// A client sending this long without a reply gets a new socket: ours is tied
/// to the address this machine had when it was opened. The game pings every 10 s.
const UNANSWERED: Duration = Duration::from_secs(15);

/// The most clients relayed at once. Each one holds a socket and a thread, and
/// the port range is finite; beyond this, the least recently heard is dropped.
const MAX_SESSIONS: usize = 512;

/// How often a reply thread looks whether its session was retired, instead of
/// sitting in `recv` for the whole idle timeout and holding the socket.
const RELEASE_CHECK: Duration = Duration::from_secs(1);

struct Session {
    upstream: Arc<UdpSocket>,
    last_sent: Arc<std::sync::Mutex<Instant>>,
    replies: JoinHandle<()>,
    /// Since when something sent has had no reply.
    waiting: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Cleared when the session leaves the map, so its socket is freed now.
    alive: Arc<AtomicBool>,
}

/// Ends a relay started with [`run_until`]. Clones share one signal.
#[derive(Clone, Default)]
pub struct Stop(Arc<StopState>);

#[derive(Default)]
struct StopState {
    stopped: AtomicBool,
    /// The relay's own sockets, woken with an empty datagram when it stops.
    bound: std::sync::Mutex<Vec<SocketAddr>>,
}

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ends the relay: its listening threads are woken at once instead of
    /// waiting for the next packet, and `run_until` returns once its sockets
    /// are closed, so the ports can be bound again.
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        for address in self.0.bound.lock().unwrap().iter() {
            wake(*address);
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::SeqCst)
    }

    fn bound(&self, address: SocketAddr) {
        self.0.bound.lock().unwrap().push(address);
        // Stopped while this socket was being bound: nothing else will wake it.
        if self.is_stopped() {
            wake(address);
        }
    }
}

/// An empty datagram to a socket of ours, so that its `recv_from` returns.
fn wake(mut address: SocketAddr) {
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let bind = if address.is_ipv4() {
        "127.0.0.1:0"
    } else {
        "[::1]:0"
    };
    if let Err(error) = UdpSocket::bind(bind).and_then(|socket| socket.send_to(&[], address)) {
        log_warn!("Waking the relay on {address} failed: {error}");
    }
}

/// Relays until the process ends.
pub fn run(listen: &str, remote: &str) -> io::Result<()> {
    run_until(listen, remote, &Stop::new())
}

/// Relays until `stop` is stopped, then returns `Ok` with every socket closed.
pub fn run_until(listen: &str, remote: &str, stop: &Stop) -> io::Result<()> {
    let remote = remote
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "remote did not resolve"))?;
    let listen_address = listen
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "listen address did not resolve"))?;
    // The secure server is one port up from the authentication server.
    let next = |mut address: SocketAddr| {
        address.set_port(address.port().wrapping_add(1));
        address
    };
    // Forwarding to ourselves would feed every packet back in as a new client,
    // opening a socket each time until the port range is gone. Checked before
    // binding, so a self relay fails the same way whether or not the ports are
    // free.
    if points_at_itself(remote, listen_address)
        || points_at_itself(next(remote), next(listen_address))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to relay {listen_address} to itself; set the server's address"),
        ));
    }
    let local = UdpSocket::bind(listen_address)?;
    let local_address = local.local_addr()?;
    let secure = UdpSocket::bind(next(local_address))?;
    let secure_remote = next(remote);
    stop.bound(local_address);
    stop.bound(secure.local_addr()?);
    log_info!("Relaying {} -> {remote}", local.local_addr()?);
    log_info!("Relaying {} -> {secure_remote}", secure.local_addr()?);
    let secure_stop = stop.clone();
    let secure_thread = thread::spawn(move || {
        if let Err(error) = forward(secure, secure_remote, &secure_stop) {
            log_error!("Secure relay stopped: {error}");
        }
    });
    let result = forward(local, remote, stop);
    if result.is_err() {
        // The secure side would otherwise go on alone, holding its port.
        stop.stop();
    }
    let _ = secure_thread.join();
    result
}

/// Whether a packet sent to `target` would come back to `bound`.
fn points_at_itself(target: SocketAddr, bound: SocketAddr) -> bool {
    target.port() == bound.port()
        && (bound.ip().is_unspecified()
            || target.ip() == bound.ip()
            || (bound.ip().is_loopback() && target.ip().is_unspecified()))
}

/// One line for each packet that says something.
fn report(from: &str, datagram: &[u8]) {
    match describe::datagram(datagram) {
        Some(Seen::Known(words)) => log_info!("{from}: {words}"),
        Some(Seen::Unknown(what)) => log_warn!("{from}: unknown {what}"),
        Some(Seen::Poll) | None => {}
    }
}

fn forward(local: UdpSocket, remote: SocketAddr, stop: &Stop) -> io::Result<()> {
    let local = Arc::new(local);
    let mut sessions: HashMap<SocketAddr, Session> = HashMap::new();
    // Reply threads of sessions let go, kept to be waited for when stopping.
    let mut retiring: Vec<JoinHandle<()>> = Vec::new();
    let mut buffer = [0; 65535];
    let result = loop {
        let received = local.recv_from(&mut buffer);
        if stop.is_stopped() {
            break Ok(());
        }
        let (length, client) = match received {
            Ok(received) => received,
            Err(error) if is_transient(&error) => continue,
            Err(error) => break Err(error),
        };
        retiring.retain(|replies| !replies.is_finished());
        let done = sessions.extract_if(|_, session| {
            let waiting = *session.waiting.lock().unwrap();
            session.replies.is_finished() || waiting.is_some_and(|at| at.elapsed() >= UNANSWERED)
        });
        retiring.extend(done.map(|(_, session)| retire(session)));
        if sessions.len() >= MAX_SESSIONS && !sessions.contains_key(&client) {
            retiring.extend(retire_oldest(&mut sessions));
        }
        let session = match sessions.entry(client) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                log_info!("New client {client}");
                match open(Arc::clone(&local), client, remote) {
                    Ok(session) => entry.insert(session),
                    Err(error) => break Err(error),
                }
            }
        };
        report("Game", &buffer[..length]);
        *session.last_sent.lock().unwrap() = Instant::now();
        session
            .waiting
            .lock()
            .unwrap()
            .get_or_insert_with(Instant::now);
        if let Err(error) = session.upstream.send(&buffer[..length]) {
            log_warn!("Send to {remote} failed: {error}");
            // The network may have changed: the next packet gets a new socket.
            retiring.extend(sessions.remove(&client).map(retire));
        }
    };
    // The reply threads hold the listening socket too: it is only closed, and
    // its port free again, once they are gone (within `RELEASE_CHECK`).
    retiring.extend(sessions.into_values().map(retire));
    for replies in retiring {
        let _ = replies.join();
    }
    result
}

/// Tells a session's reply thread to end; it frees its sockets within
/// `RELEASE_CHECK`.
fn retire(session: Session) -> JoinHandle<()> {
    session.alive.store(false, Ordering::Relaxed);
    session.replies
}

fn open(local: Arc<UdpSocket>, client: SocketAddr, remote: SocketAddr) -> io::Result<Session> {
    let bind = if remote.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let upstream = UdpSocket::bind(bind)?;
    upstream.connect(remote)?;
    upstream.set_read_timeout(Some(RELEASE_CHECK))?;
    let upstream = Arc::new(upstream);
    let last_sent = Arc::new(std::sync::Mutex::new(Instant::now()));

    let waiting = Arc::new(std::sync::Mutex::new(None));
    let answered = Arc::clone(&waiting);
    let (receiver, sent) = (Arc::clone(&upstream), Arc::clone(&last_sent));
    let alive = Arc::new(AtomicBool::new(true));
    let released = Arc::clone(&alive);
    let replies = thread::spawn(move || {
        let mut buffer = [0; 65535];
        loop {
            if !released.load(Ordering::Relaxed) {
                break;
            }
            match receiver.recv(&mut buffer) {
                Ok(length) => {
                    *answered.lock().unwrap() = None;
                    report("Server", &buffer[..length]);
                    if let Err(error) = local.send_to(&buffer[..length], client) {
                        log_warn!("Send to {client} failed: {error}");
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if sent.lock().unwrap().elapsed() >= IDLE_TIMEOUT {
                        break;
                    }
                }
                // The remote being down is reported here; the game will retry.
                Err(error) if is_transient(&error) => log_warn!("{remote}: {error}"),
                Err(error) => {
                    log_error!("Receiving for {client} failed: {error}");
                    break;
                }
            }
        }
        log_info!("Client {client} closed");
    });

    Ok(Session {
        upstream,
        last_sent,
        replies,
        waiting,
        alive,
    })
}

/// Drops the client that has gone quiet longest, freeing its socket now.
fn retire_oldest(sessions: &mut HashMap<SocketAddr, Session>) -> Option<JoinHandle<()>> {
    let client = sessions
        .iter()
        .min_by_key(|(_, session)| *session.last_sent.lock().unwrap())
        .map(|(client, _)| *client)?;
    let session = sessions.remove(&client)?;
    log_info!("Client {client} dropped: too many at once");
    Some(retire(session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_relay_that_points_at_itself() {
        let loopback: SocketAddr = "127.0.0.1:31120".parse().unwrap();
        let any: SocketAddr = "0.0.0.0:31120".parse().unwrap();
        let lan: SocketAddr = "192.168.3.30:31120".parse().unwrap();
        assert!(points_at_itself(loopback, loopback));
        assert!(points_at_itself(loopback, any));
        assert!(points_at_itself(any, loopback));
        assert!(!points_at_itself(lan, loopback));
        assert!(!points_at_itself(
            loopback,
            "127.0.0.1:31121".parse().unwrap()
        ));
    }

    #[test]
    fn refuses_to_relay_to_itself() {
        let address = "127.0.0.1:31120";
        let error = run(address, address).expect_err("a self relay must be refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn forwards_both_ways_keeping_clients_apart() {
        let timeout = Some(Duration::from_secs(5));
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(timeout).unwrap();
        let local = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay = local.local_addr().unwrap();
        let remote = server.local_addr().unwrap();
        thread::spawn(move || forward(local, remote, &Stop::new()));

        let clients = [b"one", b"two"].map(|name| {
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client.set_read_timeout(timeout).unwrap();
            client.send_to(name, relay).unwrap();
            (client, name)
        });
        let mut buffer = [0; 16];
        for _ in &clients {
            let (length, peer) = server.recv_from(&mut buffer).unwrap();
            server.send_to(&buffer[..length], peer).unwrap();
        }
        for (client, name) in &clients {
            let (length, from) = client.recv_from(&mut buffer).unwrap();
            assert_eq!((&buffer[..length], from), (&name[..], relay));
        }
    }

    #[test]
    fn stops_and_frees_its_ports() {
        let timeout = Some(Duration::from_secs(5));
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(timeout).unwrap();
        let remote = server.local_addr().unwrap().to_string();
        // Two free ports in a row, for the relay and its secure side.
        let port = (40000..60000)
            .step_by(2)
            .find(|port| {
                UdpSocket::bind(("127.0.0.1", *port)).is_ok()
                    && UdpSocket::bind(("127.0.0.1", port + 1)).is_ok()
            })
            .unwrap();
        let listen = format!("127.0.0.1:{port}");
        let stop = Stop::new();
        let relay = {
            let (listen, stop) = (listen.clone(), stop.clone());
            thread::spawn(move || run_until(&listen, &remote, &stop))
        };
        // A client, so that a reply thread holds the socket too.
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut buffer = [0; 16];
        loop {
            client.send_to(b"hello", &listen).unwrap();
            server
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            if server.recv_from(&mut buffer).is_ok() {
                break;
            }
        }
        stop.stop();
        relay
            .join()
            .unwrap()
            .expect("a stopped relay ends without an error");
        UdpSocket::bind(&listen).expect("the port is free again");
        UdpSocket::bind(("127.0.0.1", port + 1)).expect("the secure port is free again");
    }
}
