//! Health checks that depend on nothing but the server itself: the game's
//! opening packet, a SYN, is sent to both server ports, and each must answer
//! with a SYN-ACK. The SYN leaves no state behind (see `Server::handle`).
//!
//! `splitsecpclive health` runs it once (an exit status, for container
//! probes: the image has no shell), and `GET /health` on the metrics listener
//! runs it on request (for an uptime monitor).

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::prudp::{Packet, FLAG_ACK, TYPE_SYN};

/// The SYN the game opens with (a capture, `protocol/src/prudp.rs`).
const OPENING: [u8; 15] = [
    0x3f, 0x31, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x62,
];

/// How long each port has to answer.
const TIMEOUT: Duration = Duration::from_secs(1);

/// The authentication port `GET /health` checks, set by the server. A
/// process without one (the tunnels) is healthy while it answers at all.
static TARGET: OnceLock<SocketAddr> = OnceLock::new();

/// Where to check a server listening on `listen`: a wildcard address becomes
/// this machine's loopback.
pub fn target_for(listen: SocketAddr) -> SocketAddr {
    if listen.ip().is_unspecified() {
        SocketAddr::from((Ipv4Addr::LOCALHOST, listen.port()))
    } else {
        listen
    }
}

pub fn set_target(listen: SocketAddr) {
    let _ = TARGET.set(target_for(listen));
}

/// For `GET /health`: `None` is healthy, `Some` says what failed.
pub fn status() -> Option<String> {
    TARGET.get().and_then(|&target| check(target).err())
}

/// Checks the authentication port and the secure one above it.
pub fn check(authentication: SocketAddr) -> Result<(), String> {
    let mut secure = authentication;
    secure.set_port(authentication.port().wrapping_add(1));
    for (name, address) in [("authentication", authentication), ("secure", secure)] {
        answers(address).map_err(|error| format!("{name} server at {address}: {error}"))?;
    }
    Ok(())
}

fn answers(address: SocketAddr) -> io::Result<()> {
    // Bind on the same kind of address we probe (loopback for loopback),
    // and receive unconnected, filtering by source: a connected socket
    // silently drops anything not from the peer, and under load replies
    // were observed sent but never delivered to the connected socket
    // (the health test flaked ~1 run in 4 while the fake server logged
    // every SYN received and answered).
    let local: SocketAddr = if address.ip().is_loopback() {
        "127.0.0.1:0".parse().expect("an address")
    } else if address.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        "[::]:0".parse().expect("an address")
    };
    let socket = UdpSocket::bind(local)?;
    // Send the SYN again while waiting, in short slices: a single
    // datagram (or its answer) can be lost or delayed, and a health
    // probe should not report a healthy server unreachable for that.
    let deadline = Instant::now() + TIMEOUT;
    let mut buffer = [0; 512];
    loop {
        socket.send_to(&OPENING, address)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer"));
        }
        socket.set_read_timeout(Some(remaining.min(Duration::from_millis(100))))?;
        match socket.recv_from(&mut buffer) {
            Ok((length, from)) if from == address => {
                let reply = Packet::parse(&buffer[..length]).map_err(|error| {
                    io::Error::other(format!("an unreadable answer: {error:?}"))
                })?;
                if reply.kind != TYPE_SYN || reply.flags & FLAG_ACK == 0 {
                    return Err(io::Error::other("an answer other than a SYN-ACK"));
                }
                return Ok(());
            }
            // Not the answer we are waiting for (or a timeout): keep
            // waiting until the deadline.
            Ok(_) => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// Answers each SYN the way the server does.
    fn fake_server(answer: bool) -> SocketAddr {
        // Two ports in a row, as the server has; another test may hold the
        // one above a random port, so try again until both are free.
        let (authentication, secure, address) = (0..100)
            .find_map(|_| {
                let authentication = UdpSocket::bind("127.0.0.1:0").ok()?;
                let address = authentication.local_addr().ok()?;
                let mut above = address;
                above.set_port(address.port().checked_add(1)?);
                let secure = UdpSocket::bind(above).ok()?;
                Some((authentication, secure, address))
            })
            .expect("two free ports in a row");
        for socket in [authentication, secure] {
            thread::spawn(move || {
                let mut buffer = [0; 512];
                while let Ok((length, from)) = socket.recv_from(&mut buffer) {
                    // Ignore anything that is not a SYN, not die on it: a
                    // stray datagram must not silence the fake server.
                    let Ok(syn) = Packet::parse(&buffer[..length]) else {
                        continue;
                    };
                    if answer {
                        let reply = Packet {
                            source: syn.destination,
                            destination: syn.source,
                            flags: FLAG_ACK,
                            body: vec![1, 2, 3, 4],
                            ..syn
                        };
                        socket.send_to(&reply.encode(), from).unwrap();
                    }
                }
            });
        }
        address
    }

    #[test]
    fn the_opening_packet_is_a_syn() {
        let syn = Packet::parse(&OPENING).unwrap();
        assert_eq!(syn.kind, TYPE_SYN);
        assert_eq!(syn.encode(), OPENING, "round trip");
    }

    #[test]
    fn a_server_that_answers_both_ports_is_healthy() {
        assert_eq!(check(fake_server(true)), Ok(()));
    }

    #[test]
    fn a_silent_server_is_not() {
        let error = check(fake_server(false)).unwrap_err();
        assert!(error.contains("authentication server"), "{error}");
        assert!(error.contains("no answer"), "{error}");
    }

    #[test]
    fn a_wildcard_listener_is_checked_on_loopback() {
        let target = target_for("0.0.0.0:31120".parse().unwrap());
        assert_eq!(target, "127.0.0.1:31120".parse().unwrap());
    }
}
