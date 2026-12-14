//! A client for another server's authentication and secure services: the
//! mirror image of `server.rs`, used for peering (`docs/peering.md`).
//!
//! Everything here is blocking-free in the sense that matters to the peer
//! manager: sockets are non-blocking and `pump` is the only place that waits,
//! for at most the time it is given.
//!
//! The handshake follows our own server's (verified against it by the tests
//! below). Whether another server (Revised) accepts the same forms is
//! assumed until the spike has been run: see `docs/peering.md`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use crate::crypto::{self, derive_key, payload_cipher};
use crate::prudp::*;
use crate::rmc::{Reader, Request, Writer};
use crate::server::{
    pack, unpack, MAX_FRAGMENT, MAX_MESSAGE, PROTOCOL_AUTHENTICATION, PROTOCOL_SECURE,
    RESEND_AFTER, RESEND_TRIES, RESULT_OK,
};

/// The ends our packets name, as in a real game's.
const SOURCE: u8 = 0x3f;
const DESTINATION: u8 = 0x31;

/// How long a call waits for its answer before the connection is dropped.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the handshake waits for each answer.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
/// A ping this often keeps the server from dropping an idle connection (a
/// game pings about every 10 s).
const PING_EVERY: Duration = Duration::from_secs(10);
/// Packets that arrive ahead of the next expected one are kept this far.
const MAX_AHEAD: u16 = 64;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The other end did not answer in time or went away.
    Timeout(&'static str),
    /// The server answered with an error code.
    Refused(u32),
    /// An answer that did not have the layout expected.
    Malformed(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(error) => write!(f, "{error}"),
            Error::Timeout(what) => write!(f, "{what} timed out"),
            Error::Refused(code) => write!(f, "refused with {code:#x}"),
            Error::Malformed(what) => write!(f, "unexpected {what}"),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error)
    }
}

/// A call the server made to us (a notification, a probe request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub protocol: u8,
    pub method: u32,
    pub parameters: Vec<u8>,
}

struct Unacked {
    datagram: Vec<u8>,
    sent: Instant,
    tries: u8,
}

/// The answer to one of our calls.
type Answer = Result<Vec<u8>, u32>;

/// One PRUDP connection, as the client end.
pub struct Link {
    socket: UdpSocket,
    server: SocketAddr,
    session: u8,
    /// What our packets are signed with (the server's signature).
    signature: [u8; 4],
    /// What the server signs its packets to us with (ours).
    own_signature: [u8; 4],
    /// The sequence ID of our last DATA packet.
    sequence: u16,
    /// The sequence ID of the next DATA packet from the server.
    expected: u16,
    ahead: HashMap<u16, Packet>,
    fragments: Vec<u8>,
    unacked: BTreeMap<u16, Unacked>,
    next_call: u32,
    answers: HashMap<u32, Answer>,
    incoming: VecDeque<Incoming>,
    last_ping: Instant,
    closed: bool,
}

impl Link {
    /// Handshakes with `server`: SYN, then CONNECT with `payload`. Returns the
    /// link and the body the server answered CONNECT with (after the 4
    /// signature bytes).
    pub fn connect(server: SocketAddr, payload: &[u8]) -> Result<(Self, Vec<u8>), Error> {
        let bind = if server.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(bind)?;
        socket.set_nonblocking(true)?;
        let session = crypto::random::<1>()[0];
        let own_signature: [u8; 4] = crypto::random();
        let mut link = Link {
            socket,
            server,
            session,
            signature: [0; 4],
            own_signature,
            sequence: 1,
            expected: 1,
            ahead: HashMap::new(),
            fragments: Vec::new(),
            unacked: BTreeMap::new(),
            next_call: 0,
            answers: HashMap::new(),
            incoming: VecDeque::new(),
            last_ping: Instant::now(),
            closed: false,
        };
        let syn = Packet {
            source: SOURCE,
            destination: DESTINATION,
            kind: TYPE_SYN,
            flags: FLAG_NEED_ACK,
            session,
            signature: [0; 4],
            sequence: 0,
            body: vec![0; 4],
        };
        let reply = link.handshake(&syn, TYPE_SYN)?;
        link.signature = reply
            .body
            .get(..4)
            .and_then(|b| b.try_into().ok())
            .ok_or(Error::Malformed("SYN answer"))?;
        let mut body = own_signature.to_vec();
        body.extend_from_slice(payload);
        let connect = Packet {
            kind: TYPE_CONNECT,
            flags: FLAG_RELIABLE | FLAG_NEED_ACK,
            signature: link.signature,
            sequence: 1,
            body,
            ..syn
        };
        let reply = link.handshake(&connect, TYPE_CONNECT)?;
        let rest = reply.body.get(4..).unwrap_or_default().to_vec();
        Ok((link, rest))
    }

