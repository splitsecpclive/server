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

pub fn run(listen: &str, remote: &str) -> io::Result<()> {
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
    log_info!("Relaying {} -> {remote}", local.local_addr()?);
    log_info!("Relaying {} -> {secure_remote}", secure.local_addr()?);
    thread::spawn(move || {
        if let Err(error) = forward(secure, secure_remote) {
            log_error!("Secure relay stopped: {error}");
        }
    });
    forward(local, remote)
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

fn forward(local: UdpSocket, remote: SocketAddr) -> io::Result<()> {
    let local = Arc::new(local);
    let mut sessions: HashMap<SocketAddr, Session> = HashMap::new();
    let mut buffer = [0; 65535];
    loop {
        let (length, client) = match local.recv_from(&mut buffer) {
            Ok(received) => received,
            Err(error) if is_transient(&error) => continue,
            Err(error) => return Err(error),
        };
        sessions.retain(|_, session| {
            let waiting = *session.waiting.lock().unwrap();
            let keep = !session.replies.is_finished()
                && waiting.is_none_or(|at| at.elapsed() < UNANSWERED);
            if !keep {
                session.alive.store(false, Ordering::Relaxed);
            }
            keep
        });
        if sessions.len() >= MAX_SESSIONS && !sessions.contains_key(&client) {
            retire_oldest(&mut sessions);
        }
        let session = match sessions.entry(client) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                log_info!("New client {client}");
                entry.insert(open(Arc::clone(&local), client, remote)?)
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
            sessions.remove(&client);
        }
    }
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
fn retire_oldest(sessions: &mut HashMap<SocketAddr, Session>) {
    let oldest = sessions
        .iter()
        .min_by_key(|(_, session)| *session.last_sent.lock().unwrap())
        .map(|(client, _)| *client);
    if let Some(client) = oldest {
        if let Some(session) = sessions.remove(&client) {
            session.alive.store(false, Ordering::Relaxed);
            log_info!("Client {client} dropped: too many at once");
        }
    }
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
        thread::spawn(move || forward(local, remote));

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
}