    /// Sends `packet` until its acknowledgement of `kind` comes.
    fn handshake(&mut self, packet: &Packet, kind: u8) -> Result<Packet, Error> {
        let datagram = packet.encode();
        for _ in 0..3 {
            self.socket.send_to(&datagram, self.server)?;
            let deadline = Instant::now() + HANDSHAKE_TIMEOUT / 3;
            while Instant::now() < deadline {
                if let Some(reply) = self.receive_one()? {
                    if reply.kind == kind && reply.flags & FLAG_ACK != 0 {
                        return Ok(reply);
                    }
                    continue;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Err(Error::Timeout("handshake"))
    }

    fn receive_one(&mut self) -> Result<Option<Packet>, Error> {
        let mut buffer = [0; 2048];
        loop {
            match self.socket.recv_from(&mut buffer) {
                Ok((length, from)) => {
                    if from != self.server {
                        continue;
                    }
                    // A damaged datagram is not worth failing for.
                    if let Ok(mut packet) = Packet::parse(&buffer[..length]) {
                        strip_size(&mut packet);
                        return Ok(Some(packet));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                // An ICMP error about an earlier send: the next packet will
                // fail or time out if the server is really gone.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Sends a call and waits for its answer, handling everything else that
    /// arrives meanwhile. The data of a success, or the code of a refusal.
    pub fn call(&mut self, protocol: u8, method: u32, parameters: &[u8]) -> Result<Vec<u8>, Error> {
        self.call_within(protocol, method, parameters, CALL_TIMEOUT)
    }

    pub fn call_within(
        &mut self,
        protocol: u8,
        method: u32,
        parameters: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, Error> {
        if self.closed {
            return Err(Error::Timeout("closed connection"));
        }
        self.next_call = self.next_call.wrapping_add(1);
        let call = self.next_call;
        let message = Request {
            protocol,
            call,
            method,
            parameters: parameters.to_vec(),
        }
        .encode();
        self.send(&message)?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(answer) = self.answers.remove(&call) {
                return answer.map_err(Error::Refused);
            }
            if self.closed || Instant::now() >= deadline {
                // A call that is never answered would freeze a game; for us
                // it only means this connection is not worth keeping.
                self.closed = true;
                return Err(Error::Timeout("call"));
            }
            self.pump(Duration::from_millis(10))?;
        }
    }

    /// Splits a message into reliable DATA packets and keeps them until
    /// acknowledged.
    fn send(&mut self, message: &[u8]) -> Result<(), Error> {
        let parts: Vec<&[u8]> = message.chunks(MAX_FRAGMENT).collect();
        for (i, part) in parts.iter().enumerate() {
            self.sequence = self.sequence.wrapping_add(1);
            let fragment = if i + 1 == parts.len() { 0 } else { i + 1 };
            let mut body = vec![fragment as u8];
            body.extend(pack(part));
            let datagram = Packet {
                source: SOURCE,
                destination: DESTINATION,
                kind: TYPE_DATA,
                flags: FLAG_RELIABLE | FLAG_NEED_ACK,
                session: self.session,
                signature: self.signature,
                sequence: self.sequence,
                body,
            }
            .encode();
            self.socket.send_to(&datagram, self.server)?;
            self.unacked.insert(
                self.sequence,
                Unacked {
                    datagram,
                    sent: Instant::now(),
                    tries: 1,
                },
            );
        }
        Ok(())
    }

    fn reply(&self, to: &Packet, flags: u8, body: Vec<u8>) -> Packet {
        Packet {
            source: SOURCE,
            destination: DESTINATION,
            kind: to.kind,
            flags,
            session: self.session,
            signature: self.signature,
            sequence: to.sequence,
            body,
        }
    }

    /// Handles what arrives for at most `wait`, resends what is overdue and
    /// pings when idle. Returns whether anything arrived.
    pub fn pump(&mut self, wait: Duration) -> Result<bool, Error> {
        let deadline = Instant::now() + wait;
        let mut any = false;
        loop {
            while let Some(packet) = self.receive_one()? {
                any = true;
                self.handle(&packet)?;
            }
            self.maintain()?;
            if any || Instant::now() >= deadline {
                return Ok(any);
            }
            std::thread::sleep(Duration::from_millis(2).min(wait));
        }
    }

    fn maintain(&mut self) -> Result<(), Error> {
        let now = Instant::now();
        let mut lost = false;
        for unacked in self.unacked.values_mut() {
            if now.saturating_duration_since(unacked.sent) < RESEND_AFTER {
                continue;
            }
            if unacked.tries >= RESEND_TRIES {
                lost = true;
                break;
            }
            unacked.tries += 1;
            unacked.sent = now;
            self.socket.send_to(&unacked.datagram, self.server)?;
        }
        if lost {
            self.closed = true;
        }
        if now.saturating_duration_since(self.last_ping) >= PING_EVERY {
            self.last_ping = now;
            let ping = Packet {
                source: SOURCE,
                destination: DESTINATION,
                kind: TYPE_PING,
                flags: FLAG_NEED_ACK,
                session: self.session,
                signature: self.signature,
                sequence: 0,
                body: Vec::new(),
            };
            self.socket.send_to(&ping.encode(), self.server)?;
        }
        Ok(())
    }

    fn handle(&mut self, packet: &Packet) -> Result<(), Error> {
        // Only the server's own signature is accepted: anything else on this
        // port is not from it.
        if packet.kind != TYPE_SYN && packet.signature != self.own_signature {
            return Ok(());
        }
        if packet.flags & FLAG_ACK != 0 {
            if packet.kind == TYPE_DATA {
                self.unacked.remove(&packet.sequence);
            }
            return Ok(());
        }
        match packet.kind {
            TYPE_PING => {
                let ack = self.reply(packet, FLAG_ACK, Vec::new());
                self.socket.send_to(&ack.encode(), self.server)?;
            }
            TYPE_DISCONNECT => {
                let ack = self.reply(packet, FLAG_ACK, Vec::new());
                self.socket.send_to(&ack.encode(), self.server)?;
                self.closed = true;
            }
            TYPE_DATA => self.receive(packet)?,
            _ => {}
        }
        Ok(())
    }

    fn acknowledge(&self, packet: &Packet) -> Result<(), Error> {
        let fragment = packet.body.first().copied().unwrap_or(0);
        let ack = self.reply(packet, FLAG_ACK, vec![fragment]);
        self.socket.send_to(&ack.encode(), self.server)?;
        Ok(())
    }

    /// Hands DATA packets on in the order they were sent.
    fn receive(&mut self, packet: &Packet) -> Result<(), Error> {
        let ahead = packet.sequence.wrapping_sub(self.expected);
        self.acknowledge(packet)?;
        if ahead == 0 {
            self.data(packet)?;
            self.expected = self.expected.wrapping_add(1);
            while let Some(next) = self.ahead.remove(&self.expected) {
                self.data(&next)?;
                self.expected = self.expected.wrapping_add(1);
            }
        } else if ahead <= MAX_AHEAD {
            self.ahead.insert(packet.sequence, packet.clone());
        }
        // Behind is a repeat of one already handled; acknowledging was enough.
        Ok(())
    }

    fn data(&mut self, packet: &Packet) -> Result<(), Error> {
        let Some((&fragment, payload)) = packet.body.split_first() else {
            return Ok(());
        };
        let Some(part) = unpack(&payload_cipher(payload)) else {
            return Ok(());
        };
        self.fragments.extend(part);
        if self.fragments.len() > MAX_MESSAGE {
            self.fragments.clear();
            return Ok(());
        }
        if fragment != 0 {
            return Ok(());
        }
        let message = std::mem::take(&mut self.fragments);
        self.message(&message)
    }

    fn message(&mut self, message: &[u8]) -> Result<(), Error> {
        if let Some(request) = Request::parse(message) {
            // Answered at once with nothing: the game's side of these (a
            // join notice, a probe request) is only an acknowledgement, and
            // an unanswered call may make the server drop us.
            let answer = request.success(&[]);
            self.send(&answer)?;
            self.incoming.push_back(Incoming {
                protocol: request.protocol,
                method: request.method,
                parameters: request.parameters,
            });
            return Ok(());
        }
        // An answer: protocol, success, then the call and method (success)
        // or the code and the call (error).
        let mut outer = Reader(message);
        let Some(mut body) = outer.buffer().map(Reader) else {
            return Ok(());
        };
        let (Some(_protocol), Some(success)) = (body.u8(), body.u8()) else {
            return Ok(());
        };
        if success == 1 {
            if let (Some(call), Some(_method)) = (body.u32(), body.u32()) {
                self.answers.insert(call, Ok(body.0.to_vec()));
            }
        } else if let (Some(code), Some(call)) = (body.u32(), body.u32()) {
            self.answers.insert(call, Err(code));
        }
        Ok(())
    }

    /// What the server asked of us since the last time.
    pub fn take_incoming(&mut self) -> Vec<Incoming> {
        self.incoming.drain(..).collect()
    }

    pub fn disconnect(&mut self) {
        if !self.closed {
            let packet = Packet {
                source: SOURCE,
                destination: DESTINATION,
                kind: TYPE_DISCONNECT,
                flags: FLAG_NEED_ACK,
                session: self.session,
                signature: self.signature,
                sequence: self.sequence.wrapping_add(1),
                body: Vec::new(),
            };
            let _ = self.socket.send_to(&packet.encode(), self.server);
        }
        self.closed = true;
    }
}

/// One signed-in session on a peer server.
pub struct PeerClient {
    link: Link,
    /// The PID the peer gave this name.
    pub pid: u32,
    /// What the peer says our station looks like to it, from `Register`.
    pub public_url: String,
}

/// PRUDP's "has size" flag: the packet carries its payload's length. Revised
/// sets it on everything it sends (verified live, 2026-12-14); ours never
/// does. The field sits after the fragment ID of DATA and after the 4
/// signature bytes of SYN and CONNECT answers.
const FLAG_HAS_SIZE: u8 = 0x8;

fn strip_size(packet: &mut Packet) {
    if packet.flags & FLAG_HAS_SIZE == 0 {
        return;
    }
    let at = match packet.kind {
        TYPE_DATA if packet.flags & FLAG_ACK == 0 => 1,
        TYPE_SYN | TYPE_CONNECT => 4,
        _ => return,
    };
    if packet.body.len() >= at + 2 {
        packet.body.drain(at..at + 2);
    }
}

/// The address and port inside a `prudp:/address=..;port=..` URL.
pub fn url_endpoint(url: &str) -> Option<(String, u16)> {
    let field = |name: &str| {
        url.split([':', ';'])
            .find_map(|part| part.strip_prefix(name))
            .map(|value| value.trim_start_matches('/').to_string())
    };
    Some((field("/address=")?, field("port=")?.parse().ok()?))
}

fn resolve(address: &str) -> Result<SocketAddr, Error> {
    address
        .to_socket_addrs()?
        .next()
        .ok_or(Error::Malformed("address"))
}

impl PeerClient {
    /// Signs `name` in on the peer at `auth_address` (`host:port`), connects
    /// to its secure server and registers `urls` as our stations. With
    /// `None` it does not register: the session is not a player others see.
    pub fn sign_in(
        auth_address: &str,
        name: &str,
        password: &str,
        urls: Option<&[String]>,
    ) -> Result<Self, Error> {
        let auth = resolve(auth_address)?;
        let (mut link, _) = Link::connect(auth, &[])?;
        let data = link.call(
            PROTOCOL_AUTHENTICATION,
            1,
            &Writer::default().string(name).0,
        )?;
        link.disconnect();
        let mut data = Reader(&data);
        let result = data.u32().ok_or(Error::Malformed("Login"))?;
        if result != RESULT_OK {
            return Err(Error::Refused(result));
        }
        let pid = data.u32().ok_or(Error::Malformed("Login"))?;
        let ticket = data.buffer().ok_or(Error::Malformed("Login ticket"))?;
        let url = data.string().ok_or(Error::Malformed("Login URL"))?;
        let ticket = crypto::open(&derive_key(password.as_bytes(), pid), ticket)
            .ok_or(Error::Malformed("ticket (wrong password?)"))?;
        let mut ticket = Reader(&ticket);
        let session_key = ticket.bytes(16).ok_or(Error::Malformed("ticket"))?;
        let _server_pid = ticket.u32().ok_or(Error::Malformed("ticket"))?;
        let internal = ticket.buffer().ok_or(Error::Malformed("ticket"))?;

        // The secure server is where the Login answer says, unless that is
        // not an address we could reach (a wildcard or loopback written by
        // a server that does not know its public address).
        let mut secure = url_endpoint(&url)
            .and_then(|(host, port)| resolve(&format!("{host}:{port}")).ok())
            .ok_or(Error::Malformed("secure server URL"))?;
        if secure.ip().is_unspecified() || secure.ip().is_loopback() && !auth.ip().is_loopback() {
            secure.set_ip(auth.ip());
        }

        let challenge = u32::from_le_bytes(crypto::random());
        let check = Writer::default().u32(pid).u32(1).u32(challenge);
        let raw = Writer::default()
            .buffer(internal)
            .buffer(&crypto::seal(session_key, &check.0))
            .0;
        // Whether the payload is wrapped like DATA is not known for every
        // server; ours takes both, so try the plain form and then the wrapped.
        let (mut link, _) = match Link::connect(secure, &raw) {
            Ok(connected) => connected,
            Err(Error::Timeout(_)) => Link::connect(secure, &pack(&raw))?,
            Err(error) => return Err(error),
        };
        let mut public_url = String::new();
        if let Some(urls) = urls {
            let mut parameters = Writer::default().u32(urls.len() as u32);
            for url in urls {
                parameters = parameters.string(url);
            }
            let data = link.call(PROTOCOL_SECURE, 1, &parameters.0)?;
            let mut data = Reader(&data);
            let result = data.u32().ok_or(Error::Malformed("Register"))?;
            if result != RESULT_OK {
                return Err(Error::Refused(result));
            }
            let _ = data.u32();
            public_url = data.string().unwrap_or_default();
        }
        Ok(PeerClient {
            link,
            pid,
            public_url,
        })
    }

    pub fn call(&mut self, protocol: u8, method: u32, parameters: &[u8]) -> Result<Vec<u8>, Error> {
        self.link.call(protocol, method, parameters)
    }

    /// A call that gives up sooner than `call` does.
    pub fn call_within(
        &mut self,
        protocol: u8,
        method: u32,
        parameters: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, Error> {
        self.link.call_within(protocol, method, parameters, timeout)
    }

    pub fn pump(&mut self, wait: Duration) -> Result<bool, Error> {
        self.link.pump(wait)
    }

    pub fn take_incoming(&mut self) -> Vec<Incoming> {
        self.link.take_incoming()
    }

    pub fn is_closed(&self) -> bool {
        self.link.is_closed()
    }

    pub fn disconnect(&mut self) {
        self.link.disconnect();
    }
}

/// An in-process pair of servers on loopback, for tests here and in `peer`.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::accounts::{Account, Accounts};
    use crate::server::{serve, Config, Server, Service};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// Any name signs in with the password `password`, as on Revised; PIDs
    /// are handed out in order of first sight.
    #[derive(Default)]
    pub struct Anyone(Mutex<Vec<String>>);

    impl Accounts for Anyone {
        fn by_name(&self, name: &str) -> Result<Option<Account>, String> {
            let mut names = self.0.lock().unwrap();
            let index = match names.iter().position(|n| n == name) {
                Some(index) => index,
                None => {
                    names.push(name.to_string());
                    names.len() - 1
                }
            };
            Ok(Some(Account::new(2000 + index as u32, "password")))
        }

        fn by_pid(&self, pid: u32) -> Result<Option<Account>, String> {
            let names = self.0.lock().unwrap();
            let known = pid >= 2000 && ((pid - 2000) as usize) < names.len();
            Ok(known.then(|| Account::new(pid, "password")))
        }
    }

    pub(crate) struct Loopback {
        pub auth: String,
        stop: Arc<AtomicBool>,
        threads: Vec<std::thread::JoinHandle<()>>,
        pub config: Arc<Config>,
    }

    impl Drop for Loopback {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for thread in self.threads.drain(..) {
                let _ = thread.join();
            }
        }
    }

    pub(crate) fn loopback(accounts: Arc<dyn Accounts>) -> Loopback {
        let auth = UdpSocket::bind("127.0.0.1:0").unwrap();
        let secure = UdpSocket::bind("127.0.0.1:0").unwrap();
        let config = Arc::new(Config {
            accounts,
            secure_address: "127.0.0.1".into(),
            secure_port: secure.local_addr().unwrap().port(),
            ticket_key: [7; 16],
            matchmaking: Mutex::default(),
            signed_out: Mutex::default(),
            closed: Mutex::default(),
            notifications: true,
            open_registration: false,
            capacity: 0,
            stop: Arc::new(AtomicBool::new(false)),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let address = auth.local_addr().unwrap().to_string();
        let mut threads = Vec::new();
        for (socket, service) in [(auth, Service::Authentication), (secure, Service::Secure)] {
            let server = Server::new(service, Arc::clone(&config));
            let stop = Arc::clone(&stop);
            threads.push(std::thread::spawn(move || {
                let _ = serve(socket, server, &stop);
            }));
        }
        Loopback {
            auth: address,
            stop,
            threads,
            config,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::sync::Arc;

    #[test]
    fn signs_in_and_registers_on_our_own_server() {
        let server = loopback(Arc::new(Anyone::default()));
        let urls = vec!["prudp:/address=10.0.0.9;port=9103;sid=15;type=3".to_string()];
        let mut client =
            PeerClient::sign_in(&server.auth, "Peer One", "password", Some(&urls)).unwrap();
        assert_eq!(client.pid, 2000);
        // Nobody else is signed in: the friends list is empty.
        let answer = client
            .call(
                crate::server::PROTOCOL_FRIENDS,
                10,
                &Writer::default().u8(1).u8(0).0,
            )
            .unwrap();
        assert_eq!(answer, 0u32.to_le_bytes());
        assert!(server
            .config
            .matchmaking
            .lock()
            .unwrap()
            .stations_of(2000)
            .is_some());
        client.disconnect();
    }

    #[test]
    fn a_wrong_password_is_not_accepted() {
        let server = loopback(Arc::new(Anyone::default()));
        let error = PeerClient::sign_in(&server.auth, "Peer One", "wrong", Some(&[]))
            .err()
            .expect("refused");
        assert!(matches!(error, Error::Malformed(_)), "{error}");
    }

    #[test]
    fn an_unanswered_connection_times_out() {
        // Nothing listens here.
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap().to_string();
        let error = PeerClient::sign_in(&address, "Peer One", "password", Some(&[]))
            .err()
            .expect("timed out");
        assert!(matches!(error, Error::Timeout(_)), "{error}");
    }

    #[test]
    fn a_size_field_is_taken_out_of_data_and_handshake_answers() {
        let mut data = Packet {
            source: 0x31,
            destination: 0x3f,
            kind: TYPE_DATA,
            flags: FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
            session: 1,
            signature: [0; 4],
            sequence: 1,
            body: vec![0, 3, 0, 9, 8, 7],
        };
        strip_size(&mut data);
        assert_eq!(data.body, [0, 9, 8, 7]);
        let mut connect = Packet {
            kind: TYPE_CONNECT,
            flags: FLAG_ACK | FLAG_HAS_SIZE,
            body: vec![1, 2, 3, 4, 0, 0],
            ..data
        };
        strip_size(&mut connect);
        assert_eq!(connect.body, [1, 2, 3, 4]);
    }

    #[test]
    fn url_endpoints_are_read() {
        assert_eq!(
            url_endpoint(
                "prudps:/address=203.0.113.5;port=31121;CID=1;PID=2;sid=1;stream=3;type=2"
            ),
            Some(("203.0.113.5".to_string(), 31121))
        );
        assert_eq!(url_endpoint("nonsense"), None);
    }
}
