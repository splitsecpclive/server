//! A station that is not a game: the server's stand-in speaking the peer
//! protocol (PRUDP + NetZ) as a third player would, so real games count it
//! as a peer without a third copy running. Format: `docs/race-protocol.md`
//! ("Peer sessions", "NetZ packets", "Joining, starting and finishing").
//!
//! Each pair of stations has one logical PRUDP connection whose packets
//! carry the sender's session ID and signature (both sides run the
//! SYN/CONNECT handshake towards each other, as captured). Reliable
//! sequence numbers run per sender across both handshakes; ACKs echo the
//! acknowledged sequence on the acker's own session ID.
//!
//! Seen from real third and fourth stations (four-station capture
//! 125649 and the three-station lobby around it, 2026-12-14): station
//! handles are `0x00C0000N`, N being the host's station number for the
//! joiner (the ver-01 mapping names it); the host numbers stations
//! globally and lists every other station with its URLs, so a lobby
//! with two real guests has station 4 joining 1, 2 and 3. The clock
//! packet's Flags are not a station bit: `0x043C` is a SyncRequest and
//! `0x083C` a SyncResponse in every capture, from every station (the
//! host answers with `0x083C`, stations 2, 3 and 4 ask with `0x043C`).
//! The method ID is likewise fixed by the class (AdjustTime 11,
//! SyncRequest 12, SyncResponse 13, from the retail executable).
//! Object-ID blocks are granted, not derived from the station number:
//! the host's 21 IDGenerator (class 5) objects answer each joiner with
//! `m_oMasterRange` (dataset 1: start, size 0x3FFFFE) and the start's
//! high byte is the 0x100 slice the station owns - station 3 held block
//! 1 and station 4 block 3 in that capture, while (station - 1) would
//! have said 2 and 3. Our own objects use the granted block; the clock
//! target keeps the captured per-session numbering
//! `(station - 1) << 8`, which is what a real guest accepted live.
//! Everything else is copied from captures (matches 155 to 171, 268,
//! 279 and the four-station lobby through the race tunnel).

mod host_race;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::accounts::Accounts;
use crate::classes::*;
use crate::prudp::{checksum_with, FLAG_ACK, FLAG_NEED_ACK, FLAG_RELIABLE};
use crate::rmc::Reader;

const SRC: u8 = 0x11;
const DST: u8 = 0x11;
const SYN: u8 = 0;
const CONNECT: u8 = 1;
const DATA: u8 = 2;
const DISCONNECT: u8 = 3;
const PING: u8 = 4;

const FLAG_HAS_SIZE: u8 = 8;
const FRAGMENT: usize = 950;
const RESEND_AFTER: Duration = Duration::from_millis(1500);
const RESEND_TRIES: u8 = 8;
const SYN_RESEND: Duration = Duration::from_secs(1);
const PING_EVERY: Duration = Duration::from_secs(1);
const CLOCK_EVERY: Duration = Duration::from_secs(2);
const CARS_EVERY: Duration = Duration::from_millis(233);
/// How long to wait for a non-host peer to open its session to us
/// before initiating anyway (see the `host_pid` gate in `tick`).
/// A late-joining guest syncs the lobby host first - it needs
/// the host's station mapping from that exchange before it acts
/// on other stations - and gives up joining after about 6.5 s
/// (seen live 2026-12-12 twice: joined, probed us within a
/// second, host-sync packets done by ~3 s, left at +6.5 s
/// without ever SYNCing us). Initiating at 2 s was dropped by
/// the guest (pre-mapping, CONNECT stations unknown to it);
/// waiting 15 s never initiated at all. 4 s lands after the
/// mapping and inside the guest's timeout. The fallback still
/// serves pooled stand-ins whose recorded host is another
/// lobby's host.
const INITIATE_AFTER: Duration = Duration::from_secs(4);

/// The station handle a third station is given, in join order.
const MY_STATION: u32 = (CLASS_STATION << 22) | 3;

/// Body of the JOIN_REQUEST (type `0x00`): one AuthenticationInfo, sent
/// reliably right after the host's GET_PARTICIPANTS_RESPONSE (`0x15`) to
/// our announce (the next reliable sequence after the announce). Decoded
/// from the retail executable (dispatch `0x5a70a0` case 0, parser
/// `0x5a7990`, builder `0x5a7a70`; see docs/race-protocol.md): leading
/// builder constants 2, 2, 12, session-configuration words and zeroes - no
/// station/session field, byte-identical in every capture (matches 160,
/// 162, 169, 170, 171). The host reciprocates with its own SYN about 12 ms
/// after receiving it, and not before (match 199: without it, the host
/// answered the announce and then only pinged).
const REGISTER_BODY: [u8; 34] = [
    0x02, 0x02, 0x0c, 0x01, 0x00, 0x11, 0x00, 0x96, 0x00, 0x10, 0x07, 0x68, 0x04, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x02, 0x00, 0x30, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00,
];

/// The IDGenerator (class 5, `_DO_IDGenerator`) objects an
/// established station creates toward a joiner, as (handle
/// index, stream byte 0, stream byte 1): the create stream is
/// `[b0, b1, 0, 0, fe ff 3f 00]`, the kind-0 answer UPDATE
/// carries `[b0, b1 + 1, 0, 0, fe ff 3f 00]` (dataset 1,
/// `m_oMasterRange`) and the RESPONSE
/// `[b0, b1, 0, 0, b0, b1 + 1, 0, 0]`. Verified invariant
/// 2026-12-12 in two captures (host->guest 235403 and
/// guest-as-host->fake 234232, byte-identical per index);
/// assumed the same for a third station. Class 5 = IDGenerator
/// pinned from live instances in the running game 2026-12-13
/// (see docs/race-protocol.md).
const CLS5_OBJECTS: [(u32, u8, u8); 21] = [
    (0x02, 0x01, 0x00),
    (0x03, 0x02, 0x01),
    (0x04, 0x01, 0x00),
    (0x05, 0x22, 0x00),
    (0x06, 0x01, 0x00),
    (0x0C, 0x01, 0x00),
    (0x12, 0x01, 0x00),
    (0x13, 0x01, 0x01),
    (0x14, 0x01, 0x00),
    (0x16, 0x01, 0x01),
    (0x17, 0x01, 0x00),
    (0x18, 0x01, 0x00),
    (0x19, 0x01, 0x01),
    (0x1A, 0x01, 0x01),
    (0x1B, 0x01, 0x00),
    (0x1C, 0x01, 0x01),
    (0x1D, 0x01, 0x00),
    (0x1E, 0x01, 0x00),
    (0x1F, 0x01, 0x00),
    (0x20, 0x01, 0x00),
    (0x21, 0x01, 0x00),
];

/// The kind-0 answer pair for one IDGenerator (class 5): the
/// UPDATE (dataset 1 after the event) and the RESPONSE.
/// Mirrors the captured bundles message for message.
fn cls5_answer_messages(counter: u16, target: u32, b0: u8, b1: u8) -> [Vec<u8>; 2] {
    let mut upd = vec![0x02];
    upd.extend_from_slice(&target.to_le_bytes());
    upd.push(1);
    upd.extend_from_slice(&[b0, b1.wrapping_add(1), 0, 0, 0xFE, 0xFF, 0x3F, 0x00]);
    let mut resp = vec![0x0B];
    resp.extend_from_slice(&counter.to_le_bytes());
    resp.extend_from_slice(&[
        0x01,
        0x00,
        0x06,
        0x00,
        b0,
        b1,
        0,
        0,
        b0,
        b1.wrapping_add(1),
        0,
        0,
    ]);
    [upd, resp]
}

/// One datagram to send through the tunnel port to `pid`.
pub type Out = (u32, Vec<u8>);

/// A server-hosted seat-warmer lobby: the fake station is the lobby host and
/// publishes this map until a real guest has synced and stayed `grace` long,
/// then it leaves so the game transfers host ownership to that guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeatWarmerConfig {
    pub mode: u8,
    pub track: u8,
    pub difficulty: u8,
    pub grace: Duration,
}

impl SeatWarmerConfig {
    /// The byte the host's 9-byte setup message carries before mode and track.
    pub fn setup_byte(self) -> u8 {
        self.difficulty << 4
    }
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at + 2)
        .map(|s| u16::from_le_bytes(s.try_into().expect("2 bytes")))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4)
        .map(|s| u32::from_le_bytes(s.try_into().expect("4 bytes")))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    data.get(at..at + 8)
        .map(|s| u64::from_le_bytes(s.try_into().expect("8 bytes")))
}

/// f32 -> f16 bits, truncating (only used for round offsets,
/// where truncation is exact at these magnitudes).
fn f16_bits(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32 - 112;
    if exp >= 31 {
        return sign | 0x7C00;
    }
    if exp <= 0 {
        return sign;
    }
    sign | ((exp as u16) << 10) | (((bits & 0x7F_FFFF) >> 13) as u16)
}

/// Where a car model ID (`Musclecar_01`, ...) starts in `bytes`, if any:
/// the vehicle segment of a class-25 create blob, or a dataset-2
/// vehicle stream, carries it after a `[2, 0, 0, 0]` prefix.
fn car_model_at(bytes: &[u8]) -> Option<usize> {
    const PREFIXES: [&[u8]; 4] = [b"Musclecar_", b"Supercar_", b"Truck_", b"Unique_"];
    PREFIXES
        .iter()
        .filter_map(|prefix| bytes.windows(prefix.len()).position(|w| w == *prefix))
        .min()
}

/// The model ID in a vehicle stream (see `car_model_at`), as text.
fn model_string(bytes: &[u8]) -> Option<String> {
    let at = car_model_at(bytes)?;
    let end = bytes[at..]
        .iter()
        .position(|byte| *byte == 0)
        .map_or(bytes.len(), |pos| at + pos);
    std::str::from_utf8(&bytes[at..end])
        .ok()
        .map(str::to_string)
}

/// `template` (a captured or synthesized vehicle stream) with its
/// model token replaced by `model`. Table models are all 11 chars
/// like the captured one, so this is an in-place swap keeping the
/// settings bytes; the longer-model rebuild is a safety net.
fn with_model(template: &[u8], model: &str) -> Vec<u8> {
    let mut out = template.to_vec();
    if let Some(at) = car_model_at(&out) {
        let old_end = out[at..]
            .iter()
            .position(|byte| *byte == 0)
            .map_or(out.len(), |pos| at + pos);
        let copy_len = model.len().min(old_end - at);
        out[at..at + copy_len].copy_from_slice(&model.as_bytes()[..copy_len]);
        for byte in &mut out[at + copy_len..old_end] {
            *byte = 0;
        }
        if model.len() > old_end - at {
            let mut rebuilt = out[..at].to_vec();
            rebuilt.extend_from_slice(model.as_bytes());
            rebuilt.push(0);
            rebuilt.extend_from_slice(&out[old_end + 1..]);
            rebuilt.resize(36, 0);
            rebuilt.truncate(36);
            return rebuilt;
        }
    }
    out
}

/// Picked AI drivers as `NAME #number car`, in car-number order.
fn format_drivers(drivers: &[&crate::aidrivers::Driver]) -> String {
    drivers
        .iter()
        .map(|driver| format!("{} #{} {}", driver.name, driver.number, driver.car))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The AI drivers the game will pick for a race with these player
/// cars, difficulty and room-state seed: the same locally derived
/// pick as in private races (`crate::aidrivers`). No station sends
/// these; a slot the host owns as AI takes the next driver in the
/// list, with that driver's own car — replacing any host copy.
#[cfg(test)]
fn predicted_ai_names(cars: &[&str], difficulty: u8, seed: u32) -> Option<String> {
    let picked = crate::aidrivers::pick(cars, difficulty, seed)?;
    Some(format_drivers(&picked))
}

/// A NetZ packet: size, type, body, key-0 checksum over all preceding bytes.
fn netz_packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.extend_from_slice(&((body.len() + 1) as u32).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(body);
    let sum = checksum_with(0, &out);
    out.push(sum);
    out
}

/// A bundle packet holding `messages`.
fn bundle(messages: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for message in messages {
        body.extend_from_slice(&(message.len() as u32).to_le_bytes());
        body.extend_from_slice(message);
    }
    body.extend_from_slice(&0u32.to_le_bytes());
    netz_packet(0x0F, &body)
}

/// Decodes a NetZ packet into its messages (bundle members, or the packet
/// itself for single-message types). `None` if the framing is wrong.
fn netz_messages(payload: &[u8]) -> Option<Vec<Vec<u8>>> {
    if payload.len() < 6 {
        return None;
    }
    if u32_at(payload, 0)? as usize + 5 != payload.len() {
        return None;
    }
    if checksum_with(0, &payload[..payload.len() - 1]) != payload[payload.len() - 1] {
        log_warn!("Stand-in: NetZ packet with a bad checksum dropped");
        return None;
    }
    if payload[4] != 0x0F {
        return Some(vec![payload[4..payload.len() - 1].to_vec()]);
    }
    let mut data = &payload[5..payload.len() - 1];
    let mut out = Vec::new();
    while data.len() >= 4 {
        let length = u32_at(data, 0)? as usize;
        if length == 0 {
            break;
        }
        if length > data.len() - 4 {
            return None;
        }
        out.push(data[4..4 + length].to_vec());
        data = &data[4 + length..];
    }
    Some(out)
}

struct Parsed {
    kind: u8,
    flags: u8,
    session: u8,
    #[allow(dead_code)] // kept for signature checks and logging
    signature: [u8; 4],
    sequence: u16,
    conn_sig: [u8; 4],
    fragment: u8,
    payload: Vec<u8>,
}

/// Parses one PRUDP packet from the front of `data`; returns it and the rest.
fn parse_packet(data: &[u8]) -> Option<(Parsed, &[u8])> {
    if data.len() < 11 || data[0] != SRC || data[1] != DST {
        return None;
    }
    let kind = data[2] & 7;
    let flags = data[2] >> 3;
    let mut pos = 10usize;
    let take = |pos: &mut usize, n: usize| -> Option<Vec<u8>> {
        let slice = data.get(*pos..*pos + n)?.to_vec();
        *pos += n;
        Some(slice)
    };
    let mut conn_sig = [0u8; 4];
    if kind == SYN || kind == CONNECT {
        conn_sig = take(&mut pos, 4)?.try_into().ok()?;
    }
    let mut fragment = 0;
    if kind == DATA {
        fragment = *data.get(pos)?;
        pos += 1;
    }
    let size = if flags & FLAG_HAS_SIZE != 0 {
        let bytes = take(&mut pos, 2)?;
        u16::from_le_bytes([bytes[0], bytes[1]]) as usize
    } else {
        data.len().checked_sub(pos + 1)?
    };
    let payload = take(&mut pos, size)?;
    if data.len() < pos + 1 || checksum_with(0, &data[..pos]) != data[pos] {
        return None;
    }
    Some((
        Parsed {
            kind,
            flags,
            session: data[3],
            signature: data[4..8].try_into().ok()?,
            sequence: u16::from_le_bytes([data[8], data[9]]),
            conn_sig,
            fragment,
            payload,
        },
        &data[pos + 1..],
    ))
}

/// A guest given up on: who, its station, and the objects it owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gone {
    pub pid: u32,
    pub station: u32,
    pub owned: Vec<u32>,
}

/// The last thing one game sent another on the connection it opened: what
/// is needed to close it in its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SentSession {
    session: u8,
    signature: [u8; 4],
    sequence: u16,
}

/// Follows a datagram between two games.
pub(crate) fn note_session(mut data: &[u8], sent: &mut Option<SentSession>) {
    while let Some((packet, rest)) = parse_packet(data) {
        data = rest;
        // Acknowledgements carry the other side's numbers.
        if !matches!(packet.kind, CONNECT | DATA | PING)
            || packet.flags & FLAG_RELIABLE == 0
            || packet.flags & FLAG_ACK != 0
        {
            continue;
        }
        let newer = sent.is_none_or(|last| {
            last.signature != packet.signature
                || packet.sequence.wrapping_sub(last.sequence) < 0x8000
        });
        if newer {
            *sent = Some(SentSession {
                session: packet.session,
                signature: packet.signature,
                sequence: packet.sequence,
            });
        }
    }
}

/// What a leaving game tells each other one before it disconnects, as
/// recorded: it deletes the objects it owns (its live station, chat
/// participant, player setup and peer state), then marks its station as
/// leaving. It never deletes the station.
pub(crate) fn farewell(station: u32, owned: &[u32]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let deletes = owned
        .iter()
        .map(|handle| {
            let mut delete = vec![0x04];
            delete.extend_from_slice(&handle.to_le_bytes());
            delete
        })
        .collect();
    let mut leaving = vec![0x02];
    leaving.extend_from_slice(&station.to_le_bytes());
    leaving.extend_from_slice(&[0x04, 0x04, 0x00]);
    (deletes, leaving)
}

/// The farewell and DISCONNECT of a game that cannot send its own.
pub(crate) fn leave_datagrams(sent: SentSession, station: u32, owned: &[u32]) -> Vec<Vec<u8>> {
    let flags = FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE;
    let (deletes, leaving) = farewell(station, owned);
    let packet = |kind: u8, step: u16, payload: &[u8]| {
        encode_packet(
            kind,
            flags,
            sent.session,
            sent.signature,
            sent.sequence.wrapping_add(step),
            [0; 4],
            0,
            payload,
        )
    };
    vec![
        packet(DATA, 1, &bundle(&deletes)),
        packet(DATA, 2, &bundle(&[leaving])),
        packet(DISCONNECT, 3, &[]),
    ]
}

/// One argument per wire field, as captured. Note the convention, verified
/// against matches 171 and 192 to 198: the header signature field of every
/// packet a station sends carries the *peer's* signature (the receiver
/// checks it against its own); our own signature appears only in the extra
/// field of our SYN-ACK and CONNECT.
#[allow(clippy::too_many_arguments)]
fn encode_packet(
    kind: u8,
    flags: u8,
    session: u8,
    signature: [u8; 4],
    sequence: u16,
    conn_sig: [u8; 4],
    fragment: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = vec![SRC, DST, kind | (flags << 3), session];
    out.extend_from_slice(&signature);
    out.extend_from_slice(&sequence.to_le_bytes());
    if kind == SYN || kind == CONNECT {
        out.extend_from_slice(&conn_sig);
    }
    if kind == DATA {
        out.push(fragment);
    }
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(payload);
    out.push(checksum_with(0, &out));
    out
}

struct Unacked {
    datagram: Vec<u8>,
    sent: Instant,
    tries: u8,
}

/// Per-peer state: one logical connection, both handshake directions.
struct Peer {
    addr: Option<SocketAddr>,
    want: bool,
    announce_url: String,
    // PRUDP, ours.
    my_id: u8,
    my_sig: [u8; 4],
    // PRUDP, theirs.
    peer_id: u8,
    peer_sig: [u8; 4],
    peer_station: u32,
    /// Our station handle as the peer assigns it (from its `0x01` mapping,
    /// field A): the host numbers the stations in its own session, so as a
    /// joining third station we are its station 2, not 3. Everything we
    /// send (station updates, creates, clocks, events) must use this
    /// number or the peer's registry never matches us (match 204: every
    /// bundle ACKed, host stuck at syncing, claiming station 3).
    my_station: u32,
    /// Their SYN arrived; our CONNECT was sent in reply to THEIR connect is
    /// separate: `my_syn` is the handshake we initiated.
    peer_syn: bool,
    peer_connected: bool,
    my_syn_sent: bool,
    my_syn_acked: bool,
    my_connect_sent: bool,
    my_connected: bool,
    reliable_out: u16,
    unreliable_out: u16,
    ping_out: u16,
    unacked: HashMap<u16, Unacked>,
    /// Reliable sequences waiting for an earlier one: `Some(packet)` is a
    /// DATA fragment, `None` a sequence consumed by CONNECT (which has a
    /// reliable number but no NetZ payload). Drained strictly in order.
    ahead: HashMap<u16, Option<Parsed>>,
    reliable_in_next: u16,
    fragments: Vec<u8>,
    frag_unreliable: Vec<u8>,
    last_ping: Instant,
    syn_sent_at: Instant,
    syn_at: Option<Instant>,
    announced: bool,
    /// The constant type-0x00 registration has been sent (after the peer's
    /// `0x15` answer to our announce).
    registered: bool,
    /// The peer answered our announce. That can come before our session to
    /// it is up, so the registration waits for both. Not saved.
    announce_answered: bool,
    // NetZ.
    create_counter: u32,
    event_counter: u16,
    objects: HashMap<u32, (u32, u32)>,
    class5: Vec<u32>,
    /// Our unanswered ID range requests: event counter to the class of
    /// the IDGenerator asked (its handle's index).
    id_requests: HashMap<u16, u32>,
    event_target: u32,
    /// The peer's room-state object (class 27) has been created.
    /// With `event_target` it triggers the kind-0 burst - order
    /// independent: the host's bundles do not always carry
    /// class 23 before class 27 (seen live 2026-12-12, lobby 22:
    /// cls27 in an earlier bundle than cls23, the burst never
    /// fired and the stand-in never synced).
    seen_room_state: bool,
    /// `after_lobby_objects` has run for this peer.
    lobby_objects_done: bool,
    creates_sent: bool,
    kind0_sent: bool,
    /// Host answers to our kind-0 events (one UPDATE per IDGenerator (class 5) object);
    /// our own objects go out only once they are all in, as a captured
    /// joiner's do.
    kind0_answers: usize,
    kind0_at: Option<Instant>,
    /// The established-station burst has been sent toward this peer
    /// (`send_established`): we act as the already-synced station
    /// and the peer is the joiner.
    established_sent: bool,
    /// Our IDGenerator (class 5) handles sent toward this
    /// peer (the kind-0 event targets we answer).
    established_cls5: Vec<u32>,
    /// Kind-0 events this peer sent us answered so far, and whether
    /// every established IDGenerator (class 5) object has been answered.
    kind0_answers_sent: usize,
    /// Which established IDGenerator targets already got an answer
    /// (bit per position in `established_cls5`): retransmitted events
    /// must not produce duplicate answers or advance the count.
    kind0_answered_mask: u32,
    kind0_from_peer_done: bool,
    /// The joining guest's slot (class 26) create has arrived -
    /// possibly in the same bundle as its kind-0 events, before
    /// the flush below sets `kind0_from_peer_done`.
    guest_slot_seen: bool,
    /// UPD+RESP answers queued during one inbound bundle, flushed
    /// as a single bundle when the bundle ends (as the host's
    /// answer bundle goes out).
    pending_answers: Vec<Vec<u8>>,
    peer_state: u8,
    /// A non-host peer's clock base, re-adopted from its latest
    /// SyncRequest (see the adoption in `on_netz`): toward a guest
    /// we present its own frame, continuously, so load pauses in
    /// its clock cannot drift ours ahead of it.
    clock_base: Option<(u32, Instant)>,
    /// The room host's clock in its session with this peer, tapped
    /// by the tunnel from the host's SyncRequests to the guest
    /// (`note_host_guest_clock`): when present, this is the frame
    /// presented toward the guest, so its pooled offset estimate
    /// sees one consistent host frame across both sessions.
    host_clock_base: Option<(u32, Instant)>,
    room_slots: [u32; 8],
    /// The room state's AI-seed stamp (class 27, stream offset 0) and
    /// the game setup's difficulty (class 24, high nibble of its first
    /// stream byte), as last broadcast by the host: with the players'
    /// car models they determine the AI driver pick every game makes
    /// locally (`crate::aidrivers`), logged at the AI handover.
    room_seed: u32,
    difficulty: Option<u8>,
    /// Track id from the host's GameSetup message (stream byte 2). Used to
    /// look up the recorded driving profile at race load; not persisted, so a
    /// restored mid-race station falls back to host-follow until the next
    /// GameSetup.
    track: Option<u8>,
    /// Race setup, the owner's part (match 268): the host creates our
    /// game-mode and car objects for our slot, and the owner then
    /// creates its own copies, publishes them in its PlayerDOHandles
    /// and steps to peer state 6. `slot_finalized` records that the
    /// host has finalized our slot (its long car create, or its
    /// PlayerDOHandles broadcast for the slot); `own_setup_sent`
    /// guards sending the owner's bundle once per setup attempt.
    slot_finalized: bool,
    /// The host created car objects for our slot in this attempt
    /// (any length), and when first seen: the delayed fallback
    /// trigger for rematches, where the host may skip its finalize
    /// step (observed: race 2 in a lobby never triggered setup).
    host_slot_objects: bool,
    slot_objects_at: Option<Instant>,
    /// When peer state 4 was reached in this attempt: the rematch
    /// bundle (no host finalize step to trigger on) waits a second
    /// past it, so the host has finished its setup batch first.
    /// Sending it at the echo itself crashed the host (2026-12-12:
    /// incremented handles, bundle 1 ms after the echo, host died;
    /// a real guest bundles after the host's finalize step).
    setup4_at: Option<Instant>,
    own_setup_sent: bool,
    /// Load events (race-progress + car-state placed) sent toward a
    /// guest in this attempt, at peer state 7: the host sends a
    /// guest both at load (captured 2026-12-13), and without them
    /// the guest's load gather aborts its fake slot 8 -> 12.
    load_events_sent: bool,
    /// Kind-0x69 stage-1 event sent toward a guest in this attempt
    /// (at peer state 9, after the host's own stage-1 - see the
    /// state-9 handling), and the stage-2 mirror scheduled behind
    /// it: `(station-clock stage value, send-at instant)`.
    kind69_sent: bool,
    kind69_stage2: Option<(u32, Instant)>,
    /// Delayed slot updates toward a guest: the owner bundle's
    /// creates go out first and the slot/peer-state updates
    /// 500 ms later, with slot-only repeats behind them (see
    /// `send_own_setup`). `(stream, due, include_peer_state)`.
    pending_slot_upd: Vec<(Vec<u8>, Instant, bool)>,
    /// When the owner's bundle last went out in this attempt: the
    /// host creating fresh car/game-mode objects at peer state 6
    /// (its retry loop, seen 2026-12-12 at a third race: the bundle
    /// sent on the first create, before the host's batch finished,
    /// never registered) re-sends the bundle, throttled by this.
    last_own_setup_at: Option<Instant>,
    /// Next handle indices for our own game-mode and car creates.
    /// A real owner's allocator increments per race in a lobby
    /// (match 279 and this capture: race 1 idx 1, race 2 idx 2, in
    /// both classes together; the slot/peer_game_state/setup handles stay
    /// index 1). Reusing race 1's handles at a rematch registers
    /// nothing: the host then creates subtype-2 duplicates of our
    /// car/game-mode at peer state 6 and times out.
    own_idx33: u32,
    own_idx29: u32,
    own_gamemode: u32,
    /// Our car handle from the last bundle sent. Kept across races
    /// in one lobby: a non-zero value at the next peer state 4
    /// marks a rematch, whose owner bundle goes out at 4 even if
    /// the host skips its finalize step. Cleared with the peer.
    own_car: u32,
    /// The host's own copies of our car/game-mode objects for this
    /// slot (its cls29/33 creates): deleted alongside ours at race
    /// load, since deleting only the owner's handles left the
    /// host's copies — the ones it renders — parked on the grid.
    host_copy_handles: Vec<u32>,
    grid_state: Option<Vec<u8>>,
    /// The guest's peer state toward a seat-warmer host.
    guest_state: u8,
    /// The peer's vehicle data as captured from its class-25 setup
    /// object: dataset 2 verbatim from updates, and the vehicle
    /// segment (model, settings, rating word) from its create blob.
    /// Ours mirrors it, so a stand-in always carries the host's car
    /// (and follows a car change); the synthesized Musclecar_01
    /// streams are only the fallback before anything is captured.
    host_vehicle_ds2: Option<Vec<u8>>,
    host_vehicle_segment: Option<Vec<u8>>,
    /// The vehicle dataset we last sent this peer, so a host car
    /// change resends exactly once.
    vehicle_sent: Option<Vec<u8>>,
    /// The sender's own player-car handle from its class-26 slot
    /// update (`local` byte set, car handle named): the room host's
    /// car updates on that handle are followed by a racing stand-in
    /// (`ai_slot`, see `follow_history`).
    peer_car: u32,
    racing: bool,
    last_clock: Instant,
    last_cars: Instant,
    /// When this peer was first seen.
    created: Instant,
    /// Last datagram from this peer, for the seat warmer's stay check.
    last_seen: Instant,
    /// The guest's station URLs from its `0x14` announce (host mode).
    guest_urls: Vec<String>,
    /// When the guest completed the lobby join and the stay timer began.
    host_synced_at: Option<Instant>,
    /// A stand-in has sent the guest the lobby: it is about to show the
    /// countdown. Not saved.
    lobby_shown: bool,
    /// Whether the host has sent its own PlayerDOHandles/PlayerSetup/etc.
    host_objects_sent: bool,
    /// Whether the guest's `0x14` was answered with `0x15` (host mode).
    host_announced_seen: bool,
    /// Whether the guest sent its `0x00` JOIN_REQUEST (host mode).
    host_join_seen: bool,
}

impl Peer {
    fn new(now: Instant) -> Self {
        Peer {
            addr: None,
            want: false,
            announce_url: String::new(),
            my_id: 0,
            my_sig: [0; 4],
            peer_id: 0,
            peer_sig: [0; 4],
            peer_station: 0,
            my_station: MY_STATION,
            peer_syn: false,
            peer_connected: false,
            my_syn_sent: false,
            my_syn_acked: false,
            my_connect_sent: false,
            my_connected: false,
            reliable_out: 0,
            unreliable_out: 0,
            ping_out: 0,
            unacked: HashMap::new(),
            ahead: HashMap::new(),
            reliable_in_next: 1,
            fragments: Vec::new(),
            frag_unreliable: Vec::new(),
            last_ping: now,
            syn_sent_at: now,
            syn_at: None,
            announced: false,
            registered: false,
            announce_answered: false,
            create_counter: 1,
            event_counter: 2,
            objects: HashMap::new(),
            class5: Vec::new(),
            id_requests: HashMap::new(),
            event_target: 0,
            seen_room_state: false,
            lobby_objects_done: false,
            creates_sent: false,
            kind0_sent: false,
            kind0_answers: 0,
            kind0_at: None,
            established_sent: false,
            established_cls5: Vec::new(),
            kind0_answers_sent: 0,
            kind0_answered_mask: 0,
            kind0_from_peer_done: false,
            guest_slot_seen: false,
            pending_answers: Vec::new(),
            peer_state: 0,
            clock_base: None,
            host_clock_base: None,
            room_slots: [0; 8],
            room_seed: 0,
            difficulty: None,
            track: None,
            slot_finalized: false,
            host_slot_objects: false,
            slot_objects_at: None,
            setup4_at: None,
            own_setup_sent: false,
            load_events_sent: false,
            kind69_sent: false,
            kind69_stage2: None,
            pending_slot_upd: Vec::new(),
            last_own_setup_at: None,
            own_idx33: 1,
            own_idx29: 1,
            own_gamemode: 0,
            own_car: 0,
            host_copy_handles: Vec::new(),
            grid_state: None,
            guest_state: 0,
            host_vehicle_ds2: None,
            host_vehicle_segment: None,
            vehicle_sent: None,
            peer_car: 0,
            racing: false,
            last_clock: now,
            last_cars: now,
            created: now,
            last_seen: now,
            guest_urls: Vec::new(),
            host_synced_at: None,
            lobby_shown: false,
            host_objects_sent: false,
            host_announced_seen: false,
            host_join_seen: false,
        }
    }

    /// This peer's clock (the guest frame, continuously adopted
    /// from its SyncRequests - see `on_netz`): counted at wall rate
    /// from the last adopted value, or from when the peer was first
    /// seen until the first adoption.
    fn clock(&self, now: Instant) -> u32 {
        match self.clock_base {
            Some((value, at)) => value.wrapping_add(now.duration_since(at).as_millis() as u32),
            None => now.duration_since(self.created).as_millis() as u32,
        }
    }

    fn next_reliable(&mut self) -> u16 {
        self.reliable_out = self.reliable_out.wrapping_add(1);
        self.reliable_out
    }

    fn next_counter(&mut self) -> u16 {
        let counter = self.event_counter;
        self.event_counter = self.event_counter.wrapping_add(1);
        counter
    }

    /// Our index in the peer's station numbering (the middle byte of our
    /// object handles).
    fn my_index(&self) -> u32 {
        (self.my_station & 0xFF).saturating_sub(1)
    }
}

/// The track node a class-29 car state is in, and its position from that
/// node's origin.
fn car_place(state: &[u8; 23]) -> (u16, [f32; 3]) {
    let at =
        |i: usize| crate::standin_drive::half_value(u16::from_le_bytes([state[i], state[i + 1]]));
    (
        u16::from_le_bytes([state[21], state[22]]),
        [at(0), at(2), at(4)],
    )
}

/// Whether a car has driven off from where it started.
fn has_left(grid: (u16, [f32; 3]), now: (u16, [f32; 3])) -> bool {
    let apart = (0..3).map(|i| (grid.1[i] - now.1[i]).powi(2)).sum::<f32>();
    grid.0 != now.0 || apart > 4.0
}

/// How far, how long, and how soon again before a car is respawned.
const LOST_METRES: f32 = 35.0;
const LOST_FOR: Duration = Duration::from_millis(1500);
/// A car that has not moved this far in this long, though ours has, is stuck.
const STUCK_METRES: f32 = 3.0;
const STUCK_FOR: Duration = Duration::from_secs(3);
/// Lost again within this of the last respawn: skip this much further on.
const SAME_SPOT_METRES: f32 = 25.0;
const SKIP_METRES: f32 = 40.0;
const CORRECT_EVERY: Duration = Duration::from_secs(8);
/// As a wrecked car's owner takes to report it back.
const RESPAWN_AFTER: Duration = Duration::from_millis(3400);

pub struct FakeStation {
    pid: u32,
    /// The PID each peer server knows us by, by its place in the list: what
    /// we call ourselves toward its players. Not saved: the shadows sign in
    /// and report it again.
    peer_ids: HashMap<usize, u32>,
    name: String,
    peers: HashMap<u32, Peer>,
    order: Vec<u32>,
    /// The lobby host: the first peer the tunnel paired us with in
    /// this gathering. We initiate sessions immediately only
    /// toward the host; a late-joining non-host guest drops a
    /// session we initiate (invented session IDs, zero station
    /// handles in CONNECT) and never ACKs the reliable
    /// announce/JOIN — it only accepts sessions it opens itself
    /// with host-assigned IDs (lobby 97, 2026-12-12). Toward
    /// other peers we wait INITIATE_AFTER for their SYN, then
    /// initiate anyway (a pooled stand-in's recorded host may be
    /// another lobby's). Reset by `clear_peers`.
    host_pid: Option<u32>,
    /// Class-0 subtype-3/1 station-registration creates captured
    /// from the room host's join bundle: cloned (counter, handle,
    /// master and the joiner's URL patched) in the established
    /// burst toward a joining guest (`send_established`).
    cls0_sub3_template: Option<Vec<u8>>,
    cls0_sub1_template: Option<Vec<u8>>,
    /// The other stations in the room host's ver-01 mapping: a u16
    /// count after the two station handles, then per station a u32
    /// station handle, a u32 URL count and the station's URLs. A
    /// two-station mapping lists none; a lobby with two real guests
    /// lists both of them (capture 125649: stations 2 and 3 toward the
    /// joining station 4). The fake's direct peers arrive from the
    /// tunnel; this list is what tells us how many stations the room
    /// really has and which handles are not ours.
    station_list: Vec<(u32, Vec<String>)>,
    /// Votes for our own object-ID block, one per host answer to a
    /// kind-0 ID range request: the start's high byte is the 0x100
    /// slice granted to our station (`our_block`). Votes rather than a
    /// single value because the per-class generators answer with their
    /// own bookkeeping low bytes; the majority carries the block. Once
    /// one block has eight votes the count stops: handles already sent
    /// (or about to be) must not move to another block.
    id_block_votes: HashMap<u32, u32>,
    id_block_frozen: bool,
    /// The block the room host granted us for each class, from the
    /// range start in the answer of that class's IDGenerator. It differs
    /// by class: the host already holds block 0 of the classes it has
    /// objects of, but none yet of cars and game modes, so a first
    /// joiner owns block 1 of the former and block 0 of the latter.
    class_blocks: HashMap<u32, u32>,
    /// The peer that owns the room state (it sent the class-27
    /// create): the lobby host. Toward it we are the joiner;
    /// toward anyone else we may have to act established.
    room_host_pid: Option<u32>,
    /// `SPLITSECPC_STANDIN_AI=1` (experiment, off by default): publish
    /// the per-race picked AI driver's own car under the stand-in's
    /// static pool display name. Slot flips (clearing the human byte at
    /// peer state 3 or 7) were tried to make the host drive the slot
    /// with an AI driver: the host ignores them because it latches
    /// `mStartedAsHumanPlayer` when it copies the slot, while a real
    /// guest applies them and aborts 8 -> 12 at load in combined
    /// lobbies, so those flips were removed. In AI mode the stand-in
    /// stays in the race at peer state 9; with a recorded profile in
    /// `accounts.drive_profile(track)` it drives its own closed-loop car
    /// (`crate::standin_drive`), and without one it falls back to
    /// replaying the room host's car state lagged behind it.
    ai_slot: bool,
    /// Accounts store used only to read a track's recorded drive profile.
    /// Not part of the saved state; reattached by `RaceTunnel`.
    accounts: Option<Arc<dyn Accounts>>,
    /// Closed-loop driver built at race load from the recorded profile, if
    /// one exists. When set it replaces the host-follow fallback.
    drive: Option<crate::standin_drive::StandinDrive>,
    /// Last wall time the closed-loop driver was advanced.
    drive_last: Option<Instant>,
    /// Whether the profile lookup was attempted for this race.
    drive_checked: bool,
    /// Recent car states received from the room host's own player car
    /// while a race runs (arrival time and its 23-byte car-state
    /// stream). In AI mode the stand-in's own car replays these a
    /// little behind the host (see `ai_car_state`), so it drives the
    /// host's line instead of staying parked. Cleared for every new
    /// race and with the peers.
    follow_history: VecDeque<(Instant, [u8; 23])>,
    /// The track node and position a player's car started the race at.
    grid: Option<(u16, [f32; 3])>,
    /// Holding our car until that one moves.
    drive_waiting: bool,
    /// When a player's game first had our car far from where we mean it,
    /// when we last respawned it, and the respawn under way (car slot).
    lost_since: Option<Instant>,
    corrected: Option<Instant>,
    respawning: Option<(u8, Instant)>,
    /// Where that game last saw our car move from, and when.
    anchor: Option<([f32; 3], Instant)>,
    /// Where it was last respawned from, and how often in a row there.
    lost_at: Option<([f32; 3], u32)>,
    fired: HashSet<crate::gates::Power>,
    /// `SPLITSECPC_STANDIN_START_DELAY_SECS`: hold our own-objects
    /// sync toward the room host for this long after the session
    /// starts. The host's countdown gate needs every slot valid,
    /// so the lobby waits (all rows visible, guest synced) until
    /// the delay expires instead of starting the race seconds
    /// after the stand-in joins. Off by default.
    start_delay: Duration,
    /// When this station was created (or last cleared): the fallback
    /// clock epoch before the host's clock is adopted.
    created: Instant,
    /// The station clock toward the room host, adopted once from
    /// its first SyncRequest. (Toward a guest we present the
    /// guest's own continuously adopted clock instead: the host
    /// keeps a separate clock epoch per session, so this adopted
    /// value is the host->fake session's frame, ~13 s off its
    /// host->guest frame - presenting it to the guest jumped its
    /// pooled clock back 13 s and aborted its load, lobby 44.
    /// Reset by `clear_peers`.)
    clock_base: Option<(u32, Instant)>,
    /// Some for a seat-warmer host station: the map it publishes and the
    /// grace period a real guest must stay after syncing before it leaves.
    seat_warmer: Option<SeatWarmerConfig>,
    /// A synced guest has stayed the whole grace period; the lobby should
    /// retire this seat warmer and let the guest take host ownership.
    seat_warmer_ready: bool,
    /// The station has left; ignore any further datagrams.
    seat_warmer_left: bool,
    /// Experiment (`host_race.rs`): stay as host and start the race. The
    /// races and each guest's lobby room-state stamp; not saved.
    host_race_on: bool,
    /// Stand-ins sharing a hosted lobby with the real guest, with the URL the
    /// guest reaches each one on.
    host_others: Vec<(u32, String)>,
    /// The URL one station of a hosted lobby reaches another on, by
    /// `(viewer, other)`: a second real guest and the first, too.
    host_links: HashMap<(u32, u32), String>,
    hosted_track: Option<u8>,
    host_races: HashMap<u32, host_race::Race>,
    /// How many AI cars a race we host has (`SPLITSECPC_SEAT_WARMER_AI`).
    host_ai: u32,
    host_stamps: HashMap<u32, u32>,
    /// The next station number (from 2) a hosted lobby has not yet given out.
    next_slot: u32,
    /// A hosted race's standings, for the tunnel to record: the real player
    /// whose match it is, and the JSON.
    standings: Option<(u32, String)>,
    /// The track a hosted lobby has just moved on to and who is in it, for
    /// the tunnel to pass on.
    rotation: Option<(Vec<u32>, u8)>,
    /// Guests a hosted lobby has given up on, for the lobby to remove.
    gone: Vec<Gone>,
    /// Station and slot handles of guests given up on, for the host to
    /// delete once the race is back in the lobby.
    departed: Vec<u32>,
}

impl FakeStation {
    pub fn new(pid: u32, name: &str) -> Self {
        FakeStation {
            pid,
            peer_ids: HashMap::new(),
            name: name.to_string(),
            peers: HashMap::new(),
            order: Vec::new(),
            cls0_sub3_template: None,
            cls0_sub1_template: None,
            station_list: Vec::new(),
            id_block_votes: HashMap::new(),
            id_block_frozen: false,
            class_blocks: HashMap::new(),
            room_host_pid: None,
            host_pid: None,
            ai_slot: crate::server::switched_on("SPLITSECPC_STANDIN_AI"),
            accounts: None,
            drive: None,
            drive_last: None,
            drive_checked: false,
            follow_history: VecDeque::new(),
            grid: None,
            drive_waiting: false,
            lost_since: None,
            corrected: None,
            respawning: None,
            anchor: None,
            lost_at: None,
            fired: HashSet::new(),
            start_delay: std::env::var("SPLITSECPC_STANDIN_START_DELAY_SECS")
                .ok()
                .and_then(|value| value.trim().parse().ok())
                .map_or(Duration::ZERO, Duration::from_secs),
            created: Instant::now(),
            clock_base: None,
            seat_warmer: None,
            seat_warmer_ready: false,
            seat_warmer_left: false,
            host_race_on: crate::server::switched_on("SPLITSECPC_SEAT_WARMER_HOST"),
            host_others: Vec::new(),
            host_links: HashMap::new(),
            hosted_track: None,
            host_races: HashMap::new(),
            host_ai: std::env::var("SPLITSECPC_SEAT_WARMER_AI")
                .ok()
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0),
            host_stamps: HashMap::new(),
            next_slot: 0,
            standings: None,
            rotation: None,
            gone: Vec::new(),
            departed: Vec::new(),
        }
    }

    /// A fake station that is the public lobby's host until a real guest
    /// takes over. It answers as station 1 and publishes `config`'s map.
    pub fn new_seat_warmer(pid: u32, name: &str, config: SeatWarmerConfig) -> Self {
        let mut fake = Self::new(pid, name);
        fake.seat_warmer = Some(config);
        fake
    }

    /// The track a seat warmer hosts.
    pub fn seat_track(&self) -> Option<u8> {
        self.seat_warmer.as_ref().map(|config| config.track)
    }

    /// The track of the server-hosted lobby this stand-in is in. No game
    /// hosts it to tell the stand-in, which needs it to drive.
    pub fn set_hosted_track(&mut self, track: u8) {
        self.hosted_track = Some(track);
    }

    /// What we mean our car to be doing, for `viewer` in our race.
    pub fn intent(&self, viewer: u32) -> Option<crate::standin_drive::Intent> {
        if !self.peers.contains_key(&viewer) || !self.host_is_racing() {
            return None;
        }
        self.drive.as_ref().map(|drive| drive.intent())
    }

    /// The power plays fired in the race so far: they open and close roads.
    pub fn set_fired(&mut self, viewer: u32, fired: &HashSet<crate::gates::Power>) {
        if !self.peers.contains_key(&viewer) {
            return;
        }
        self.fired.clone_from(fired);
        if let Some(drive) = self.drive.as_mut() {
            drive.set_fired(fired);
        }
    }

    /// The link our car is on, if the room host's game has it closed: a check
    /// of the route we chose, which is not steered by it.
    pub fn on_closed_road(
        &mut self,
        viewer: u32,
        closed: &crate::mapfeed::Links,
    ) -> Option<(u16, u16)> {
        if self.race_host_pid() != Some(viewer) {
            return None;
        }
        let link = self.drive.as_ref()?.link();
        closed.contains(&link).then_some(link)
    }

    /// A player's game shows `seen` for the other cars. If ours is far from
    /// where we mean it, wreck it there and put it back on the route beside
    /// that spot: a game moves a car it does not own only so far by its
    /// updates, and one it has driven into a wall stays there. Only the room
    /// host's word counts, each game running its own copy of our car.
    pub fn observed(
        &mut self,
        viewer: u32,
        seen: &[crate::mapfeed::Seen],
        now: Instant,
    ) -> Vec<Out> {
        let mut out = Vec::new();
        if self.race_host_pid() != Some(viewer) || self.intent(viewer).is_none() {
            return out;
        }
        if let Some((slot, at)) = self.respawning {
            if now >= at {
                self.respawning = None;
                self.send_car_state_events(
                    slot,
                    &[CAR_STATE_RESET, CAR_STATE_PLACED],
                    now,
                    &mut out,
                );
            }
            return out;
        }
        let Some(car) = seen.iter().find(|car| car.name == self.name) else {
            return out;
        };
        let Some(drive) = self.drive.as_mut() else {
            return out;
        };
        let intent = drive.intent();
        let meant = intent.position;
        let apart = (meant[0] - car.position[0]).hypot(meant[2] - car.position[2]);
        // Against a wall it can be close by and still going nowhere.
        let anchor = *self.anchor.get_or_insert((car.position, now));
        let moved = (anchor.0[0] - car.position[0]).hypot(anchor.0[2] - car.position[2]);
        if moved > STUCK_METRES || intent.speed < 5.0 {
            self.anchor = Some((car.position, now));
        }
        let stuck = self
            .anchor
            .is_some_and(|(_, at)| now.duration_since(at) >= STUCK_FOR);
        if apart <= LOST_METRES {
            self.lost_since = None;
            if !stuck {
                return out;
            }
        }
        let since = *self.lost_since.get_or_insert(now);
        let rested = self
            .corrected
            .is_none_or(|at| now.duration_since(at) >= CORRECT_EVERY);
        if (now.duration_since(since) < LOST_FOR && !stuck) || !rested {
            return out;
        }
        drive.place_near(car.position);
        // Lost again where it was last respawned: something is in the way
        // there, so go further on each time.
        let again = self.lost_at.is_some_and(|(at, _)| {
            (at[0] - car.position[0]).hypot(at[2] - car.position[2]) < SAME_SPOT_METRES
        });
        let times = match self.lost_at {
            Some((_, times)) if again => times + 1,
            _ => 0,
        };
        self.lost_at = Some((car.position, times));
        drive.skip(SKIP_METRES * times.min(4) as f32);
        log_info!(
            "Stand-in: {}'s car is {apart:.0} m from where we mean it{}; respawning it",
            self.name,
            if stuck { " and not moving" } else { "" }
        );
        self.lost_since = None;
        self.anchor = None;
        self.corrected = Some(now);
        self.respawning = Some((car.slot, now + RESPAWN_AFTER));
        self.send_car_state_events(car.slot, &[CAR_STATE_WRECKED], now, &mut out);
        out
    }

    /// Our car's state (kind `0x67`: 1 wrecked, 2 then 3 back on the track)
    /// to every player.
    fn send_car_state_events(
        &mut self,
        slot: u8,
        states: &[u32],
        now: Instant,
        out: &mut Vec<Out>,
    ) {
        let targets: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.creates_sent)
            .map(|(pid, _)| *pid)
            .collect();
        for pid in targets {
            for &state in states {
                self.send_car_state_event(pid, u32::from(slot), state, now, out);
            }
        }
    }

    /// A seat warmer that stays as host and runs the race (`host_race.rs`).
    fn hosts_races(&self) -> bool {
        self.host_race_on && self.seat_warmer.is_some()
    }

    /// A hosted race's standings not yet recorded, once.
    pub fn take_standings(&mut self) -> Option<(u32, String)> {
        self.standings.take()
    }

    /// The players this stand-in has sent the lobby to: they are about to
    /// see it there.
    pub fn lobbies_shown(&self) -> Vec<u32> {
        self.peers
            .iter()
            .filter(|(_, peer)| peer.established_sent)
            .map(|(&pid, _)| pid)
            .collect()
    }

    /// A stand-in in our lobby has seen `pid` arrive. True the first time.
    pub fn lobby_shown(&mut self, pid: u32) -> bool {
        self.peers
            .get_mut(&pid)
            .is_some_and(|peer| !std::mem::replace(&mut peer.lobby_shown, true))
    }

    pub fn is_seat_warmer(&self) -> bool {
        self.seat_warmer.is_some()
    }

    /// Attach the accounts store used to look up recorded drive profiles
    /// (not serialized; `RaceTunnel` reattaches it after a restore).
    pub fn set_accounts(&mut self, accounts: Option<Arc<dyn Accounts>>) {
        self.accounts = accounts;
    }

    pub fn seat_warmer_ready(&self) -> bool {
        self.seat_warmer_ready
    }

    /// A stand-in leaves its hosted lobby: a DISCONNECT on every session, as
    /// a leaving game sends, and nothing more to say to anyone.
    pub fn leave_lobby(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        for pid in self.order.clone() {
            let Some(peer) = self.peers.get_mut(&pid) else {
                continue;
            };
            if peer.my_id == 0 {
                continue;
            }
            let station = self.station_of(pid);
            let owned: Vec<u32> = [
                CLASS_LIVE_DO_STATION,
                CLASS_NET_CHAT_PARTICIPANT,
                CLASS_PLAYER_SETUP,
                CLASS_PEER_GAME_STATE,
                // Its lobby slot too: left behind, it names objects that are
                // gone. Only in the lobby.
                CLASS_PLAYER_DO_HANDLES,
            ]
            .into_iter()
            .map(|class| self.handle(station, class))
            .collect();
            let (deletes, leaving) = farewell(station, &owned);
            self.send_bundle(pid, &deletes, now, &mut out);
            self.send_bundle(pid, &[leaving], now, &mut out);
            // A game's station is deleted by the host once it has gone. The
            // slot delete alone left the row "syncing" in the other game
            // (verified), so the station goes too. Only in the lobby.
            let mut gone = vec![0x04];
            gone.extend_from_slice(&station.to_le_bytes());
            self.send_bundle(pid, &[gone], now, &mut out);
            let peer = self.peers.get_mut(&pid).expect("peer");
            let seq = peer.next_reliable();
            let datagram = encode_packet(
                DISCONNECT,
                FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
                peer.my_id,
                peer.peer_sig,
                seq,
                [0; 4],
                0,
                &[],
            );
            out.push((pid, datagram));
        }
        self.clear_peers();
        out
    }

    /// Leaves the public lobby: send a PRUDP DISCONNECT on every station
    /// session, as the host game does when it quits, and stop answering.
    pub fn leave_seat_warmer(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        if self.seat_warmer.is_none() {
            return out;
        }
        for pid in self.order.clone() {
            let Some(peer) = self.peers.get_mut(&pid) else {
                continue;
            };
            if peer.my_id == 0 {
                continue;
            }
            let seq = peer.next_reliable();
            let datagram = encode_packet(
                DISCONNECT,
                FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
                peer.my_id,
                peer.peer_sig,
                seq,
                [0; 4],
                0,
                &[],
            );
            out.push((pid, datagram));
        }
        let _ = now;
        self.seat_warmer_ready = false;
        self.seat_warmer_left = true;
        self.peers.clear();
        self.order.clear();
        out
    }

    /// The single station clock (see `clock_base`): the host's
    /// adopted clock counting at wall rate, or elapsed time since
    /// the station was created until the host's first SyncRequest.
    fn station_clock(&self, now: Instant) -> u32 {
        match self.clock_base {
            Some((value, at)) => value.wrapping_add(now.duration_since(at).as_millis() as u32),
            None => now.duration_since(self.created).as_millis() as u32,
        }
    }

    /// The clock presented toward a peer: the adopted host clock
    /// toward the room host, the peer's own continuously adopted
    /// clock toward a guest. The host keeps a separate clock epoch
    /// per session, so the host clock adopted on our host session
    /// is ~13 s off the host's clock in its guest session (lobby
    /// 44: the guest's clock jumped back 13 s as our pulses pooled,
    /// then aborted); toward the guest only its own frame is safe,
    /// and continuous adoption keeps it from drifting through its
    /// load pauses (lobby 43's frozen elimination timer).
    fn clock_for(&self, pid: u32, now: Instant) -> u32 {
        if self.seat_warmer.is_some()
            || self.room_host_pid == Some(pid)
            || self.host_pid == Some(pid)
        {
            self.station_clock(now)
        } else {
            let peer = &self.peers[&pid];
            match peer.host_clock_base {
                Some((value, at)) => value.wrapping_add(now.duration_since(at).as_millis() as u32),
                None => peer.clock(now),
            }
        }
    }

    /// Tap a datagram the room host sent a guest (the tunnel calls
    /// this for every real->real datagram): if it carries the
    /// host's SessionClock SyncRequest from the host->guest
    /// session, remember that clock on the guest peer's
    /// `host_clock_base` - the frame `clock_for` then presents
    /// toward the guest. The host keeps a separate clock epoch
    /// per session, so only this tapped frame pools consistently
    /// with the guest's host-session offset: presenting our own
    /// adopted host clock (host->fake epoch) jumped the guest's
    /// pooled clock back 13 s in lobby 44, presenting its own
    /// frame (offset ~0) jumped its countdown +8 s in lobby 47
    /// when our pulses started pooling. (An earlier 256-byte
    /// datagram gate missed pulses bundled with other traffic -
    /// lobby 48 still jumped +5 s - so every host->guest datagram
    /// is scanned.)
    pub fn note_host_guest_clock(
        &mut self,
        host_pid: u32,
        guest_pid: u32,
        datagram: &[u8],
        now: Instant,
    ) {
        if self.room_host_pid != Some(host_pid) && self.host_pid != Some(host_pid) {
            return;
        }
        let Some(peer) = self.peers.get_mut(&guest_pid) else {
            return;
        };
        let mut rest = datagram;
        while let Some((packet, tail)) = parse_packet(rest) {
            for m in netz_messages(&packet.payload).unwrap_or_default() {
                if m.len() >= 25 && m[0] == 0x0A {
                    let method = u16_at(&m, 15).unwrap_or(0);
                    let target = u32_at(&m, 11).unwrap_or(0);
                    // SyncRequest carries the host clock at 17;
                    // SyncResponse (the host's answer to the guest's
                    // own pulses, far more frequent) carries it as
                    // its second argument at 25.
                    let clock_at = match method {
                        CLOCK_SYNC_REQUEST if m.len() >= 25 => Some(17),
                        CLOCK_SYNC_RESPONSE if m.len() >= 37 => Some(25),
                        _ => None,
                    };
                    if let Some(at) = clock_at {
                        if (target >> 22) == CLASS_SESSION_CLOCK {
                            if let Some(clock) = u32_at(&m, at) {
                                let first = peer.host_clock_base.is_none();
                                peer.host_clock_base = Some((clock, now));
                                if first {
                                    log_info!(
                                        "Stand-in: tapped host->guest clock {clock} for PID {guest_pid} (first tap)"
                                    );
                                } else {
                                    log_debug!(
                                        "Stand-in: tapped host->guest clock {clock} for PID {guest_pid}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            rest = tail;
            if rest.is_empty() {
                break;
            }
        }
    }

    fn random4() -> [u8; 4] {
        crate::crypto::random::<4>()
    }

    fn random_sig(&self, avoid: [u8; 4]) -> [u8; 4] {
        let mut sig = Self::random4();
        if sig == avoid || sig == [0; 4] {
            sig[0] = sig[0].wrapping_add(1).max(1);
        }
        sig
    }

    fn random_id(&self, avoid: u8) -> u8 {
        let mut id = Self::random4()[0];
        if id == 0 || id == avoid {
            id = id.wrapping_add(1).max(1);
            if id == avoid {
                id = id.wrapping_add(1).max(1);
            }
        }
        id
    }

    /// A stand-in is in the lobby we host, and the real guest reaches it
    /// on `url`.
    pub fn host_other(&mut self, pid: u32, url: String) {
        self.host_others.retain(|(other, _)| *other != pid);
        self.host_others.push((pid, url));
    }

    /// The tunnel wants this peer reachable: `url` is the station URL the
    /// peer was given for the stand-in, announced back to it.
    pub fn want_peer(&mut self, pid: u32, addr: Option<SocketAddr>, url: String) {
        self.add_peer(pid, addr, url, true);
    }

    /// A real guest in a seat-warmer lobby: we are the host, so this peer is
    /// never the session's host.
    pub fn want_guest(&mut self, pid: u32, addr: Option<SocketAddr>, url: String) {
        self.add_peer(pid, addr, url, false);
    }

    /// A stand-in in the same room is a station to this one, not the
    /// session's host. Pairing runs before the host's mapping, so it
    /// must not claim `host_pid` (the stand-in would then wait for the
    /// other stand-in to open the session and ignore the real host:
    /// seen live 2026-12-14, a solo host with two stand-ins never
    /// started its setup).
    pub fn want_station_peer(&mut self, pid: u32, addr: Option<SocketAddr>, url: String) {
        self.add_peer(pid, addr, url, false);
    }

    fn add_peer(&mut self, pid: u32, addr: Option<SocketAddr>, url: String, may_host: bool) {
        let now = Instant::now();
        if self.seat_warmer.is_some() {
            // In seat-warmer host mode every real player is a guest.
        } else if self.host_pid.is_none() && may_host {
            self.host_pid = Some(pid);
        } else if self.host_pid != Some(pid) && !self.peers.contains_key(&pid) {
            log_info!("Stand-in: waiting for PID {pid} to open a session (not the lobby host)");
        }
        // A stand-in reallocated to a different pair (its announce URL is
        // per-pair) must not carry the previous session's state into the
        // new one. Within one allocation the URL repeats, so this does
        // not reset a live session.
        let stale = {
            let peer = self.peer_mut(pid, now);
            peer.creates_sent && !url.is_empty() && peer.announce_url != url
        };
        if stale {
            let mut fresh = Peer::new(now);
            fresh.addr = addr;
            fresh.want = true;
            fresh.announce_url = url.clone();
            self.peers.insert(pid, fresh);
            return;
        }
        let peer = self.peer_mut(pid, now);
        peer.want = true;
        if addr.is_some() {
            peer.addr = addr;
        }
        if !url.is_empty() {
            peer.announce_url = url;
        }
    }

    /// `viewer` reaches the station `other` on `url`.
    pub fn host_link(&mut self, viewer: u32, other: u32, url: String) {
        self.host_links.insert((viewer, other), url);
    }

    /// The setup of the lobby a seat warmer hosts: mode and track.
    pub fn take_gone(&mut self) -> Vec<Gone> {
        std::mem::take(&mut self.gone)
    }

    pub fn take_rotation(&mut self) -> Option<(Vec<u32>, u8)> {
        self.rotation.take()
    }

    pub fn seat_setup(&self) -> Option<(u8, u8)> {
        self.seat_warmer.map(|config| (config.mode, config.track))
    }

    pub fn forget_peer(&mut self, pid: u32) {
        self.host_race_leave(pid);
        self.peers.remove(&pid);
        self.host_links
            .retain(|&(viewer, other), _| viewer != pid && other != pid);
        self.host_others.retain(|(other, _)| *other != pid);
        self.host_stamps.remove(&pid);
        self.order.retain(|&p| p != pid);
    }

    /// Drop every peer session this station holds. Used when the
    /// stand-in leaves its last lobby: its ports stay open answering
    /// probes, but the next lobby it joins must start a fresh
    /// session (keeping the old handshake state made it believe a
    /// session was live, so it never re-initiated and the new host
    /// waited forever).
    pub fn clear_peers(&mut self) {
        self.peers.clear();
        self.order.clear();
        self.host_races.clear();
        self.host_stamps.clear();
        self.hosted_track = None;
        self.host_others.clear();
        self.host_links.clear();
        self.host_pid = None;
        self.cls0_sub3_template = None;
        self.cls0_sub1_template = None;
        self.station_list.clear();
        self.id_block_votes.clear();
        self.id_block_frozen = false;
        self.class_blocks.clear();
        self.room_host_pid = None;
        self.follow_history.clear();
        self.drive = None;
        self.drive_last = None;
        self.drive_checked = false;
        // A new gathering has a new host process (and a new clock
        // epoch): forget the adopted clock with the peers.
        self.clock_base = None;
        self.created = Instant::now();
        self.seat_warmer_ready = false;
    }

    fn peer_mut(&mut self, pid: u32, now: Instant) -> &mut Peer {
        if !self.peers.contains_key(&pid) {
            self.order.push(pid);
            let mut peer = Peer::new(now);
            if self.seat_warmer.is_some() {
                // Seat warmer host: we are station 1, the first real guest 2.
                peer.my_station = (CLASS_STATION << 22) | 1;
                peer.peer_station = (CLASS_STATION << 22) | 2;
            }
            self.peers.insert(pid, peer);
        }
        self.peers.get_mut(&pid).expect("just inserted")
    }

    /// One datagram arrived from a real player (on either tunnel port).
    pub fn on_datagram(
        &mut self,
        from_pid: u32,
        from: SocketAddr,
        data: &[u8],
        now: Instant,
    ) -> Vec<Out> {
        let mut out = Vec::new();
        if self.seat_warmer_left {
            return out;
        }
        let mut packets = Vec::new();
        let mut rest = data;
        while !rest.is_empty() {
            if rest.starts_with(b"\x51\x51") {
                if rest.len() >= 24 {
                    if let Some(reply) = self.probe_reply(from_pid, &rest[..24]) {
                        log_debug!("Stand-in: answering a probe from PID {from_pid}");
                        out.push((from_pid, reply));
                    }
                }
                break;
            }
            match parse_packet(rest) {
                Some((packet, after)) => {
                    packets.push(packet);
                    rest = after;
                }
                None => {
                    log_warn!("Stand-in: undecodable datagram from PID {from_pid}");
                    break;
                }
            }
        }
        for packet in packets {
            let serving = self.host_pid.is_some() || self.seat_warmer.is_some();
            let peer = self.peer_mut(from_pid, now);
            peer.addr = Some(from);
            peer.last_seen = now;
            // A datagram on our port proves the peer's session exists
            // on its side. After `clear_peers` (a re-seed) the tunnel
            // may never re-ask for this peer (`want_peer` fires from
            // `port()`), so mark it wanted here or `tick` never
            // initiates to a guest that keeps its old session. Only
            // while this station serves a lobby (`host_pid` set by a
            // `want_peer`): while idle after a clear, the games'
            // resends of the dead lobby's reliable data arrive for
            // ~30 s and would resurrect the peer; `tick` then
            // initiated to a peer with no station mapping, whose
            // zero-handle CONNECT the game dropped, leaving a
            // half-open zombie (`my_syn_acked`, never announced)
            // that blocked the next lobby's sync (lobbies 30-32,
            // 2026-12-13). The allocation-side clear in
            // `matchmaking` drops anything formed in between.
            peer.want = serving;
            self.apply_packet(from_pid, packet, now, &mut out);
        }
        out
    }

    /// A NAT probe request (direction byte 0): answer with the response
    /// form, our PID in the same field, the token echoed.
    /// Sets the PID the peer server `peer` knows this station by.
    pub fn set_peer_id(&mut self, peer: usize, remote: u32) {
        self.peer_ids.insert(peer, remote);
    }

    /// What this station calls itself toward `to`.
    fn id_for(&self, to: u32) -> u32 {
        crate::peer::peer_of(to)
            .and_then(|peer| self.peer_ids.get(&peer).copied())
            .unwrap_or(self.pid)
    }

    fn probe_reply(&self, from_pid: u32, data: &[u8]) -> Option<Vec<u8>> {
        if data.len() != 24 || data[10] != 0 {
            return None;
        }
        let mut reply = data.to_vec();
        reply[10] = 1;
        reply[11..13].copy_from_slice(&((self.id_for(from_pid) & 0xFFFF) as u16).to_le_bytes());
        reply[23] = checksum_with(0, &reply[..23]);
        Some(reply)
    }

    fn probe_request(&self, to: u32) -> Vec<u8> {
        // The captured form (24 bytes): magic, type 5, seven zero bytes, the
        // direction byte (0 = request), our PID, two zero bytes, a token
        // (the peer echoes it in its answer; as the initiator we choose it),
        // four zero bytes, and the key-0 checksum.
        let mut out = vec![0x51, 0x51, 5, 0, 0, 0, 0, 0, 0, 0, 0];
        out.extend_from_slice(&((self.id_for(to) & 0xFFFF) as u16).to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        let sum = checksum_with(0, &out);
        out.push(sum);
        out
    }

    fn apply_packet(&mut self, pid: u32, packet: Parsed, now: Instant, out: &mut Vec<Out>) {
        match packet.kind {
            SYN => {
                if packet.flags & FLAG_ACK != 0 {
                    // SYN-ACK for a session we initiated.
                    if !self.peers[&pid].my_syn_sent {
                        return;
                    }
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    peer.peer_sig = packet.conn_sig;
                    peer.my_syn_acked = true;
                    self.send_connect(pid, now, out);
                } else {
                    // The peer's SYN: choose our session identity now and
                    // answer with SYN-ACK naming their signature.
                    let freshman = !self.peers[&pid].peer_syn;
                    if freshman {
                        log_info!("Stand-in: PID {pid} opened a session to it");
                        let my_sig = self.random_sig(packet.conn_sig);
                        let my_id = self.random_id(packet.session);
                        let peer = self.peers.get_mut(&pid).expect("peer");
                        peer.peer_syn = true;
                        peer.peer_sig = packet.conn_sig;
                        if peer.my_id == 0 {
                            peer.my_id = my_id;
                            peer.my_sig = my_sig;
                        }
                    }
                    // Captured SYN-ACK: the extra field carries our own
                    // signature (the peer's SYN carries none).
                    let reply = encode_packet(
                        SYN,
                        FLAG_ACK | FLAG_HAS_SIZE,
                        0,
                        [0; 4],
                        0,
                        self.peers[&pid].my_sig,
                        0,
                        &[],
                    );
                    out.push((pid, reply));
                }
            }
            CONNECT => {
                if packet.flags & FLAG_ACK != 0 {
                    let first = {
                        let peer = self.peers.get_mut(&pid).expect("peer");
                        let first = !peer.my_connected;
                        peer.my_connected = true;
                        // Retire the CONNECT itself: without this it was
                        // resent every 1.5 s and the peer kept re-ACKing it.
                        peer.unacked.remove(&packet.sequence);
                        first
                    };
                    if first {
                        if self.seat_warmer.is_some() {
                            // Our own session is up: send the host's
                            // station mapping and lobby objects.
                            self.send_host_lobby(pid, now, out);
                        } else {
                            // Our CONNECT is acknowledged: announce ourselves
                            // now, as a captured joiner does. A host does not
                            // reciprocate the session (its own SYN and CONNECT)
                            // until it has the announce, so waiting for the
                            // peer's CONNECT first deadlocks (match 197: the
                            // host SYN-ACKed, CONNECT-ACKed and pinged the
                            // stand-in, and sent nothing more for 15 s).
                            self.announce_if_needed(pid, now, out);
                            self.register_if_ready(pid, now, out);
                        }
                    }
                } else {
                    let my_id = self.peers[&pid].my_id;
                    {
                        let peer = self.peers.get_mut(&pid).expect("peer");
                        if !peer.peer_connected {
                            log_info!("Stand-in: PID {pid} connected to it");
                        }
                        peer.peer_connected = true;
                        peer.peer_id = packet.session;
                        peer.peer_sig = packet.conn_sig;
                        peer.available(packet.sequence);
                        if packet.payload.len() >= 12 {
                            let a = u32_at(&packet.payload, 4).unwrap_or(0);
                            let b = u32_at(&packet.payload, 8).unwrap_or(0);
                            for handle in [a, b] {
                                if handle != 0 && handle != MY_STATION && handle != peer.my_station
                                {
                                    peer.peer_station = handle;
                                }
                            }
                        }
                    }
                    // Captured CONNECT-ACK: the header signature field
                    // carries the peer's signature, not ours.
                    let reply = encode_packet(
                        CONNECT,
                        FLAG_ACK | FLAG_HAS_SIZE,
                        my_id,
                        packet.conn_sig,
                        packet.sequence,
                        [0; 4],
                        0,
                        &[],
                    );
                    out.push((pid, reply));
                    let payloads = drain_reliable(self.peers.get_mut(&pid).expect("peer"));
                    for payload in payloads {
                        self.on_netz(pid, payload, now, out);
                    }
                    self.after_connect(pid, now, out);
                }
            }
            DATA => self.on_data(pid, packet, now, out),
            PING => {
                if packet.flags & FLAG_ACK == 0 {
                    let peer = &self.peers[&pid];
                    let pong = encode_packet(
                        PING,
                        FLAG_ACK | FLAG_HAS_SIZE,
                        peer.my_id,
                        peer.peer_sig,
                        packet.sequence,
                        [0; 4],
                        0,
                        &[],
                    );
                    out.push((pid, pong));
                }
            }
            DISCONNECT if packet.flags & FLAG_RELIABLE != 0 && packet.flags & FLAG_ACK == 0 => {
                let (my_id, peer_sig) = {
                    let peer = &self.peers[&pid];
                    (peer.my_id, peer.peer_sig)
                };
                let ack = encode_packet(
                    DISCONNECT,
                    FLAG_ACK | FLAG_HAS_SIZE,
                    my_id,
                    peer_sig,
                    packet.sequence,
                    [0; 4],
                    0,
                    &[],
                );
                out.push((pid, ack));
                // The session is over: drop all state for this peer so we
                // stop pinging/clocking it (a game leaving a lobby waits
                // on its stations otherwise) and a later allocation to the
                // same peer starts from a clean session. The tunnel port
                // stays open so probes to the stand-in still get answers.
                let addr = self.peers[&pid].addr;
                let mut fresh = Peer::new(now);
                fresh.addr = addr;
                if self.seat_warmer.is_some() {
                    fresh.my_station = (CLASS_STATION << 22) | 1;
                    fresh.peer_station = (CLASS_STATION << 22) | 2;
                }
                self.peers.insert(pid, fresh);
            }
            _ => {}
        }
    }

    fn on_data(&mut self, pid: u32, packet: Parsed, now: Instant, out: &mut Vec<Out>) {
        if packet.flags & FLAG_ACK != 0 {
            let was_unacked = self
                .peers
                .get_mut(&pid)
                .expect("peer")
                .unacked
                .remove(&packet.sequence)
                .is_some();
            log_debug!(
                "Stand-in: ACK from PID {pid} seq {} (we had {} unacked)",
                packet.sequence,
                if was_unacked { "it" } else { "none" }
            );
            return;
        }
        let reliable = packet.flags & FLAG_RELIABLE != 0;
        if reliable {
            let (my_id, peer_sig) = {
                let peer = &self.peers[&pid];
                (peer.my_id, peer.peer_sig)
            };
            let ack = encode_packet(
                DATA,
                FLAG_ACK | FLAG_HAS_SIZE,
                my_id,
                peer_sig,
                packet.sequence,
                [0; 4],
                0,
                &[],
            );
            out.push((pid, ack));
        }
        let payloads = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            if reliable {
                // Old retransmissions (already delivered) must not re-enter
                // `ahead` or pull `reliable_in_next` back (the old resync
                // delivered the same bundle forever). They are ACKed above
                // and dropped here. A packet ahead of a still missing one is
                // buffered, not delivered: the game resends the missing
                // sequence (individual ACKs, see `docs/race-protocol.md`)
                // and only in-order delivery keeps fragmented bundles and
                // the host's join burst intact. Jumping to the lowest
                // buffered sequence after one lost/reordered UDP packet
                // skipped the missing fragment for good and left the host
                // waiting with the stand-in stuck at SYNCING (live
                // 2026-12-18, lobby 14).
                let ahead_of = packet.sequence.wrapping_sub(peer.reliable_in_next) as i16;
                if ahead_of >= 0 {
                    peer.ahead.insert(packet.sequence, Some(packet));
                }
                drain_reliable(peer)
            } else if packet.fragment != 0 {
                peer.frag_unreliable.extend_from_slice(&packet.payload);
                Vec::new()
            } else if !peer.frag_unreliable.is_empty() {
                peer.frag_unreliable.extend_from_slice(&packet.payload);
                vec![std::mem::take(&mut peer.frag_unreliable)]
            } else {
                vec![packet.payload]
            }
        };
        for payload in payloads {
            self.on_netz(pid, payload, now, out);
        }
    }

    /// Once the peer has answered our announce and our session to it is
    /// up, send the constant type-0x00 registration (see REGISTER_BODY),
    /// once. A guest that was in the lobby first answers before it
    /// acknowledges our CONNECT (seen): waiting only for the answer left it
    /// showing "syncing" until it gave up 30 s later.
    fn register_if_ready(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let Some(peer) = self.peers.get_mut(&pid) else {
            return;
        };
        if !peer.announce_answered || !peer.my_connected || peer.registered {
            return;
        }
        peer.registered = true;
        log_info!("Stand-in: sending JOIN_REQUEST to PID {pid}");
        let packet = netz_packet(0x00, &REGISTER_BODY);
        self.send_reliable(pid, &packet, now, out);
    }

    /// Send our `0x14` station announce if we have not yet. Returns whether
    /// it was sent.
    fn announce_if_needed(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) -> bool {
        let announce = {
            let peer = &self.peers[&pid];
            (!peer.announced).then(|| self.announce_payload(pid, peer))
        };
        let Some(payload) = announce else {
            return false;
        };
        if let Some(peer) = self.peers.get_mut(&pid) {
            peer.announced = true;
        }
        log_info!("Stand-in: announcing itself to PID {pid}");
        self.send_reliable(pid, &payload, now, out);
        true
    }

    /// The peer's CONNECT arrived: send our station announce if it has not
    /// gone out yet, then start our own session back (captured order for a
    /// joining station).
    fn after_connect(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        if self.seat_warmer.is_some() {
            // The host answers the joiner's announce, not the other way round.
            return;
        }
        if self.announce_if_needed(pid, now, out) {
            if let Some(peer) = self.peers.get_mut(&pid) {
                peer.syn_at = Some(now + Duration::from_millis(150));
            }
        }
    }

    /// A real guest's `0x14` station announce: count, then each u16 length
    /// (including the NUL) and text.
    fn parse_announce_urls(message: &[u8]) -> Vec<String> {
        if message.len() < 5 || message[0] != 0x14 {
            return Vec::new();
        }
        let count = u32_at(message, 1).unwrap_or(0) as usize;
        let mut at = 5usize;
        let mut urls = Vec::new();
        for _ in 0..count.min(16) {
            let Some(len) = u16_at(message, at).map(usize::from) else {
                break;
            };
            at += 2;
            if len == 0 || at + len > message.len() {
                break;
            }
            let text = String::from_utf8_lossy(&message[at..at + len]);
            let url = text.trim_end_matches('\0').to_string();
            if !url.is_empty() {
                urls.push(url);
            }
            at += len;
        }
        urls
    }

    /// Captured class-0 subtype-3 registration tail after the joiner's
    /// URL (capture 064849, 60 bytes after the URL's NUL).
    const CLS0_SUB3_TAIL: [u8; 60] = [
        0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02,
        0x00, 0x30, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    /// Captured station (class 3) dataset-1 tail after the URL: bytes
    /// 48..52 are the station's IPv4 address stored little-endian
    /// (`03 03 a8 c0` = 192.168.3.3 in capture 064849), patched to ours.
    const STATION_TAIL: [u8; 55] = [
        0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x03, 0x03, 0xa8, 0xc0, 0x01, 0x03, 0x00,
    ];

    fn url_ipv4(url: &str) -> Option<[u8; 4]> {
        let rest = url.split("address=").nth(1)?;
        let host = rest.split([';', '/']).next()?;
        let mut bytes = [0u8; 4];
        let mut parts = host.split('.');
        for byte in &mut bytes {
            *byte = parts.next()?.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some(bytes)
    }

    /// Captured class-0 subtype-3 create layout (28-byte header, two
    /// lengths whose values count from offsets 28 and 32, then
    /// `01 00 <u16 url_len> <url NUL> <60-byte tail>`).
    fn cls0_sub3_message(counter: u32, peer_station: u32, my_station: u32, url: &str) -> Vec<u8> {
        let mut m = vec![0x10];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&3u32.to_le_bytes());
        m.extend_from_slice(&(((peer_station & 0xFF) << 16) | 1).to_le_bytes());
        m.extend_from_slice(&[0xC0, 0x00]);
        m.extend_from_slice(&((CLASS_STATION << 22) | (my_station & 0xFF)).to_le_bytes());
        m.push((peer_station & 0xFF) as u8);
        let mut body = vec![0x01, 0x00];
        body.extend_from_slice(&((url.len() + 1) as u16).to_le_bytes());
        body.extend_from_slice(url.as_bytes());
        body.push(0);
        body.extend_from_slice(&Self::CLS0_SUB3_TAIL);
        let body_len = body.len() as u32;
        m.extend_from_slice(&body_len.to_le_bytes());
        m.extend_from_slice(&(body_len - 4).to_le_bytes());
        m.extend_from_slice(&body);
        m
    }

    /// Captured class-0 subtype-1 create (28 bytes, no blob lengths).
    fn cls0_sub1_message(counter: u32, my_station: u32, peer_station: u32) -> Vec<u8> {
        let mut m = vec![0x10];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&1u32.to_le_bytes());
        m.extend_from_slice(&(((my_station & 0xFF) << 16) | 1).to_le_bytes());
        m.extend_from_slice(&[0xC0, 0x00]);
        m.extend_from_slice(&((CLASS_STATION << 22) | (peer_station & 0xFF)).to_le_bytes());
        m.push((peer_station & 0xFF) as u8);
        m.extend_from_slice(&[0x00, 0xC0, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00]);
        m
    }

    /// Tells the owner of station `object` to copy it to the station `to`.
    fn duplicate_station_message(object: u32, host: u32, to: u32) -> Vec<u8> {
        let mut m = vec![0x05];
        m.extend_from_slice(&object.to_le_bytes());
        m.extend_from_slice(&[1, 0]);
        m.extend_from_slice(&host.to_le_bytes());
        m.extend_from_slice(&to.to_le_bytes());
        m.push(0);
        m.extend_from_slice(&host.to_le_bytes());
        m
    }

    /// A guest asking for the URLs of another station in the room.
    fn answer_station_urls(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        let station = u32_at(message, 17).unwrap_or(0);
        let url = self
            .peers
            .iter()
            .filter(|(&other, peer)| other != pid && peer.peer_station == station)
            .find_map(|(&other, _)| self.host_links.get(&(pid, other)));
        let Some(url) = url else {
            log_warn!("Stand-in: PID {pid} asked for unknown station {station:#x}");
            return;
        };
        let mut answer = vec![0x0b, message[1], message[2], 1, 0, 6, 0, 3, 0, 0, 0];
        for url in [format!("{url};sid=1"), url.clone(), url.clone()] {
            answer.extend_from_slice(&((url.len() + 1) as u16).to_le_bytes());
            answer.extend_from_slice(url.as_bytes());
            answer.push(0);
        }
        self.send_bundle(pid, &[answer], now, out);
    }

    /// Host-side handling of one NetZ message from a real guest.
    fn on_host_message(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        match message.first().copied().unwrap_or(0) {
            0x14 => {
                let urls = Self::parse_announce_urls(message);
                let send = {
                    let Some(peer) = self.peers.get_mut(&pid) else {
                        return;
                    };
                    if !urls.is_empty() {
                        peer.guest_urls = urls;
                    }
                    let first = !peer.host_announced_seen;
                    peer.host_announced_seen = true;
                    first
                };
                if send {
                    log_info!(
                        "Stand-in: seat warmer {} answering PID {pid}'s announce",
                        self.pid
                    );
                    let packet = netz_packet(0x15, &[1, 0, 0, 0, 0]);
                    self.send_reliable(pid, &packet, now, out);
                }
            }
            0x00 => {
                let initiate = {
                    let Some(peer) = self.peers.get_mut(&pid) else {
                        return;
                    };
                    if peer.host_join_seen {
                        false
                    } else {
                        peer.host_join_seen = true;
                        !peer.my_syn_sent
                    }
                };
                if initiate {
                    log_info!(
                        "Stand-in: seat warmer {} opens its session to PID {pid}",
                        self.pid
                    );
                    self.initiate(pid, now, out);
                }
            }
            0x0D => {
                log_info!(
                    "Stand-in: seat warmer {} mapping acknowledged by PID {pid}",
                    self.pid
                );
            }
            0x08 => {
                log_debug!("Stand-in: seat warmer {} outcome from PID {pid}", self.pid);
            }
            0x10 => self.on_host_create(pid, message, now, out),
            0x02 => self.on_host_update(pid, message),
            0x0A if message.len() == 21
                && message[3..7] == [0x80, 4, 0, 0]
                && message[11..17] == [2, 0, 0, 1, 8, 0] =>
            {
                self.answer_station_urls(pid, message, now, out);
            }
            0x0A if message.len() >= 21 => self.on_kind0_event(pid, message),
            _ => {}
        }
    }

    fn on_host_create(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        if message.len() < 26 {
            return;
        }
        let subtype = u32_at(message, 5).unwrap_or(2);
        let handle = u32_at(message, 9).unwrap_or(0);
        let class = handle >> 22;
        let master_at = if subtype == 2 { 13 } else { 15 };
        let master = u32_at(message, master_at).unwrap_or(0);
        let mut counted_slot = false;
        let racing = !self.host_races.is_empty();
        {
            let Some(peer) = self.peers.get_mut(&pid) else {
                return;
            };
            // Handing the AI cars back after a race: a host acknowledges
            // each with the class-0 handle's index.
            if racing && subtype == 1 && class == 0 && peer.guest_state >= 10 {
                let index = (handle as u16).to_le_bytes();
                peer.pending_answers
                    .push(vec![0x08, index[0], index[1], 1, 0, 6, 0]);
            }
            peer.objects.insert(handle, (class, master));
            if class == CLASS_PLAYER_DO_HANDLES {
                counted_slot = true;
                peer.guest_slot_seen = true;
            }
        }
        log_debug!(
            "Stand-in: seat warmer {} guest create from PID {pid}: handle {handle:#x} class {class}{}",
            self.pid,
            if counted_slot { " (slot)" } else { "" }
        );
        self.after_host_inbound(pid, now, out);
    }

    fn on_host_update(&mut self, pid: u32, message: &[u8]) {
        if message.len() < 6 {
            return;
        }
        let handle = u32_at(message, 1).unwrap_or(0);
        let class = handle >> 22;
        if let Some(peer) = self.peers.get_mut(&pid) {
            if class == CLASS_PEER_GAME_STATE && message.len() == 7 {
                peer.guest_state = message[6];
                log_debug!(
                    "Stand-in: seat warmer {} guest PID {pid} peer state {}",
                    self.pid,
                    message[6]
                );
            }
            if class == CLASS_PLAYER_DO_HANDLES {
                peer.guest_slot_seen = true;
            }
            if class == CLASS_PLAYER_SETUP && message[5] == 1 {
                log_debug!("Stand-in: seat warmer {} got guest player data", self.pid);
            }
        }
    }

    /// Once the guest has sent its slot and we answered all IDGenerator
    /// requests, the guest has completed the lobby sync; the stay timer starts.
    fn after_host_inbound(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let send_objects = {
            let Some(peer) = self.peers.get(&pid) else {
                return;
            };
            // Like a real host (capture 064849): our own player objects
            // follow the guest's own objects, i.e. its slot create.
            !peer.host_objects_sent && peer.established_sent && peer.guest_slot_seen
        };
        if send_objects {
            self.send_host_player_objects(pid, now, out);
        }
        let synced = {
            let Some(peer) = self.peers.get(&pid) else {
                return;
            };
            peer.established_sent
                && peer.host_objects_sent
                && peer.guest_slot_seen
                && !peer.established_cls5.is_empty()
                && peer.kind0_answers_sent >= peer.established_cls5.len()
                && peer.host_synced_at.is_none()
        };
        if synced {
            if let Some(peer) = self.peers.get_mut(&pid) {
                peer.host_synced_at = Some(now);
            }
            log_info!(
                "Stand-in: seat warmer {} synced with PID {pid}; staying {} ms before leaving",
                self.pid,
                self.seat_warmer
                    .map(|config| config.grace.as_millis())
                    .unwrap_or(0)
            );
        }
    }

    /// The host's station mapping, class-0 registrations, station/session
    /// objects, IDGenerators, game setup (the chosen map), room state and its
    /// own player objects, sent when the host's own PRUDP session connects.
    fn send_host_lobby(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let Some(config) = self.seat_warmer else {
            return;
        };
        // Stations are numbered in the order their lobby is sent: 2, then 3.
        let joined = self
            .peers
            .iter()
            .filter(|(other, peer)| **other != pid && peer.established_sent)
            .count() as u32;
        // A number is not used again while the lobby has anyone in it: a game
        // may still hold the station that had it. Past the sixth join only
        // free ones are left (block 8 holds our race objects).
        let taken: Vec<u32> = self
            .peers
            .iter()
            .filter(|(other, peer)| **other != pid && peer.established_sent)
            .map(|(_, peer)| peer.peer_station & 0xFF)
            .collect();
        let free = |n: &u32| !taken.contains(&(2 + n));
        let next = if taken.is_empty() { 0 } else { self.next_slot };
        let slot = (next..6)
            .find(free)
            .or_else(|| (0..).find(free))
            .unwrap_or(0);
        self.next_slot = slot + 1;
        let (host_station, guest_station) = {
            let Some(peer) = self.peers.get_mut(&pid) else {
                return;
            };
            if peer.established_sent {
                return;
            }
            peer.established_sent = true;
            peer.my_station = (CLASS_STATION << 22) | 1;
            peer.peer_station = (CLASS_STATION << 22) | (2 + slot);
            (peer.my_station, peer.peer_station)
        };
        // A new session with this guest: any earlier race with them is over.
        self.host_race_leave(pid);
        log_info!(
            "Stand-in: seat warmer {} hosting room toward PID {pid} (our {host_station:#x}, guest {guest_station:#x}, mode {} track {})",
            self.pid,
            config.mode,
            config.track
        );
        let mut mapping = vec![0x01, 0x01];
        mapping.extend_from_slice(&guest_station.to_le_bytes());
        mapping.extend_from_slice(&host_station.to_le_bytes());
        // Then the stations already there, each with its URL (the form a
        // recorded host sent its third station).
        let mut others: Vec<(u32, String)> = self
            .peers
            .iter()
            .filter(|(other, station)| **other != pid && station.established_sent)
            .filter_map(|(other, station)| {
                let url = self.host_links.get(&(pid, *other)).or_else(|| {
                    let standin = self.host_others.iter().find(|(p, _)| p == other);
                    standin.map(|(_, url)| url)
                })?;
                Some((station.peer_station, format!("{url};sid=1")))
            })
            .collect();
        others.sort_unstable();
        mapping.extend_from_slice(&(others.len() as u16).to_le_bytes());
        for (station, url) in others {
            mapping.extend_from_slice(&station.to_le_bytes());
            mapping.extend_from_slice(&1u32.to_le_bytes());
            mapping.extend_from_slice(&((url.len() + 1) as u16).to_le_bytes());
            mapping.extend_from_slice(url.as_bytes());
            mapping.push(0);
        }
        let mut first = vec![mapping];
        // Class-0 subtype-3: the joiner's station object with the URL the
        // tunnel gave it (captured layout: single URL list with the host's
        // view of the joiner, then the fixed station tail).
        let guest_url = {
            let peer = self.peers.get(&pid).expect("peer");
            format!("{};sid=1", self.announce_url(peer))
        };
        let counter = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            let c = peer.create_counter;
            peer.create_counter = peer.create_counter.wrapping_add(1);
            c
        };
        let sub3 = Self::cls0_sub3_message(counter, guest_station, host_station, &guest_url);
        first.push(sub3);
        // Class-0 subtype-1: the host's station registration (captured
        // 28-byte layout: handle, master, recipient and the fixed tail).
        let counter = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            let c = peer.create_counter;
            peer.create_counter = peer.create_counter.wrapping_add(1);
            c
        };
        let sub1 = Self::cls0_sub1_message(counter, host_station, guest_station);
        first.push(sub1);
        self.send_bundle(pid, &first, now, out);

        // The real host's first lobby bursts: its Station (class 3), then the
        // filled Session attributes object (class 4) with the first 15
        // IDGenerators (class 5), then the remaining class-5 creates with the
        // singleton objects. Keep each bundle under the client's receive
        // limit (the Station + Session + 15 IDGenerators bundle must stay
        // unfragmented and below ~1 KiB: at 1042 bytes the retail guest
        // ACKed the packets but ignored every object and left the lobby).
        let station_stream = {
            let peer = self.peers.get(&pid).expect("peer");
            self.station_stream(peer)
        };
        let station = self.create_message(pid, host_station, &station_stream);
        self.send_bundle(pid, &[station], now, out);

        let session_stream = self.session_stream();
        let session_handle = (CLASS_SESSION << 22) | 2;
        let mut messages = vec![self.create_message(pid, session_handle, &session_stream)];
        let mut handles = Vec::new();
        let mut late_cls5 = Vec::new();
        for (position, (index, b0, b1)) in CLS5_OBJECTS.iter().copied().enumerate() {
            let handle = (CLASS_ID_GENERATOR << 22) | index;
            handles.push(handle);
            let message = self.create_message(
                pid,
                handle,
                &[b0, b1 + slot as u8, 0, 0, 0xFE, 0xFF, 0x3F, 0x00],
            );
            if position < 15 {
                messages.push(message);
            } else {
                late_cls5.push(message);
            }
        }
        self.peers.get_mut(&pid).expect("peer").established_cls5 = handles;
        self.send_bundle(pid, &messages, now, out);

        let setup_stream = [config.setup_byte(), config.mode, config.track];
        let mut singles = late_cls5;
        singles.extend([
            self.create_message(pid, (CLASS_PROMOTION_REFEREE << 22) | 1, &[]),
            self.create_message(pid, (CLASS_SESSION_CLOCK << 22) | 3, &[]),
            self.create_message(pid, (CLASS_LIVE_DO_ROOM << 22) | 6, &[0, 8]),
            self.create_message(pid, (CLASS_DO_MESSAGES << 22) | 4, &[]),
            self.create_message(pid, (CLASS_GAME_SETUP << 22) | 5, &setup_stream),
        ]);
        let mut room_stream = vec![0u8; 97];
        // Experiment: a guest's own session clock starts near zero when it
        // joins, and it was seen not to take up a host's much later one (615
        // ms beside our 837572). So the clock of a lobby we stay host of
        // starts again with the real guest.
        let is_standin = |p: u32| self.host_others.iter().any(|(other, _)| *other == p);
        let real_guest = !is_standin(pid);
        let others_here: Vec<u32> = self
            .peers
            .iter()
            .filter(|(&other, peer)| other != pid && peer.established_sent && !is_standin(other))
            .map(|(&other, _)| other)
            .collect();
        let first_guest = real_guest && others_here.is_empty();
        if self.host_race_on && first_guest {
            self.clock_base = Some((0, now));
            self.host_stamps.clear();
        }
        let clock = self.station_clock(now);
        // Never zero, as in every recorded lobby: a station's clock can
        // still be 0 here.
        let stamp = self
            .host_stamps
            .values()
            .next()
            .copied()
            .filter(|_| joined > 0 && !(self.host_race_on && first_guest))
            .unwrap_or_else(|| clock.max(1));
        self.host_stamps.insert(pid, stamp);
        room_stream[..4].copy_from_slice(&stamp.to_le_bytes());
        // Captured lobby-open RoomState create: 0xDEADBEEF marker at 72,
        // then the repeated stamp after a counter byte at 88.
        room_stream[72..76].copy_from_slice(&0xDEAD_BEEF_u32.to_le_bytes());
        room_stream[88] = 1;
        room_stream[89..93].copy_from_slice(&clock.to_le_bytes());
        singles.push(self.create_message(pid, (CLASS_ROOM_STATE << 22) | 7, &room_stream));
        self.send_bundle(pid, &singles, now, out);
        // A newcomer beside a real guest (another, or a stand-in coming back):
        // each is told to copy its station to the other, as a recorded host
        // did when a third station arrived.
        if self.host_race_on {
            for other in others_here {
                let Some(theirs) = self.peers.get(&other).map(|peer| peer.peer_station) else {
                    continue;
                };
                for (to, station, copy) in
                    [(other, theirs, guest_station), (pid, guest_station, theirs)]
                {
                    let action = Self::duplicate_station_message(station, host_station, copy);
                    self.send_bundle(to, &[action], now, out);
                }
            }
        }
        // Host player objects are sent only after the guest creates its
        // own (see `after_host_inbound`), as in the real host capture.
    }

    /// The host's Session attributes object (class 4) dataset stream: the
    /// length-prefixed pipe-separated properties captured from a real host
    /// (`BlockPlayersFromJoining=0|...|GameName=<name>|...|NumPlayers=8|`),
    /// then the fixed trailing fields (`[14 bytes][4-byte id][7 bytes]`).
    fn session_stream(&self) -> Vec<u8> {
        let text = format!(
            "BlockPlayersFromJoining=0|EVENT=0|EVENT_IN_PROGRESS=0|GAME_MODE=0|GAME_NAME=0|GAME_TYPE=1|GROUP_NUMBER=1|GameName={}|Major=1|Minor=12|NumFilledFriends=0|NumFilledPlayers=0|NumFriends=0|NumPlayers=8|",
            self.name
        );
        let mut stream = Vec::new();
        stream.extend_from_slice(&((text.len() + 1) as u16).to_le_bytes());
        stream.extend_from_slice(text.as_bytes());
        stream.push(0);
        stream.extend_from_slice(&[1, 0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0]);
        let mut id = Self::random4();
        if id == [0; 4] {
            id[0] = 1;
        }
        stream.extend_from_slice(&id);
        stream.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]);
        stream
    }

    /// The host's own player objects (classes 19, 22, 25, 26, 28) in block 0.
    fn send_host_player_objects(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let created = {
            let Some(peer) = self.peers.get_mut(&pid) else {
                return;
            };
            if peer.host_objects_sent {
                return;
            }
            peer.host_objects_sent = true;
            peer.created
        };
        let peer_game_state = (CLASS_PEER_GAME_STATE << 22) | 1;
        let setup = (CLASS_PLAYER_SETUP << 22) | 1;
        let slot = (CLASS_PLAYER_DO_HANDLES << 22) | 1;
        let live_station = (CLASS_LIVE_DO_STATION << 22) | 1;
        let chat_participant = (CLASS_NET_CHAT_PARTICIPANT << 22) | 1;
        let player_stream = self.host_player_data_stream();
        let elapsed_us = now.duration_since(created).as_micros() as u32;
        let stamp2 = elapsed_us.wrapping_add(52_027_408);
        // Captured host creates (2026-12-16, capture 064849): class 19 is
        // 37 bytes ([0000000001] + elapsed/stamp + zero fill), class 22 is
        // 13 bytes ([0000000000] + elapsed/stamp). Sending the guest's
        // older longer layouts as the host made the retail guest leave.
        let mut live_station_blob = vec![0u8, 0, 0, 0, 1];
        live_station_blob.extend_from_slice(&elapsed_us.to_le_bytes());
        live_station_blob.extend_from_slice(&stamp2.to_le_bytes());
        live_station_blob.resize(37, 0);
        let mut chat_stream = vec![0u8, 0, 0, 0, 0];
        chat_stream.extend_from_slice(&elapsed_us.to_le_bytes());
        chat_stream.extend_from_slice(&stamp2.to_le_bytes());
        // The setup create blob is player data (35 bytes), marker 1, and
        // the 36-byte vehicle segment in its lobby form.
        let mut blob25 = player_stream;
        blob25.push(1);
        blob25.extend_from_slice(&Self::host_vehicle_segment());
        // Lobby slot: game-mode and car handles are zero until race setup.
        let slot_stream = self.slot_stream(0, 1, peer_game_state, setup, 0, true, &self.name);
        let messages = vec![
            self.create_message(pid, live_station, &live_station_blob),
            self.create_message(pid, chat_participant, &chat_stream),
            self.create_message(pid, setup, &blob25),
            self.create_message(pid, slot, &slot_stream),
            self.create_message(pid, peer_game_state, &[2]),
        ];
        self.send_bundle(pid, &messages, now, out);
    }

    /// The host's lobby vehicle segment (`Musclecar_01` + captured
    /// settings prefix, fixed 36 bytes as in capture 064849).
    fn host_vehicle_segment() -> Vec<u8> {
        let mut segment = vec![0u8, 0, 0, 0];
        segment.extend_from_slice(b"Musclecar_01\0");
        segment.extend_from_slice(b"DE=0|GAME_NAME=0|GA");
        segment
    }

    fn announce_payload(&self, to: u32, peer: &Peer) -> Vec<u8> {
        let urls = self.announce_urls(to, peer);
        let mut body = Vec::new();
        body.extend_from_slice(&(urls.len() as u32).to_le_bytes());
        for url in &urls {
            body.extend_from_slice(&((url.len() + 1) as u16).to_le_bytes());
            body.extend_from_slice(url.as_bytes());
            body.push(0);
        }
        netz_packet(0x14, &body)
    }

    fn announce_url(&self, peer: &Peer) -> String {
        if peer.announce_url.is_empty() {
            "prudp:/address=127.0.0.1;port=9103".to_string()
        } else {
            peer.announce_url.clone()
        }
    }

    fn announce_urls(&self, to: u32, peer: &Peer) -> Vec<String> {
        let base = self.announce_url(peer);
        vec![
            format!("{base};sid=1"),
            format!("{base};RVCID={}", self.id_for(to)),
            format!("{base};sid=15;type=3;RVCID={}", self.id_for(to)),
        ]
    }

    /// Start our initiated session to a peer.
    fn initiate(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let (already, sig, id) = {
            let peer = &self.peers[&pid];
            (peer.my_syn_sent, peer.my_sig, peer.my_id)
        };
        if already {
            return;
        }
        let (sig, id) = if id != 0 {
            (sig, id)
        } else {
            let sig = self.random_sig([0; 4]);
            let id = self.random_id(self.peers[&pid].peer_id);
            (sig, id)
        };
        let peer = self.peers.get_mut(&pid).expect("peer");
        peer.my_sig = sig;
        peer.my_id = id;
        peer.my_syn_sent = true;
        peer.syn_sent_at = now;
        peer.syn_at = None;
        log_info!("Stand-in: probing and opening a session to PID {pid}");
        out.push((pid, self.probe_request(pid)));
        // Captured SYNs carry no signature in either field.
        let syn = encode_packet(
            SYN,
            FLAG_NEED_ACK | FLAG_HAS_SIZE,
            0,
            [0; 4],
            0,
            [0; 4],
            0,
            &[],
        );
        out.push((pid, syn));
    }

    fn send_connect(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        // Station handles in the CONNECT payload, the sender's
        // station first, as in every captured CONNECT (the host
        // sends 0x00C00001 first, to guest and stand-in alike):
        // toward a non-host guest we know them from the room
        // host's station list / the host's own learned number even
        // though this session never learns them directly. Sending
        // zeroes there is what got our sessions dropped in lobby 97
        // and leaves the guest's per-station handler state uncreated;
        // sending them sorted (min, max) instead got no CONNECT-ACK
        // at all from a guest (lobbies 30/31, 2026-12-13). Toward the
        // room host (or before any mapping) keep the previous
        // behaviour.
        let (a, b) = if self.room_host_pid.is_some_and(|host| host != pid) {
            let my = self.resolve_my_station(pid);
            let their = self.resolve_peer_station(pid, my);
            log_info!("Stand-in: CONNECT stations for PID {pid}: ours={my:#x} theirs={their:#x}");
            (my, their)
        } else {
            match self.peers.get(&pid) {
                Some(peer) if peer.peer_station != 0 => (peer.my_station, peer.peer_station),
                _ => (0, 0),
            }
        };
        let datagram = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            if peer.my_connect_sent || !peer.my_syn_acked {
                return;
            }
            peer.my_connect_sent = true;
            log_info!("Stand-in: sending CONNECT to PID {pid}");
            let seq = peer.next_reliable();
            let mut payload = Vec::new();
            payload.extend_from_slice(&8u32.to_le_bytes());
            payload.extend_from_slice(&a.to_le_bytes());
            payload.extend_from_slice(&b.to_le_bytes());
            // Captured CONNECT: the header signature field carries the
            // peer's signature and the extra field ours (we had them the
            // other way round, and a real game drops such a CONNECT: in
            // match 192 the guest answered our SYN but never acknowledged
            // the CONNECT, however often it was resent).
            let datagram = encode_packet(
                CONNECT,
                FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
                peer.my_id,
                peer.peer_sig,
                seq,
                peer.my_sig,
                0,
                &payload,
            );
            peer.unacked.insert(
                seq,
                Unacked {
                    datagram: datagram.clone(),
                    sent: now,
                    tries: 1,
                },
            );
            datagram
        };
        out.push((pid, datagram));
    }

    fn send_reliable(&mut self, pid: u32, payload: &[u8], now: Instant, out: &mut Vec<Out>) {
        let datagrams = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            if peer.my_id == 0 {
                return;
            }
            let chunks: Vec<&[u8]> = payload.chunks(FRAGMENT).collect();
            let mut made = Vec::new();
            for (index, chunk) in chunks.iter().enumerate() {
                let fragment = if index + 1 == chunks.len() {
                    0
                } else {
                    (index + 1) as u8
                };
                let seq = peer.next_reliable();
                let datagram = encode_packet(
                    DATA,
                    FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
                    peer.my_id,
                    peer.peer_sig,
                    seq,
                    [0; 4],
                    fragment,
                    chunk,
                );
                peer.unacked.insert(
                    seq,
                    Unacked {
                        datagram: datagram.clone(),
                        sent: now,
                        tries: 1,
                    },
                );
                made.push(datagram);
            }
            made
        };
        for datagram in datagrams {
            out.push((pid, datagram));
        }
    }

    fn send_unreliable(&mut self, pid: u32, payload: &[u8], out: &mut Vec<Out>) {
        let datagram = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            if peer.my_id == 0 {
                return;
            }
            peer.unreliable_out = peer.unreliable_out.wrapping_add(1);
            encode_packet(
                DATA,
                FLAG_HAS_SIZE,
                peer.my_id,
                peer.peer_sig,
                peer.unreliable_out,
                [0; 4],
                0,
                payload,
            )
        };
        out.push((pid, datagram));
    }

    fn send_bundle(&mut self, pid: u32, messages: &[Vec<u8>], now: Instant, out: &mut Vec<Out>) {
        let payload = bundle(messages);
        self.send_reliable(pid, &payload, now, out);
    }

    /// A whole NetZ packet arrived from a peer.
    fn on_netz(&mut self, pid: u32, payload: Vec<u8>, now: Instant, out: &mut Vec<Out>) {
        let Some(messages) = netz_messages(&payload) else {
            return;
        };
        // A lone clock packet: type 0x0a outside a bundle. The method ID
        // at 15 is a SessionClock method: 12 SyncRequest (a pulse to
        // answer and adopt the clock from), 13 SyncResponse (its first
        // argument echoes our own clock), 11 AdjustTime (not answered).
        if payload.len() >= 6 && payload[4] == 0x0A && messages.len() == 1 {
            let m = &messages[0];
            if m.len() >= 21 {
                let method = u16_at(m, 15).unwrap_or(0);
                if method == CLOCK_SYNC_REQUEST || method == CLOCK_SYNC_RESPONSE {
                    if let (Some(station), Some(clock)) = (u32_at(m, 7), u32_at(m, 17)) {
                        let echoed = u64_at(m, 17).unwrap_or(clock as u64);
                        let peer = self.peers.get_mut(&pid).expect("peer");
                        if station != 0 && station != MY_STATION && station != peer.my_station {
                            peer.peer_station = station;
                        }
                        // Clock adoption by role. Toward the room
                        // host: adopt its clock once, from its first
                        // SyncRequest, as the station clock (re-
                        // adopting on every pulse jumped our clock
                        // mid-session, lobby 10 era). Toward a guest:
                        // adopt the guest's clock on EVERY
                        // SyncRequest, so toward it we always present
                        // its current frame (offset ~0) - adopting
                        // once and counting at wall rate drifted
                        // tens of seconds ahead through its load
                        // pauses and froze its elimination timer at
                        // 0 (lobby 43), while presenting the host's
                        // adopted clock instead used the wrong
                        // per-session epoch and jumped its clock
                        // back 13 s (lobby 44).
                        if method == CLOCK_SYNC_REQUEST {
                            if self.room_host_pid == Some(pid) || self.host_pid == Some(pid) {
                                if self.clock_base.is_none() {
                                    self.clock_base = Some((clock, now));
                                }
                            } else {
                                peer.clock_base = Some((clock, now));
                            }
                        }
                        if method == CLOCK_SYNC_REQUEST {
                            let packet = self.sync_response_packet(pid, echoed, now);
                            self.send_unreliable(pid, &packet, out);
                        }
                    }
                }
            }
            return;
        }
        if self.seat_warmer.is_some() {
            for message in &messages {
                // While hosting a race, everything the guest says but the
                // clock packets: the game gives no other sign of why it
                // backs out.
                self.host_race_mark(message);
                if self.host_races.contains_key(&pid) && message.len() != 30 {
                    log_debug!("Stand-in: host race in {} (PID {pid})", crate::hex(message));
                }
                self.on_host_message(pid, message, now, out);
            }
            let pending = self
                .peers
                .get_mut(&pid)
                .map(|peer| std::mem::take(&mut peer.pending_answers))
                .unwrap_or_default();
            if !pending.is_empty() {
                self.send_bundle(pid, &pending, now, out);
            }
            self.after_host_inbound(pid, now, out);
            self.host_race_step(now, out);
            return;
        }
        for message in &messages {
            self.on_message(pid, message, now, out);
        }
        // Setup trigger evaluated on datagrams too, not only on
        // tick timeouts: a guest racing 4 -> 7 in ~100 ms passes
        // the fallback window between sparse timeouts while load
        // traffic keeps every port busy (lobby 47 stuck at 7).
        self.maybe_send_own_setup(pid, now, out);
        // Kind-0 answers queued by `on_kind0_event` go out as one
        // bundle when the inbound bundle ends, as the host's do.
        let mut guest_slot_now = false;
        let pending = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            let pending = std::mem::take(&mut peer.pending_answers);
            if !pending.is_empty()
                && !peer.established_cls5.is_empty()
                && peer.kind0_answers_sent >= peer.established_cls5.len()
                && !peer.kind0_from_peer_done
            {
                peer.kind0_from_peer_done = true;
                guest_slot_now = peer.guest_slot_seen && !peer.creates_sent;
                log_info!(
                    "Stand-in: answered {} kind-0 events from PID {pid}; waiting for its objects",
                    peer.kind0_answers_sent
                );
            }
            pending
        };
        if !pending.is_empty() {
            self.send_bundle(pid, &pending, now, out);
        }
        if guest_slot_now {
            // The guest's slot create rode in the same bundle as
            // its kind-0 events, before the flush set
            // `kind0_from_peer_done`, so `on_create` could not
            // trigger yet (lobby 32).
            log_info!(
                "Stand-in: PID {pid}'s slot arrived with its kind-0 events; sending our objects"
            );
            self.send_own_objects(pid, now, out);
        }
    }

    fn on_message(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        // Diagnostic: during race setup, log what the host sends us.
        {
            let peer = &self.peers[&pid];
            if peer.peer_state >= 2 {
                match message.first().copied().unwrap_or(0) {
                    0x10 if message.len() >= 13 => {
                        let sub = u32_at(message, 5).unwrap_or(0);
                        let h = u32_at(message, 9).unwrap_or(0);
                        log_debug!(
                            "Stand-in: in CREATE sub={sub} h={h:#x} cls={} len={} (PID {pid})",
                            h >> 22,
                            message.len()
                        );
                    }
                    0x02 if message.len() >= 6 => {
                        let h = u32_at(message, 1).unwrap_or(0);
                        let cls = h >> 22;
                        if cls == 26 && message.len() >= 41 {
                            let st = &message[6..];
                            log_debug!(
                                "Stand-in: in UPD26 h={h:#x} gm={:#x} car={:#x} pg={:#x} su={:#x} b4={} b34={} (PID {pid})",
                                u32_at(st, 0).unwrap_or(0),
                                u32_at(st, 30).unwrap_or(0),
                                u32_at(st, 22).unwrap_or(0),
                                u32_at(st, 26).unwrap_or(0),
                                st[4],
                                st[34],
                            );
                        } else if cls == 28 {
                            log_debug!("Stand-in: in UPD28 value={} (PID {pid})", message[6]);
                        }
                    }
                    ty => {
                        log_debug!(
                            "Stand-in: in type{ty:#x} len={} {} (PID {pid})",
                            message.len(),
                            crate::hex(&message[..message.len().min(24)])
                        );
                    }
                }
            }
        }
        match message.first().copied().unwrap_or(0) {
            // A ver-01 station mapping: A at 2 is our station as the
            // sender numbers it, B at 6 the sender's. From offset 10
            // follows the room's other stations: a u16 count, then per
            // station a u32 station handle, a u32 URL count and each
            // URL as a u16 length (including the NUL) plus the text.
            // A two-station mapping carries count 0; the four-station
            // capture (125649) carries two entries, station 2 with
            // three URLs and station 3 with two.
            0x01 if message.len() >= 12 && message.get(1) == Some(&1) => {
                let (a, b) = (
                    u32_at(message, 2).unwrap_or(0),
                    u32_at(message, 6).unwrap_or(0),
                );
                let mut listed: Vec<(u32, Vec<String>)> = Vec::new();
                let count = u16_at(message, 10).unwrap_or(0) as usize;
                let mut at = 12usize;
                for _ in 0..count {
                    if at + 8 > message.len() {
                        break;
                    }
                    let station = u32_at(message, at).unwrap_or(0);
                    let urls = u32_at(message, at + 4).unwrap_or(0) as usize;
                    at += 8;
                    let mut list = Vec::new();
                    for _ in 0..urls {
                        if at + 2 > message.len() {
                            break;
                        }
                        let len = u16_at(message, at).unwrap_or(0) as usize;
                        at += 2;
                        if len == 0 || at + len > message.len() {
                            break;
                        }
                        let text = String::from_utf8_lossy(&message[at..at + len]);
                        list.push(text.trim_end_matches('\0').to_string());
                        at += len;
                    }
                    if station != 0 {
                        listed.push((station, list));
                    }
                }
                log_info!(
                    "Stand-in: ver-01 mapping from PID {pid}: len={} ours={a:#x} theirs={b:#x} stations={:?}",
                    message.len(),
                    listed
                        .iter()
                        .map(|(handle, urls)| (*handle, urls.len()))
                        .collect::<Vec<_>>()
                );
                let mut respond = Vec::new();
                {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    // A is the recipient's station (ours, as the sender
                    // numbers it), B the sender's.
                    if a != 0 {
                        peer.my_station = a;
                    }
                    if b != 0 {
                        peer.peer_station = b;
                    }
                    let mut ack = vec![0x0D, 1, 0];
                    ack.extend_from_slice(&b.to_le_bytes());
                    ack.extend_from_slice(&a.to_le_bytes());
                    respond.push(ack);
                    // The two class-0 creates that follow in this
                    // bundle are outcomed by handle index in
                    // `on_create`, as a real joiner does (capture
                    // 235403: OUTCOME 1, OUTCOME 1 for index-1
                    // handles). Outcomes by any other counter
                    // leave the host parked after its Station
                    // create - a third station's class-0 handles
                    // carry a higher index (17 in lobby 32), so
                    // the index must come from the handles
                    // themselves (lobbies 30-32, 2026-12-13).
                }
                if !listed.is_empty() {
                    self.station_list = listed;
                }
                // Station 1 in the host's numbering is the lobby
                // host: record it now, not only when its class-27
                // arrives (deferred during a countdown, after our
                // CONNECT to a guest) - the CONNECT station
                // resolution needs the room host known by then.
                if b == (CLASS_STATION << 22) | 1 {
                    self.room_host_pid = Some(pid);
                }
                self.send_bundle(pid, &respond, now, out);
            }
            0x01 if message.get(1) == Some(&2) => {
                // A ver-02 JOIN_RESPONSE: the peer as joiner answering
                // our JOIN_REQUEST (captured guest->fake 2026-12-12:
                // one URL, no station handles). The peer then waits
                // for the established station's burst - its IDGenerator (class 5)
                // creates to aim kind-0 events at - before sending
                // its own objects; sending our slot objects alone
                // (the previous proactive attempt) left it waiting
                // forever. Act established (`send_established`),
                // unless this peer owns the room state (it sends
                // class 27 / ver-01 mappings, never ver-02) or has
                // already sent us its lobby burst.
                let is_room_host = self.room_host_pid == Some(pid);
                let send = {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    let send = !peer.established_sent
                        && !peer.creates_sent
                        && !peer.seen_room_state
                        && !is_room_host;
                    if send {
                        log_info!(
                            "Stand-in: JOIN_RESPONSE from PID {pid}; acting as the established station"
                        );
                    }
                    send
                };
                if send {
                    self.send_established(pid, now, out);
                }
            }
            0x15 => {
                self.peers.get_mut(&pid).expect("peer").announce_answered = true;
                self.register_if_ready(pid, now, out);
            }
            0x10 => self.on_create(pid, message, now, out),
            0x02 if message.len() >= 6 => self.on_update(pid, message, now, out),
            0x0A if message.len() >= 21 => self.on_kind0_event(pid, message),
            0x0B if message.len() >= 15 => self.on_kind0_response(pid, message, now, out),
            0x0D => {
                // The peer's ack of our TYPE01 station mapping (the
                // joiner's answer in a captured join, before the
                // host's lobby objects): proof it processed the
                // mapping + class-0 registrations without dying.
                log_info!("Stand-in: PID {pid} acked our station mapping (0x0d)");
            }
            _ => {}
        }
    }

    fn on_create(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        if message.len() < 26 {
            return;
        }
        let subtype = u32_at(message, 5).unwrap_or(2);
        let handle = u32_at(message, 9).unwrap_or(0);
        let class = handle >> 22;
        // Keep the room host's class-0 station registrations as
        // templates (see the `cls0_sub*_template` fields): cloned
        // toward a joining guest in the established burst.
        if class == CLASS_ROOT_DO && subtype == 3 && self.cls0_sub3_template.is_none() {
            self.cls0_sub3_template = Some(message.to_vec());
        }
        if class == CLASS_ROOT_DO && subtype == 1 && self.cls0_sub1_template.is_none() {
            self.cls0_sub1_template = Some(message.to_vec());
        }
        let master_at = if subtype == 2 { 13 } else { 15 };
        let master = u32_at(message, master_at).unwrap_or(0);
        let host_batch: bool;
        let mut ack_counter: Option<u16> = None;
        let mut finalized_now = false;
        let mut resend_setup = false;
        let mut vehicle_changed = false;
        let mut room_host_now = false;
        let mut guest_slot_now = false;
        let own_block = self.class_block(class, self.peers[&pid].my_station);
        {
            let peer = self.peers.get_mut(&pid).expect("peer");
            peer.objects.insert(handle, (class, master));
            if class == CLASS_ROOT_DO && matches!(subtype, 1 | 3) && peer.peer_state < 3 {
                // Join phase: outcome each class-0 registration
                // by its handle index, as a real joiner does (see
                // the TYPE01 arm).
                ack_counter = Some((handle & 0xFF) as u16);
            }
            if subtype == 1 && class == CLASS_ROOT_DO && peer.peer_state >= 3 {
                // The host's subtype-1 migration registrations at
                // its gather step (peer state 6 to 7): a real guest
                // answers each with a CALL_OUTCOME (type 0x08) whose
                // counter is the created object's handle index
                // (match 268: handles ...0021-0029 acked 33-41,
                // each before its peer-state 7 echo; the create
                // message counters there were 1009+, so the index,
                // not the message counter, is what the host looks
                // its pending call up by). It does not answer the
                // slot creates themselves, so neither do we:
                // echoing those (matches 220-262) changed nothing,
                // and the real owner's bundle carries no 0x08.
                ack_counter = Some((handle & 0xFF) as u16);
                log_debug!(
                    "Stand-in: subtype-1 registration handle={handle:#x} idx={} master={master:#x} peer_state={}",
                    handle & 0xFF,
                    peer.peer_state,
                );
            }
            if matches!(
                class,
                CLASS_PHYSICS_OBJECT_UPDATER | CLASS_NEMESIS_TRUCK_UPDATER
            ) && subtype == 2
            {
                // Objects the host creates for this station's slot (the
                // physics updater) and the Nemesis trucks' updaters it
                // migrates here are RMC calls: a real guest answers each
                // by the new handle's index. Without the outcomes the
                // host waits ~5.5 s per attempt and resets peer state
                // 4 -> 2 within ~250 ms (seen live 2026-12-14, a solo
                // host with two stand-ins).
                ack_counter = Some((handle & 0xFF) as u16);
                log_debug!(
                    "Stand-in: host object create class={class} handle={handle:#x} idx={} peer_state={}",
                    handle & 0xFF,
                    peer.peer_state,
                );
            }
            // Subtype-2 creates of our car/game-mode at peer state 6
            // are NOT answered: a real owner never receives them in
            // a working setup (matches 268/279: peer state 6 brings
            // subtype-1 registrations instead), and answering them
            // (by message counter, then by handle index) only
            // changed the host's retry pattern. They appear only
            // when the owner's bundle did not register, which the
            // fresh handle indices in `send_own_setup` address.
            match class {
                CLASS_ID_GENERATOR => peer.class5.push(handle),
                CLASS_DO_MESSAGES => peer.event_target = handle,
                CLASS_ROOM_STATE => {
                    peer.seen_room_state = true;
                    room_host_now = true;
                }
                _ => {}
            }
            // A joining guest's slot create, after we answered its
            // kind-0 events: our own objects follow now, as the
            // host's slot objects follow a joiner's creates in a
            // captured exchange (host line 33 after guest line 31).
            if class == CLASS_PLAYER_DO_HANDLES && peer.established_sent {
                // Recorded even before the kind-0 answers flush
                // sets `kind0_from_peer_done` (the guest's slot
                // create can ride in the same bundle as its
                // kind-0 events, lobby 32): the flush then sends
                // our objects.
                peer.guest_slot_seen = true;
                if peer.kind0_from_peer_done && !peer.creates_sent {
                    guest_slot_now = true;
                }
            }
            // The room-state seed (lobby-open stamp, stream offset 0)
            // and the game-setup difficulty (first stream byte) ride
            // in the host's join-time creates (subtype 2, stream at
            // message offset 27); updates restamp them only at race
            // start/finish. Capture the first seed seen: it is the
            // race's AI seed for the first race (`aidrivers`).
            if subtype == 2 && message.len() > 27 {
                match class {
                    CLASS_GAME_SETUP => {
                        peer.difficulty = Some(message[27] >> 4);
                        if message.len() > 29 {
                            peer.track = Some(message[29]);
                        }
                    }
                    CLASS_ROOM_STATE if peer.room_seed == 0 => {
                        peer.room_seed = u32_at(message, 27).unwrap_or(0);
                    }
                    _ => {}
                }
            }
            // The peer's setup-object create blob carries its
            // vehicle segment after the player data; keep it for
            // our own create (see `vehicle_segment_stream`) —
            // unless the start window has begun (peer state 7+),
            // where car changes are blocked as in `on_update`.
            if class == CLASS_PLAYER_SETUP {
                log_debug!(
                    "Stand-in: cls25 create from PID {pid} len={} model_at={:?} peer_state={} around={}",
                    message.len(),
                    car_model_at(message),
                    peer.peer_state,
                    car_model_at(message)
                        .map(|at| crate::hex(&message[at.saturating_sub(8)..(at + 24).min(message.len())]))
                        .unwrap_or_default()
                );
            }
            if class == CLASS_PLAYER_SETUP && peer.peer_state < 7 {
                if let Some(at) = car_model_at(message) {
                    // The segment starts 4 bytes before the model:
                    // a u32 the host writes as 0 for itself (a guest
                    // capture had 2 there). Rewrite it to the guest
                    // form our synthesized segment always used, and
                    // keep model/settings/rating word verbatim.
                    if at >= 4 {
                        let mut segment = message[at - 4..].to_vec();
                        segment[0..4].copy_from_slice(&[2, 0, 0, 0]);
                        if peer.host_vehicle_segment.as_deref() != Some(&segment[..]) {
                            peer.host_vehicle_segment = Some(segment);
                            vehicle_changed = true;
                        }
                    }
                }
            }
            // The host finalizes our slot with the long (50-byte)
            // car create, in the same bundle as its PlayerDOHandles
            // broadcast for the slot (match 268's host step; in the
            // public-lobby loop this is where the host then waited
            // for the owner). The handle's middle byte is our
            // station number as the host numbers it, or one less in
            // the broadcast form. Remember the step; the owner's
            // bundle goes out once peer state 4 has been echoed.
            let mid = (handle >> 8) & 0xFF;
            let station_mid = peer.my_station & 0xFF;
            if class == CLASS_PLAYER_UPDATER
                && message.len() == 50
                && (mid == station_mid || mid + 1 == station_mid)
            {
                peer.slot_finalized = true;
                finalized_now = peer.peer_state >= 4;
            }
            // Any car create for our slot counts as the host having
            // created our objects this attempt (the rematch path in
            // `maybe_send_own_setup`); at race 2 the long finalize
            // create may never come.
            if class == CLASS_PLAYER_UPDATER
                && peer.peer_state >= 3
                && (mid == station_mid || mid + 1 == station_mid)
                && !peer.host_slot_objects
            {
                peer.host_slot_objects = true;
                peer.slot_objects_at = Some(now);
            }
            // Remember the host's copies of our car/game-mode for
            // this slot, to delete them at race load (`start_race`).
            // Only our granted range: the host's own car is in another.
            if matches!(class, CLASS_PLAYER_UPDATER | CLASS_GAME_MODE_UPDATER)
                && mid == own_block
                && !peer.host_copy_handles.contains(&handle)
            {
                peer.host_copy_handles.push(handle);
            }
            // The host creating fresh car/game-mode objects at
            // peer state 6 is its retry loop: our owner's bundle
            // (sent as we stepped to 6) did not register - e.g.
            // it went out on the first create, before the host's
            // setup batch finished (a third race, 2026-12-12:
            // hundreds of duplicate creates, setup stuck).
            // Re-send the bundle with fresh indices, throttled;
            // in a working setup the host never creates these at
            // peer state 6, so this only fires in the loop.
            if matches!(class, CLASS_PLAYER_UPDATER | CLASS_GAME_MODE_UPDATER)
                && peer.peer_state == 6
                && peer.own_setup_sent
                && peer
                    .last_own_setup_at
                    .is_some_and(|at| now.duration_since(at) >= Duration::from_millis(500))
            {
                resend_setup = true;
            }
            if peer.peer_state >= 3
                && matches!(
                    class,
                    CLASS_PLAYER_UPDATER | CLASS_PHYSICS_OBJECT_UPDATER | CLASS_GAME_MODE_UPDATER
                )
            {
                log_debug!(
                    "Stand-in: host create cls={class} handle={handle:#x} len={} \
                     mid={mid} station_mid={station_mid} peer_state={}",
                    message.len(),
                    peer.peer_state,
                );
            }
            host_batch = peer.seen_room_state && peer.event_target != 0 && !peer.lobby_objects_done;
        }
        if let Some(counter) = ack_counter {
            let outcome = vec![
                0x08,
                (counter & 0xFF) as u8,
                (counter >> 8) as u8,
                1,
                0,
                6,
                0,
            ];
            self.send_bundle(pid, &[outcome], now, out);
        }
        if vehicle_changed {
            self.maybe_send_vehicle_update(now, out);
        }
        if finalized_now {
            self.send_own_setup(pid, now, out);
        }
        if resend_setup {
            log_info!(
                "Stand-in: host is retrying its car creates at peer state 6 (PID {pid}); re-sending the owner setup bundle"
            );
            {
                let peer = self.peers.get_mut(&pid).expect("peer");
                peer.own_setup_sent = false;
                // `send_own_setup` only goes out at peer state
                // 4-5; it steps us back to 6 as it sends.
                peer.peer_state = 5;
            }
            self.send_own_setup(pid, now, out);
        }
        if room_host_now {
            self.room_host_pid = Some(pid);
        }
        if guest_slot_now {
            log_info!(
                "Stand-in: PID {pid}'s slot arrived after our kind-0 answers; sending our objects"
            );
            self.send_own_objects(pid, now, out);
        }
        if host_batch {
            self.after_lobby_objects(pid, now, out);
        }
        // Seed, difficulty and car model may all be known now, or a
        // peer's car change may re-roll the pick: publish the picked
        // car to every peer whose copy differs.
        self.maybe_send_ai_vehicle(now, out);
    }

    /// The host's lobby objects have arrived: a burst of clock packets
    /// (as a captured joiner sends at this point, before its kind-0
    /// events), then kind-0 events to its IDGenerator (class 5) objects, then our own
    /// objects.
    fn after_lobby_objects(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        {
            let peer = self.peers.get_mut(&pid).expect("peer");
            peer.last_clock = now;
            peer.lobby_objects_done = true;
            log_info!(
                "Stand-in: lobby objects from PID {pid} ({} IDGenerator (class 5) objects), sending kind-0 events",
                peer.class5.len()
            );
        }
        for i in 0..5 {
            // Captured bursts step the clock by about 20 ms per packet.
            let packet = self.clock_packet(pid, now + Duration::from_millis(20 * i));
            self.send_unreliable(pid, &packet, out);
        }
        let targets = {
            let peer = self.peers.get(&pid).expect("peer");
            if peer.kind0_sent {
                Vec::new()
            } else {
                peer.class5.clone()
            }
        };
        if !targets.is_empty() {
            let mut messages = Vec::new();
            {
                let peer = self.peers.get_mut(&pid).expect("peer");
                peer.kind0_sent = true;
                peer.kind0_at = Some(now);
                for handle in targets {
                    let counter = peer.next_counter();
                    peer.id_requests.insert(counter, handle & 0xFF);
                    let mut m = vec![
                        0x0A,
                        (counter & 0xFF) as u8,
                        (counter >> 8) as u8,
                        0,
                        8,
                        0,
                        0,
                    ];
                    m.extend_from_slice(&peer.my_station.to_le_bytes());
                    m.extend_from_slice(&handle.to_le_bytes());
                    m.extend_from_slice(&[4, 0, 0, 1, 0, 0]);
                    messages.push(m);
                }
            }
            self.send_bundle(pid, &messages, now, out);
        }
        // Our own objects follow once the host has answered every kind-0
        // event (on_update counts them; the tick fallback covers a peer
        // that never answers). Sending them with the events, as we did in
        // match 201, leaves the host at syncing: it never creates its own
        // objects, which in captures follows our slot update.
    }

    /// Our own object-ID block: the 0x100 slice the room host granted
    /// us in its IDGenerator answers (`our_block` votes), not
    /// `(station - 1)`. A station's block is the join allocation: in
    /// the four-station capture station 3 held block 1 and station 4
    /// block 3. Until an answer arrives, fall back to the pre-grant
    /// assumption, which the 2-real-player-plus-stand-in lobby matches
    /// (the stand-in joins last, so its block is its station - 1).
    ///
    /// The answers are not a single value per connection: a peer sees
    /// the ranges of the other stations too, so a solo host with two
    /// stand-ins showed blocks 1, 2 and 3 on each connection (live
    /// 2026-12-14), and in a 2-real + 1-stand-in lobby (stations 1, 2,
    /// 3) the host answered a stand-in with 15 block-2 and 6 block-3
    /// answers (live 2026-12-16). The majority that reaches eight
    /// votes first is the host's allocation for us; the stand-in at
    /// station 3 had to use block 2 there (its host-side copies and the
    /// guest's load validation used block 2), and forcing the
    /// station-named block 3 aborted the guest's load 8 -> 12. Do not
    /// override the frozen majority with the station number.
    fn own_block(&self, station: u32) -> u32 {
        let mut best = 0u32;
        let mut best_count = 0u32;
        for (&block, &count) in &self.id_block_votes {
            if count > best_count || (count == best_count && block < best) {
                best = block;
                best_count = count;
            }
        }
        if best_count == 0 {
            station.saturating_sub(1)
        } else {
            best
        }
    }

    /// One vote per host answer: dataset 1 of a class-5 update carries
    /// `m_oMasterRange` as `[start u32][size u32]`; the start's high
    /// byte names the block. The per-class generators answer with their
    /// own low bytes, so the majority carries the station's block.
    /// Once one block reaches eight votes the count freezes: handles
    /// already sent must not move, and later answers naming other
    /// blocks do not change the allocation (live 2026-12-16: extra
    /// 0x301 answers arrived at race setup after a block-2 freeze).
    fn note_id_block(&mut self, pid: u32, start: u32, size: u32) {
        if size != 0x003F_FFFE || self.id_block_frozen {
            return;
        }
        let block = start >> 8;
        let count = self.id_block_votes.entry(block).or_insert(0);
        *count += 1;
        if *count >= 8 {
            self.id_block_frozen = true;
            log_info!(
                "Stand-in {}: object block {block} granted after 8 votes (PID {pid})",
                self.pid
            );
        }
    }

    /// The block of our objects of `class`; the station's majority block
    /// until the class's own grant is known.
    fn class_block(&self, class: u32, station: u32) -> u32 {
        self.class_blocks
            .get(&class)
            .copied()
            .unwrap_or_else(|| self.own_block(station))
    }

    fn handle(&self, station: u32, class: u32) -> u32 {
        (class << 22) | (self.class_block(class, station) << 8) | 1
    }

    /// A handle with an explicit object index (the established
    /// station's IDGenerator (class 5) and singleton objects).
    fn handle_idx(&self, station: u32, class: u32, index: u32) -> u32 {
        (class << 22) | (self.class_block(class, station) << 8) | index
    }

    /// The clock object's handle as real captures address it: the
    /// mid byte is the session's station - 1, not the granted object
    /// block (live-verified: a hardcoded mid-0 handle made a real
    /// guest drop every clock packet).
    fn clock_target(&self, station: u32) -> u32 {
        (CLASS_SESSION_CLOCK << 22) | (((station & 0xFF) - 1) << 8) | 3
    }

    /// Our station number as `pid` numbers it: the room host's
    /// mapping is global, so the room host's own learned number
    /// (from its ver-01 mapping) is authoritative when known.
    fn resolve_my_station(&self, pid: u32) -> u32 {
        if let Some(host) = self.room_host_pid {
            if host != pid {
                if let Some(peer) = self.peers.get(&host) {
                    return peer.my_station;
                }
            }
        }
        self.peers
            .get(&pid)
            .map_or(MY_STATION, |peer| peer.my_station)
    }

    /// The peer's station number as the host numbers it: the station
    /// learned on this session, else the single other station the
    /// host's mapping lists, else the two-station join-order guess.
    fn resolve_peer_station(&self, pid: u32, my_station: u32) -> u32 {
        let learned = self.peers.get(&pid).map_or(0, |peer| peer.peer_station);
        if learned != 0 && learned != my_station {
            return learned;
        }
        // The mapping's station list names every other station. With
        // exactly one entry (the usual two-real-player lobby) it is
        // this peer; with more, the learned value must decide.
        let mut others = self
            .station_list
            .iter()
            .map(|(handle, _)| *handle)
            .filter(|&handle| handle != my_station);
        if let Some(first) = others.next() {
            if others.next().is_none() {
                return first;
            }
        }
        // Full station handle, not the bare number: a bare 2/3 in
        // the CONNECT payload (lobby 33, where the host's mapping
        // to us carried no third station) is dropped by the guest
        // without a CONNECT-ACK.
        match my_station & 0xFF {
            2 => (CLASS_STATION << 22) | 3,
            _ => (CLASS_STATION << 22) | 2,
        }
    }

    /// The captured subtype-3 station registration cloned for
    /// this peer: counter, handle (the peer's station), master
    /// (ours), the recipient byte and the joiner's URL for this
    /// pair patched. Lengths at 20 (blob) and 24 (dataset) are
    /// adjusted for the URL swap.
    fn cls0_sub3_clone(&mut self, pid: u32, my_station: u32, peer_station: u32) -> Option<Vec<u8>> {
        let mut msg = self.cls0_sub3_template.clone()?;
        if msg.len() < 29 {
            return None;
        }
        let counter = {
            let peer = self.peers.get_mut(&pid)?;
            let counter = peer.create_counter;
            peer.create_counter = peer.create_counter.wrapping_add(1);
            counter
        };
        msg[1..5].copy_from_slice(&counter.to_le_bytes());
        // Class-0 handles carry the station number in bits 16-21,
        // not bits 8-15 as other classes do (host->guest sub3 is
        // 0x00020001 for station 2). Encoding it in bits 8-15
        // (station 0 there) crashed the guest on 2026-12-13.
        let handle = ((peer_station & 0x3F) << 16) | 1;
        msg[9..13].copy_from_slice(&handle.to_le_bytes());
        msg[15..19].copy_from_slice(&((CLASS_STATION << 22) | my_station).to_le_bytes());
        msg[19] = (peer_station & 0xFF) as u8;
        if let Some(start) = msg.windows(7).position(|w| w == b"prudp:/") {
            if let Some(end_rel) = msg[start..].iter().position(|byte| *byte == 0) {
                let end = start + end_rel;
                let peer = self.peers.get(&pid)?;
                let url = format!("{};sid=1", self.announce_url(peer));
                let delta = url.len() as i64 - (end - start) as i64;
                msg.splice(start..end, url.bytes());
                if delta != 0 {
                    for at in [20usize, 24] {
                        if let Some(value) = u32_at(&msg, at) {
                            msg[at..at + 4]
                                .copy_from_slice(&((value as i64 + delta) as u32).to_le_bytes());
                        }
                    }
                }
            }
        }
        Some(msg)
    }

    /// The captured subtype-1 station registration cloned for
    /// this peer: handle (our station), master (the peer), and
    /// the master byte at 19 patched.
    fn cls0_sub1_clone(&mut self, pid: u32, my_station: u32, peer_station: u32) -> Option<Vec<u8>> {
        let mut msg = self.cls0_sub1_template.clone()?;
        if msg.len() < 28 {
            return None;
        }
        let counter = {
            let peer = self.peers.get_mut(&pid)?;
            let counter = peer.create_counter;
            peer.create_counter = peer.create_counter.wrapping_add(1);
            counter
        };
        msg[1..5].copy_from_slice(&counter.to_le_bytes());
        // Class-0 handles: station in bits 16-21 (see sub3 clone).
        let handle = ((my_station & 0x3F) << 16) | 1;
        msg[9..13].copy_from_slice(&handle.to_le_bytes());
        msg[15..19].copy_from_slice(&((CLASS_STATION << 22) | peer_station).to_le_bytes());
        msg[19] = (peer_station & 0xFF) as u8;
        Some(msg)
    }

    /// Act as the established station toward a joining peer, as
    /// the host does in a captured join (guest lines 15-31 of
    /// capture 235403): a ver-01 station mapping with the class-0
    /// (RootDO) station registrations, then our Station object
    /// (class 3, `_DO_Station`), our IDGenerators (class 5,
    /// which the joiner aims its kind-0 events at) and the
    /// singleton session objects (PromotionReferee 6, SessionClock
    /// 18, cLiveDORoom 20, cDOMessages 23). The host-owned objects
    /// (cATVNetDOGameSetup 24,
    /// cATVNetDORoomState 27) are not sent: the joiner already has
    /// them from the host. Our own slot objects follow once the
    /// joiner has sent its creates (`on_create` class 26), as the
    /// host's follow a joiner's.
    fn send_established(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let my_station = self.resolve_my_station(pid);
        let peer_station = self.resolve_peer_station(pid, my_station);
        {
            let peer = self.peers.get_mut(&pid).expect("peer");
            peer.established_sent = true;
            peer.my_station = my_station;
            if peer_station != 0 {
                peer.peer_station = peer_station;
            }
            log_info!(
                "Stand-in: established burst toward PID {pid} (our station {my_station:#x}, theirs {peer_station:#x}, {} cls0 templates)",
                (self.cls0_sub3_template.is_some() as u8) + (self.cls0_sub1_template.is_some() as u8)
            );
        }
        let mut first = Vec::new();
        let mut mapping = vec![0x01, 0x01];
        mapping.extend_from_slice(&((CLASS_STATION << 22) | peer_station).to_le_bytes());
        mapping.extend_from_slice(&((CLASS_STATION << 22) | my_station).to_le_bytes());
        mapping.extend_from_slice(&[0, 0]);
        first.push(mapping);
        if let Some(msg) = self.cls0_sub3_clone(pid, my_station, peer_station) {
            first.push(msg);
        }
        if let Some(msg) = self.cls0_sub1_clone(pid, my_station, peer_station) {
            first.push(msg);
        }
        self.send_bundle(pid, &first, now, out);
        // Our Station object (_DO_Station, class 3) next, before
        // any IDGenerator create naming us as master: in
        // both established captures
        // (host->guest 235403: cls3 ctr561 then cls5 from ctr563;
        // guest-as-host->fake 234232: cls3 ctr41 then cls5 ctr43)
        // the station object precedes the IDGenerator (class 5) objects, and a
        // burst without it crashed the guest (2026-12-13, twice:
        // alive through the mapping/cls0 bundle, dead before any
        // ACK for the IDGenerator (class 5) bundle). The UPDATE pair is the same
        // form a guest sends the host for its own station object
        // (and the form our proactive burst sent without crashing
        // the guest in lobby 22); the UPDATE handler creates the
        // object when missing (FUN_00596d70's missing-object path).
        let station_stream = {
            let peer = self.peers.get(&pid).expect("peer");
            self.station_stream(peer)
        };
        let station_handle = (CLASS_STATION << 22) | my_station;
        let station_msgs = vec![
            self.update_message(station_handle, 1, &station_stream),
            self.update_message(station_handle, 4, &[3, 0]),
        ];
        self.send_bundle(pid, &station_msgs, now, out);
        let mut messages = Vec::new();
        let mut handles = Vec::new();
        for (index, b0, b1) in CLS5_OBJECTS {
            let handle = self.handle_idx(my_station, CLASS_ID_GENERATOR, index);
            handles.push(handle);
            messages.push(self.create_message(
                pid,
                handle,
                &[b0, b1, 0, 0, 0xFE, 0xFF, 0x3F, 0x00],
            ));
        }
        self.peers.get_mut(&pid).expect("peer").established_cls5 = handles;
        self.send_bundle(pid, &messages, now, out);
        let mut singles = vec![self.create_message(
            pid,
            self.handle_idx(my_station, CLASS_PROMOTION_REFEREE, 1),
            &[],
        )];
        // A session has one clock, the host's. A game follows whichever
        // clock object it got last (read from its code), and offered a
        // second one it asked that some 50 times a second without ever
        // settling: its lobby countdown stood still (seen).
        if self.seat_warmer.is_some() {
            singles.push(self.create_message(
                pid,
                self.handle_idx(my_station, CLASS_SESSION_CLOCK, 3),
                &[],
            ));
        }
        singles.extend([
            self.create_message(
                pid,
                self.handle_idx(my_station, CLASS_LIVE_DO_ROOM, 6),
                &[0, 8],
            ),
            self.create_message(pid, self.handle_idx(my_station, CLASS_DO_MESSAGES, 4), &[]),
        ]);
        self.send_bundle(pid, &singles, now, out);
    }

    /// The host's method RESPONSE (`0x0B`) to one of our kind-0
    /// IDGenerator events. Its new range at offset 11, `[b0, b1, 0, 0]`,
    /// is the block granted to **this** station: unlike the dataset-1
    /// UPDATE broadcast (which names every station's allocation and can
    /// reach both stand-ins before their own), the response carries the
    /// counter of our own event and is delivered only to us. Vote on
    /// that block (`note_id_block`) and, once all 21 responses are in,
    /// send our own objects (the captured order).
    fn on_kind0_response(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        let start = u32_at(message, 11).unwrap_or(0);
        self.note_id_block(pid, start, 0x003F_FFFE);
        let from_host = self.room_host_pid.is_none_or(|host| host == pid);
        let counter = u16_at(message, 1).unwrap_or(0);
        let asked = self
            .peers
            .get_mut(&pid)
            .and_then(|peer| peer.id_requests.remove(&counter));
        if let (Some(class), Some(granted), true) = (asked, u32_at(message, 7), from_host) {
            self.class_blocks.entry(class).or_insert(granted >> 8);
        }
        let ready = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            if peer.kind0_sent && !peer.creates_sent {
                peer.kind0_answers += 1;
            }
            let answered = peer.kind0_answers;
            let total = peer.class5.len();
            log_debug!(
                "Stand-in {}: ID generator response start={start:#x} (PID {pid}, {answered}/{total} answered)",
                self.pid
            );
            peer.kind0_sent && !peer.creates_sent && total > 0 && answered >= total
        };
        if ready {
            self.send_own_objects(pid, now, out);
        }
    }

    /// A kind-0 event from the joining peer (bundle member type
    /// `0x0A` with the captured `[4,0,0,1,0,0]` tail) aimed at one
    /// of our established IDGenerator (class 5) objects: queue the UPDATE +
    /// RESPONSE pair (`cls5_answer_messages`); `on_netz` flushes
    /// them as one bundle at the end of the inbound bundle.
    fn on_kind0_event(&mut self, pid: u32, message: &[u8]) {
        if message.len() < 21 || message[15..21] != [4, 0, 0, 1, 0, 0] {
            return;
        }
        let counter = u16_at(message, 1).unwrap_or(0);
        let target = u32_at(message, 11).unwrap_or(0);
        let index = target & 0xFF;
        let Some(&(_, b0, b1)) = CLS5_OBJECTS.iter().find(|(i, _, _)| *i == index) else {
            log_debug!("Stand-in: kind-0 event for unknown IDGenerator (class 5) index {index} from PID {pid}");
            return;
        };
        let peer = self.peers.get_mut(&pid).expect("peer");
        if !peer.established_cls5.contains(&target) {
            log_debug!("Stand-in: kind-0 event for unexpected target {target:#x} from PID {pid}");
            return;
        }
        let position = peer
            .established_cls5
            .iter()
            .position(|&handle| handle == target)
            .unwrap_or(0);
        if peer.kind0_answered_mask & (1u32 << position) != 0 {
            return;
        }
        // A later joiner of a lobby we host gets the next block.
        let later = if self.seat_warmer.is_some() {
            (peer.peer_station & 0xFF).saturating_sub(2) as u8
        } else {
            0
        };
        let [upd, resp] = cls5_answer_messages(counter, target, b0, b1 + later);
        peer.pending_answers.push(upd);
        peer.pending_answers.push(resp);
        peer.kind0_answered_mask |= 1u32 << position;
        peer.kind0_answers_sent += 1;
        log_debug!(
            "Stand-in: seat warmer {} kind-0 event from PID {pid} target {target:#x} ({}/{} answered)",
            self.pid,
            peer.kind0_answers_sent,
            peer.established_cls5.len()
        );
    }

    /// Our station handle as `pid`'s side assigns it to us.
    fn station_of(&self, pid: u32) -> u32 {
        self.peers
            .get(&pid)
            .map_or(MY_STATION, |peer| peer.my_station)
    }

    fn update_message(&self, handle: u32, dataset: u8, stream: &[u8]) -> Vec<u8> {
        let mut m = vec![0x02];
        m.extend_from_slice(&handle.to_le_bytes());
        m.push(dataset);
        m.extend_from_slice(stream);
        m
    }

    /// A subtype-2 create with one dataset blob (`<ds id> <stream>`), or an
    /// empty blob when `stream` is empty.
    fn create_message(&mut self, pid: u32, handle: u32, stream: &[u8]) -> Vec<u8> {
        let counter = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            let counter = peer.create_counter;
            peer.create_counter = peer.create_counter.wrapping_add(1);
            counter
        };
        let mut m = vec![0x10];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&2u32.to_le_bytes());
        m.extend_from_slice(&handle.to_le_bytes());
        // Duplication master: the sender's station-object handle
        // (class 3, this station's number). The host writes
        // 0x00C00001 for itself on every session (matches
        // 171/246/262); writing our own station handle (not the
        // bare station number used before, and not the host's
        // 0x00C00001) is what lets the host register our
        // PlayerDOHandles into its slot table.
        let station = self.station_of(pid);
        m.extend_from_slice(&((CLASS_STATION << 22) | station).to_le_bytes());
        m.push(2);
        if stream.is_empty() {
            m.extend_from_slice(&4u32.to_le_bytes());
            m.extend_from_slice(&0u32.to_le_bytes());
        } else {
            let blob_len = stream.len() + 1;
            m.extend_from_slice(&((blob_len + 4) as u32).to_le_bytes());
            m.extend_from_slice(&(blob_len as u32).to_le_bytes());
            m.push(1);
            m.extend_from_slice(stream);
        }
        m
    }

    /// A class-30 physics updater create with an empty dataset,
    /// byte-mirroring the host's (subtype 2, blob total 5, data
    /// length 1, single zero byte; captured 2026-12-13). Our
    /// `create_message` cannot emit the zero dataset id.
    fn cls30_create_message(&mut self, pid: u32, handle: u32) -> Vec<u8> {
        let counter = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            let counter = peer.create_counter;
            peer.create_counter = peer.create_counter.wrapping_add(1);
            counter
        };
        let station = self.station_of(pid);
        let mut m = vec![0x10];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&2u32.to_le_bytes());
        m.extend_from_slice(&handle.to_le_bytes());
        m.extend_from_slice(&((CLASS_STATION << 22) | station).to_le_bytes());
        m.push(2);
        m.extend_from_slice(&5u32.to_le_bytes());
        m.extend_from_slice(&1u32.to_le_bytes());
        m.push(0);
        m
    }

    /// Create our lobby objects and send their datasets (the joiner's part).
    fn send_own_objects(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        // Optional start delay toward the room host (see
        // `start_delay`): hold the sync that completes the host's
        // countdown gate; the tick fallback retries after expiry.
        if self.room_host_pid == Some(pid) && !self.start_delay.is_zero() {
            let peer = self.peers.get(&pid).expect("peer");
            if now.duration_since(peer.created) < self.start_delay {
                return;
            }
        }
        let station_stream = {
            let peer = self.peers.get(&pid).expect("peer");
            if peer.creates_sent {
                return;
            }
            self.station_stream(peer)
        };
        let station = self.station_of(pid);
        // The IDGenerator answers arrive in a burst over several
        // generators; wait briefly for the first block to reach eight
        // votes and freeze (the block the host allocated for us, not
        // necessarily our station number). A split that never freezes
        // falls back to the majority after the short wait; the tick
        // fallback retries.
        if !self.id_block_frozen {
            let waited = self
                .peers
                .get(&pid)
                .and_then(|peer| peer.kind0_at)
                .map_or(Duration::MAX, |at| now.duration_since(at));
            if waited < Duration::from_secs(2) {
                return;
            }
        }
        log_info!(
            "Stand-in: sending our objects at block {} (station {station:#x}) to PID {pid}",
            self.own_block(station)
        );
        let peer_game_state = self.handle(station, CLASS_PEER_GAME_STATE);
        let setup = self.handle(station, CLASS_PLAYER_SETUP);
        let slot = self.handle(station, CLASS_PLAYER_DO_HANDLES);
        let live_station = self.handle(station, CLASS_LIVE_DO_STATION);
        let chat_participant = self.handle(station, CLASS_NET_CHAT_PARTICIPANT);
        let player_stream = self.player_data_stream();
        let vehicle_stream = self.vehicle_data_stream(pid);
        // Reference the gamemode/car handles the setup bundle will
        // create (per-peer indices, as in `send_own_setup`), not
        // zero: a real joiner's join-time slot already names its
        // planned objects, and the host introduces a station to
        // the other peers only once its slot is valid in the host
        // session - with zero refs the host never introduced us
        // to the guest (no TYPE01-third in host->guest traffic,
        // captured 2026-12-13), so the guest delayed its session
        // to us by ~30 s (the ack gate) and showed no row until
        // race setup. The objects themselves still arrive with
        // the owner bundle at setup, which updates the refs to
        // the then-current indices if an attempt was abandoned.
        let (planned_gamemode, planned_car) = {
            let peer = self.peers.get(&pid).expect("peer");
            (
                self.handle_idx(station, CLASS_GAME_MODE_UPDATER, peer.own_idx33),
                self.handle_idx(station, CLASS_PLAYER_UPDATER, peer.own_idx29),
            )
        };
        let slot_stream = self.slot_stream(
            planned_gamemode,
            1,
            peer_game_state,
            setup,
            planned_car,
            true,
            &self.name,
        );
        // Captured order (match 171): station datasets first, then our
        // creates with the player-setup datasets right after its create,
        // all in one bundle; then the slot and peer-state updates.
        // The class 19/22 create blobs carry two clock values (captured
        // in match 171); zeroes there leave the host's PlayerDOHandles
        // for this slot invalid, and its race-start gate never passes.
        let elapsed_us = now.duration_since(self.peers[&pid].created).as_micros() as u32;
        let stamp2 = elapsed_us.wrapping_add(52_027_408);
        // Live-station (class 19) and chat-participant (class 22)
        // create streams in the real joiner's form (captured
        // guest->host join bundle, 2026-12-13): two length words,
        // a small header, then the same elapsed/stamp pair both
        // creates carry, zero-padded (46 and 22 bytes). Our
        // earlier invented layouts were accepted by the host for
        // racing but may fail its join-completion validation -
        // the host never introduced us to the guest (no
        // TYPE01-third in host->guest traffic), which is what
        // makes the guest delay its session to us by ~30 s.
        let mut live_station_blob = vec![38u8, 0, 0, 0, 1, 0, 0, 0, 0, 1];
        live_station_blob.extend_from_slice(&elapsed_us.to_le_bytes());
        live_station_blob.extend_from_slice(&stamp2.to_le_bytes());
        live_station_blob.resize(46, 0);
        let mut chat_participant_stream = vec![18u8, 0, 0, 0, 14, 0, 0, 0, 1, 0, 0, 0, 0, 0];
        chat_participant_stream.extend_from_slice(&elapsed_us.to_le_bytes());
        chat_participant_stream.extend_from_slice(&stamp2.to_le_bytes());
        // The setup create blob is player data, then a marker byte, then
        // the vehicle segment in its create form (model, settings text,
        // rating word), as a real guest sends it.
        let mut blob25 = player_stream.clone();
        blob25.push(1);
        blob25.extend_from_slice(&self.vehicle_segment_stream(pid));
        let first = vec![
            self.update_message(station, 1, &station_stream),
            self.update_message(station, 4, &[3, 0]),
            // Peer-state create stream in the real joiner's form
            // (state as u32 at offset 4); our one-byte form was
            // accepted for racing, this matches the capture.
            self.create_message(pid, peer_game_state, &[6, 0, 0, 0, 2, 0, 0, 0, 1, 0]),
            self.create_message(pid, chat_participant, &chat_participant_stream),
            self.create_message(pid, live_station, &live_station_blob),
            self.create_message(pid, setup, &blob25),
            self.update_message(setup, 1, &player_stream),
            self.update_message(setup, 2, &vehicle_stream),
            self.create_message(pid, slot, &slot_stream),
        ];
        let second = vec![
            self.update_message(slot, 1, &slot_stream),
            self.update_message(peer_game_state, 1, &[2]),
            // The live-station dataset update a real joiner sends
            // right after its creates (same stream as the create
            // blob): the guest's sync/row for this station and its
            // load validation key on it (lobby 9: without it the
            // guest showed no row until the host start flush and
            // aborted 8 -> 12 at load).
            self.update_message(live_station, 1, &live_station_blob),
        ];
        if let Some(peer) = self.peers.get_mut(&pid) {
            peer.creates_sent = true;
            peer.vehicle_sent = Some(vehicle_stream.clone());
        }
        self.send_bundle(pid, &first, now, out);
        self.send_bundle(pid, &second, now, out);
    }

    fn station_stream(&self, peer: &Peer) -> Vec<u8> {
        if self.seat_warmer.is_some() {
            // Captured host Station dataset 1 (capture 064849): one URL and
            // the fixed station tail (flags plus the station's IPv4 at 48..52).
            let url = self.announce_url(peer);
            let mut stream = vec![1u8];
            stream.extend_from_slice(&((url.len() + 1) as u16).to_le_bytes());
            stream.extend_from_slice(url.as_bytes());
            stream.push(0);
            let mut tail = Self::STATION_TAIL;
            if let Some([a, b, c, d]) = Self::url_ipv4(&url) {
                tail[48..52].copy_from_slice(&[d, c, b, a]);
            }
            stream.extend_from_slice(&tail);
            return stream;
        }
        // Captured guest Station dataset 1 (match 155/171): the tunnel
        // address with sid=1 first, then the plain address twice (a real
        // game's other interfaces are unreachable placeholders here; the
        // session runs over the tunnel port in the first). The host needs
        // this three-URL guest form to finalize race setup; the seat-warmer
        // host's single-URL capture above is a different station role.
        let base = self.announce_url(peer);
        let urls = [format!("{base};sid=1"), base.clone(), base];
        let mut stream = vec![1u8];
        for url in &urls {
            stream.extend_from_slice(&((url.len() + 1) as u16).to_le_bytes());
            stream.extend_from_slice(url.as_bytes());
            stream.push(0);
        }
        stream.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0]);
        stream.resize(stream.len() + 15, 0);
        stream
    }

    fn player_data_stream(&self) -> Vec<u8> {
        self.player_data_stream_for(false)
    }

    fn host_player_data_stream(&self) -> Vec<u8> {
        self.player_data_stream_for(true)
    }

    fn player_data_stream_for(&self, host: bool) -> Vec<u8> {
        // A guest's ds1 prefix (`00 1c 00 00 00 42 00 00`, from captures):
        // the host-style `ff ff ff ff ff ff 00 00` is what a host writes
        // for its own player data, and applying it as a guest's at race
        // setup crashed the host (matches 213/214).
        let mut stream = if host {
            // Captured from the real host in capture 064849 (the earlier
            // stand-in guest used the other game's 00 1c 00 00 00 42 00 00).
            vec![0x00, 0x1C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        } else {
            vec![0x00, 0x1C, 0x00, 0x00, 0x00, 0x42, 0x00, 0x00]
        };
        stream.extend_from_slice(&[0x57, 0x4D, 0xBA, 0x68]);
        // The name field is 16 bytes including its NUL (see
        // docs/race-protocol.md, "Player data").
        // The published name is always the account/display name
        // the pool allocated this stand-in (a static AI-pool
        // surname in AI mode): one server-published name in
        // participant lists, player data and slot alike, so
        // lobby, records and toasts cannot desync between
        // surfaces.
        let mut name = self.name.as_bytes().to_vec();
        name.resize(16, 0);
        stream.extend_from_slice(&name[..16]);
        // Then, in stream offsets: an unknown byte the captures leave
        // uninitialised (zeroed here), the racing number shown in the
        // lobby (a byte; captures show 90 to 99), the 02 beside it in
        // those captures, the credits byte shown in the lobby (captures
        // show 0 to 10, the following three bytes always zero), and
        // padding. The number is 99 (the top of the range real
        // players' captures show): 255 was used before to make
        // stand-ins recognisable, but it plates as 55 (mod 100) on
        // the car and reads as -1 in signed fields - a sentinel
        // value slot logic uses elsewhere (e.g. sentinel lap counts).
        stream.extend_from_slice(&[0, 99, 2, 0, 0, 0, 0]);
        stream.truncate(35);
        stream.resize(35, 0);
        stream
    }

    /// The vehicle data to mirror on `pid`'s session: the host's
    /// captured data wherever we have it (the host is the first
    /// peer paired in the gathering), else this peer's own capture.
    /// Mirroring per peer made a guest see the stand-in carrying
    /// the guest's car instead of the host's.
    fn resolved_vehicle(&self, pid: u32) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        if let Some(host_pid) = self.host_pid {
            if let Some(host) = self.peers.get(&host_pid) {
                if host.host_vehicle_ds2.is_some() || host.host_vehicle_segment.is_some() {
                    return (
                        host.host_vehicle_ds2.clone(),
                        host.host_vehicle_segment.clone(),
                    );
                }
            }
        }
        let peer = &self.peers[&pid];
        (
            peer.host_vehicle_ds2.clone(),
            peer.host_vehicle_segment.clone(),
        )
    }

    /// The picked AI driver this stand-in presents as (`ai_slot`
    /// only): the pick recomputed from the current seed, difficulty
    /// and all peers' car models, at our own PID's index. None until
    /// all three inputs are captured.
    fn ai_driver(&self) -> Option<crate::aidrivers::Driver> {
        let drivers = self.ai_pick()?;
        let index = (self.pid as usize) % drivers.len();
        drivers.get(index).map(|driver| (*driver).clone())
    }

    /// Our vehicle dataset (class 25, ds2). In AI mode (`ai_slot`)
    /// always the picked driver's own car — the resolved capture
    /// as settings template with the model token swapped — so host
    /// mirroring can never override the AI selection; the capture
    /// still feeds the pick (a host car change re-rolls it, and
    /// `maybe_send_vehicle_update` then resends). Otherwise the
    /// resolved capture verbatim, so the stand-in carries the
    /// host's car. The synthesized Musclecar_01 stream is only the
    /// fallback before a capture.
    fn vehicle_data_stream(&self, pid: u32) -> Vec<u8> {
        if self.ai_slot {
            if let Some(driver) = self.ai_driver() {
                let (ds2, segment) = self.resolved_vehicle(pid);
                let template = ds2.or(segment).unwrap_or_else(|| {
                    let mut stream = vec![2, 0, 0, 0];
                    stream.extend_from_slice(b"Musclecar_01\0");
                    stream.resize(32, 0);
                    stream.extend_from_slice(&41u32.to_le_bytes());
                    stream
                });
                return with_model(&template, driver.car);
            }
        }
        let (ds2, segment) = self.resolved_vehicle(pid);
        if let Some(stream) = ds2 {
            return stream;
        }
        if let Some(segment) = segment {
            return segment;
        }
        let mut stream = vec![2, 0, 0, 0];
        stream.extend_from_slice(b"Musclecar_01\0");
        stream.resize(32, 0);
        stream.extend_from_slice(&41u32.to_le_bytes());
        stream
    }

    /// The vehicle segment of our class-25 create blob, in its
    /// create form (`[2, 0, 0, 0]`, model, settings text, rating
    /// word): in AI mode the picked driver's car (see
    /// `vehicle_data_stream`), else the resolved capture verbatim
    /// when we have one, else the dataset form, else the
    /// synthesized fallback.
    fn vehicle_segment_stream(&self, pid: u32) -> Vec<u8> {
        if self.ai_slot {
            if let Some(driver) = self.ai_driver() {
                let (ds2, segment) = self.resolved_vehicle(pid);
                let template = segment.or(ds2).unwrap_or_else(|| {
                    let mut segment = vec![2, 0, 0, 0];
                    segment.extend_from_slice(b"Musclecar_01\0");
                    segment.extend_from_slice(b"0|GAME_TYPE=1|G");
                    segment.extend_from_slice(&[0xB1, 0, 0, 0]);
                    segment
                });
                return with_model(&template, driver.car);
            }
        }
        let (ds2, segment) = self.resolved_vehicle(pid);
        if let Some(segment) = segment {
            return segment;
        }
        if let Some(stream) = ds2 {
            return stream;
        }
        let mut segment = vec![2, 0, 0, 0];
        segment.extend_from_slice(b"Musclecar_01\0");
        segment.extend_from_slice(b"0|GAME_TYPE=1|G");
        segment.extend_from_slice(&[0xB1, 0, 0, 0]);
        segment
    }

    /// A peer's car changed (its class-25 vehicle data arrived anew):
    /// resend our own dataset 2 to every established peer whose copy
    /// differs. In the default mode our car mirrors the room host's
    /// car on every session, so a host change reaches guests too; in
    /// AI mode the re-picked AI driver's car reaches every session as
    /// well (the pick is shared, not per recipient).
    fn maybe_send_vehicle_update(&mut self, now: Instant, out: &mut Vec<Out>) {
        let targets: Vec<u32> = self.peers.keys().copied().collect();
        for pid in targets {
            let vehicle = self.vehicle_data_stream(pid);
            let message = {
                let Some(peer) = self.peers.get_mut(&pid) else {
                    continue;
                };
                if !peer.creates_sent || peer.vehicle_sent.as_deref() == Some(&vehicle[..]) {
                    continue;
                }
                log_info!("Stand-in: following PID {pid}'s car change (vehicle data updated)");
                peer.vehicle_sent = Some(vehicle.clone());
                let setup = self.handle(self.station_of(pid), CLASS_PLAYER_SETUP);
                self.update_message(setup, 2, &vehicle)
            };
            self.send_bundle(pid, &[message], now, out);
        }
    }

    /// The owner's race-setup bundle, as a real guest sends it once
    /// the host has created its game-mode and car objects and
    /// finalized the slot (match 268, both directions recorded):
    /// create our own game-mode (43 bytes, sixteen zero stream
    /// bytes) and car (50 bytes, the parked grid stream), publish
    /// those handles in our own PlayerDOHandles, and step our peer
    /// state straight to 6. The host's gather passes on this: it
    /// registers the owner's handles into the slot table, where
    /// publishing the host's own handle copies (matches 220-262)
    /// never did. Sent once per setup attempt.
    fn send_own_setup(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        // A host that runs the race has no car of its own.
        if self.hosts_races() {
            return;
        }
        let station = self.station_of(pid);
        // The slot object is our own join-time create (index 1): a
        // real guest publishes its rematch bundle there too (match
        // 279 race 2: UPD on its own cls26 idx 1 while the host's
        // recreated slot object is idx 8).
        let slot = self.handle(station, CLASS_PLAYER_DO_HANDLES);
        let peer_game_state = self.handle(station, CLASS_PEER_GAME_STATE);
        let setup = self.handle(station, CLASS_PLAYER_SETUP);
        let (gamemode, car) = {
            let gamemodes = self.handle_idx(station, CLASS_GAME_MODE_UPDATER, 0);
            let cars = self.handle_idx(station, CLASS_PLAYER_UPDATER, 0);
            let peer = self.peers.get_mut(&pid).expect("peer");
            // States 6-7 included: with valid join-time slot refs
            // a guest steps to 6, then 7, on its own (mirroring its
            // host session) within ~100 ms of state 4 - before the
            // 1 s fallback elapses - and gating them out here
            // skipped the bundle entirely (lobbies 42 and 47:
            // guest stuck at 7, host waiting at load). The creates
            // are still what its gather needs.
            if peer.own_setup_sent || !(4..=7).contains(&peer.peer_state) {
                return;
            }
            // Fresh handle indices per attempt, as a real owner's
            // allocator increments (race 1 idx 1, race 2 idx 2).
            let gamemode = gamemodes | peer.own_idx33;
            let car = cars | peer.own_idx29;
            peer.own_idx33 = peer.own_idx33.wrapping_add(1);
            peer.own_idx29 = peer.own_idx29.wrapping_add(1);
            peer.own_setup_sent = true;
            peer.last_own_setup_at = Some(now);
            peer.own_gamemode = gamemode;
            peer.own_car = car;
            log_debug!(
                "Stand-in: sending owner setup bundle to PID {pid} gamemode={gamemode:#x} car={car:#x}"
            );
            // Our own step to 6: the host's following 6 is then not
            // echoed again, as at a guest (match 268).
            peer.peer_state = 6;
            (gamemode, car)
        };
        // The car's create stream, byte for byte as captured: the
        // parked grid state (compare `car_updates`).
        let car_create_stream: [u8; 23] = [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 8, 0x20, 0x80, 0, 0, 0x7F, 0xFF, 0xFF,
        ];
        // The creates go to every peer, as a real owner's do: the
        // guest's load gather validates our slot's referenced
        // objects in this session, so omitting them here left the
        // gamemode/car refs dangling (lobbies 10-13; the host's own
        // copies arriving over its session do not satisfy it).
        let mut messages = vec![
            self.create_message(pid, gamemode, &[0u8; 16]),
            self.create_message(pid, car, &car_create_stream),
        ];
        // The host creates a class-30 physics updater for this slot
        // in the host session (captured 2026-12-13); toward a guest
        // we are the session host for it, and without the object
        // the guest's load gather aborts the slot 8 -> 12 (lobby 22).
        if self.room_host_pid != Some(pid) {
            let physics = self.handle_idx(station, CLASS_PHYSICS_OBJECT_UPDATER, 1);
            messages.push(self.cls30_create_message(pid, physics));
        }
        // Human, matching the join-time slot create: the host
        // latches started-as-human either way, but a real guest
        // applies this update and an AI slot with no AI driver
        // assigned on its side aborts its load (lobby 8).
        let slot_stream =
            self.slot_stream(gamemode, 1, peer_game_state, setup, car, true, &self.name);
        if self.room_host_pid != Some(pid) {
            // Toward a guest: creates now, slot + peer-state updates
            // 500 ms later. The guest applies UPDATEs immediately
            // but processes CREATEs as deferred jobs, so the slot
            // update in the same bundle references gamemode/car
            // objects that do not exist yet on its side and its
            // gm/car fields stay zero (live scan, lobby 24: slot
            // copy gm=0 car=0 at race start; the gather then
            // aborts 8 -> 12). A real owner never hits this
            // because the host pre-creates its copies before the
            // bundle, so toward the host the bundle stays whole.
            // A single 500 ms gap sufficed for a PC guest (lobby 26:
            // slot refs populated, race loaded) but not the
            // ThinkPad guest (lobby 34: row never valid in the
            // lobby, abort 8 -> 12): its create-job queue drains
            // slower, so the slot stream repeats slot-only at
            // 1.5 s, 2.5 s and 4 s - an identical stream is
            // idempotent on the guest, and the repeats land after
            // the creates exist on its side regardless of drain
            // speed (cleared if the attempt resets to state 2/3).
            self.send_bundle(pid, &messages, now, out);
            if let Some(peer) = self.peers.get_mut(&pid) {
                peer.pending_slot_upd = vec![
                    (slot_stream.clone(), now + Duration::from_millis(500), true),
                    (
                        slot_stream.clone(),
                        now + Duration::from_millis(1500),
                        false,
                    ),
                    (
                        slot_stream.clone(),
                        now + Duration::from_millis(2500),
                        false,
                    ),
                    (slot_stream, now + Duration::from_millis(4000), false),
                ];
            }
            return;
        }
        messages.extend([
            self.update_message(slot, 1, &slot_stream),
            self.update_message(peer_game_state, 1, &[6]),
        ]);
        self.send_bundle(pid, &messages, now, out);
    }

    /// Send the owner's setup bundle once peer state 4 has been
    /// echoed and one of the triggers holds (see `send_own_setup`):
    /// the host finalized our slot; or this is a rematch (our car
    /// handle from a previous race is still recorded — at race 2
    /// the host may skip its finalize step entirely, which left
    /// setup looping at 3/4 in the same lobby after a first race),
    /// 1 s after peer state 4 so the host's batch has finished;
    /// or the host created our slot objects a little while ago
    /// (200 ms grace so a finalize step, when it comes, still goes
    /// first); or 1 s after this peer's peer-state-4 echo, for
    /// any peer - no host creates ever arrive on a guest session
    /// to trigger it, and without our bundle the guest waits at 4
    /// while the host's gather resets (lobby 35). This fallback
    /// used to require the peer to be marked established (or a
    /// rematch), but that flag is lost if the peer's record is
    /// replaced mid-session, and lobby 44's guest bundle then
    /// never sent at all (gather abort 8 -> 12): the 1 s delay
    /// alone keeps the host's batch safe on race 1 too.
    /// `tick` calls this too, for the delayed trigger.
    fn maybe_send_own_setup(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let ready = {
            let peer = &self.peers[&pid];
            !peer.own_setup_sent
                && (4..=7).contains(&peer.peer_state)
                && (peer.slot_finalized
                    || peer
                        .setup4_at
                        .is_some_and(|at| now.duration_since(at) >= Duration::from_secs(1))
                    || (peer.host_slot_objects
                        && peer.slot_objects_at.is_some_and(|at| {
                            now.duration_since(at) >= Duration::from_millis(200)
                        })))
        };
        if ready {
            self.send_own_setup(pid, now, out);
        }
    }

    #[allow(clippy::too_many_arguments)] // one per wire field, in order
    fn slot_stream(
        &self,
        gamemode: u32,
        local: u8,
        peer_game_state: u32,
        setup: u32,
        car: u32,
        human: bool,
        display_name: &str,
    ) -> Vec<u8> {
        let mut stream = Vec::with_capacity(35);
        stream.extend_from_slice(&gamemode.to_le_bytes());
        stream.push(local);
        let mut name = display_name.as_bytes().to_vec();
        name.resize(17, 0);
        stream.extend_from_slice(&name[..17]);
        stream.extend_from_slice(&peer_game_state.to_le_bytes());
        stream.extend_from_slice(&setup.to_le_bytes());
        stream.extend_from_slice(&car.to_le_bytes());
        stream.push(if human { 1 } else { 0 });
        stream
    }

    fn on_update(&mut self, pid: u32, message: &[u8], now: Instant, out: &mut Vec<Out>) {
        let handle = u32_at(message, 1).unwrap_or(0);
        let class = handle >> 22;
        let dataset = message[5];
        let stream = &message[6..];
        if class == CLASS_PLAYER_SETUP {
            log_debug!(
                "Stand-in: cls25 update from PID {pid} ds={dataset} len={} model_at={:?} peer_state={}",
                stream.len(),
                car_model_at(stream),
                self.peers[&pid].peer_state
            );
        }
        if class == CLASS_ID_GENERATOR && dataset == 1 && stream.len() >= 8 {
            // A dataset-1 UPDATE of an IDGenerator is broadcast to every
            // station when any station's kind-0 request allocates a
            // range; it names that station's block, not necessarily
            // ours (two stand-ins requesting in the same host tick both
            // see the first allocation before their own). Grants come
            // from the method RESPONSE to our own request
            // (`on_kind0_response`), never from these broadcasts.
            let start = u32::from_le_bytes([stream[0], stream[1], stream[2], stream[3]]);
            let size = u32::from_le_bytes([stream[4], stream[5], stream[6], stream[7]]);
            log_debug!(
                "Stand-in {}: ID generator broadcast update start={start:#x} size={size:#x} (PID {pid})",
                self.pid
            );
        }
        match class {
            // The room host's own lap and finish record (its game mode
            // object shares its car's index).
            CLASS_GAME_MODE_UPDATER if dataset == 1 && stream.len() == 16 && self.ai_slot => {
                let car = self.peers[&pid].peer_car;
                if self.race_host_pid() == Some(pid)
                    && car != 0
                    && handle & 0x3F_FFFF == car & 0x3F_FFFF
                {
                    self.mirror_game_mode(stream, now, out);
                }
            }
            CLASS_PEER_GAME_STATE => {
                let value = stream.first().copied().unwrap_or(0);
                let ai_slot = self.ai_slot;
                let previous = {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    let previous = peer.peer_state;
                    peer.peer_state = value;
                    if value == 2 {
                        if !ai_slot {
                            peer.racing = false;
                        }
                        // Setup was abandoned; the handles it assigned
                        // are deleted host-side, so the next attempt
                        // sends the owner's bundle again. `own_car`
                        // stays: it marks a rematch (see its field).
                        peer.slot_finalized = false;
                        peer.host_slot_objects = false;
                        peer.slot_objects_at = None;
                        peer.own_setup_sent = false;
                        peer.load_events_sent = false;
                        peer.kind69_sent = false;
                        peer.kind69_stage2 = None;
                        peer.pending_slot_upd.clear();
                        if !ai_slot {
                            // AI stand-ins clean these up together once
                            // every human peer has finished or is back in
                            // the lobby (see `maybe_leave_ai_race`).
                            peer.own_gamemode = 0;
                            peer.host_copy_handles.clear();
                        }
                    }
                    if value == 9 {
                        peer.racing = true;
                    }
                    if value == 4 && previous < 4 {
                        peer.setup4_at = Some(now);
                    }
                    previous
                };
                if value != previous {
                    log_debug!("Stand-in: host peer state {previous} -> {value} (PID {pid})");
                    if value == 3 && previous != 3 {
                        // A new setup attempt (first race, a retry
                        // after peer state 2, or a rematch straight
                        // from 9): forget the last attempt's trigger
                        // state. `own_car` stays: it marks a rematch.
                        self.follow_history.clear();
                        self.grid = None;
                        self.drive_waiting = false;
                        self.lost_since = None;
                        self.corrected = None;
                        self.respawning = None;
                        self.anchor = None;
                        self.lost_at = None;
                        self.fired.clear();
                        self.drive = None;
                        self.drive_last = None;
                        self.drive_checked = false;
                        let peer = self.peers.get_mut(&pid).expect("peer");
                        peer.slot_finalized = false;
                        peer.host_slot_objects = false;
                        peer.slot_objects_at = None;
                        peer.setup4_at = None;
                        peer.own_setup_sent = false;
                        peer.load_events_sent = false;
                        peer.kind69_sent = false;
                        peer.kind69_stage2 = None;
                        peer.pending_slot_upd.clear();
                        peer.host_copy_handles.clear();
                        peer.racing = false;
                    }
                    if value >= 3 && previous < 3 {
                        self.setup_race(pid, now, out);
                    }
                    // Step our own peer state along with the peer's.
                    let peer_game_state = self.handle(self.station_of(pid), CLASS_PEER_GAME_STATE);
                    let update = self.update_message(peer_game_state, 1, &[value]);
                    self.send_bundle(pid, &[update], now, out);
                    // Right after the peer-state 4 echo, the owner's
                    // setup bundle follows if the host has finalized
                    // our slot (match 268).
                    self.maybe_send_own_setup(pid, now, out);
                    // At load the host sends a guest race-progress
                    // and car-state placed events for every car
                    // (captured 2026-12-13); toward a guest we mirror
                    // both for our car at peer state 7, before it
                    // steps to 8: without them its load gather
                    // aborts 8 -> 12 (lobbies 19/21). The host gets
                    // neither: it places our car itself. The
                    // kind-0x69 timer event is NOT sent here: it
                    // goes at peer state 9 (below), after the host's
                    // own stage-1, for clock-frame reasons.
                    // A server-run race (`hosted_track` marks its stand-in)
                    // has no car for us or for the host to place.
                    if value == 7
                        && self.room_host_pid != Some(pid)
                        && !self.hosts_races()
                        && self.hosted_track.is_none()
                    {
                        let send = {
                            let peer = self.peers.get_mut(&pid).expect("peer");
                            let send = !peer.load_events_sent;
                            peer.load_events_sent = true;
                            send
                        };
                        if send {
                            self.send_race_progress_event(pid, now, out);
                            self.send_placed_event(pid, now, out);
                        }
                    }
                    // Not handing the slot to the AI at peer state 7
                    // (`send_ai_slot_flip`): the host ignores the flip
                    // (it latches `mStartedAsHumanPlayer` at slot-copy
                    // creation) but a real guest applies it, so in a
                    // combined lobby the guest's slot state diverged
                    // from the host's and it aborted 8 -> 12 at load
                    // (lobby 6, 2026-12-13).
                    if value == 9 {
                        // Kind-0x69 stage-1 toward a guest, AFTER
                        // the host's stage-1 (sent at its load in
                        // the host->guest session's frame). Ours
                        // carries the tapped host->guest session
                        // clock (`clock_for`): the stage expiry is
                        // then host-now + 60 s in the same frame as
                        // the host's own event (and as the offset
                        // the guest measures from our
                        // SyncResponses), so its timer starts at 60
                        // and stays pooled with the host session.
                        // (Adopt-once guest framing drifted through
                        // load pauses and froze it at 0, lobby 43;
                        // the host->fake adopted clock used the
                        // wrong per-session epoch and jumped it back
                        // 13 s, lobby 44; the guest's own frame
                        // jumped its countdown +8 s when our pulses
                        // started pooling, lobby 47.)
                        // Ours goes last; the stage-2 mirror is
                        // scheduled behind the host's own phase
                        // boundary (`tick`). The session stays up
                        // (we quit by peer-state, not disconnect),
                        // so the guest receives it.
                        if self.room_host_pid != Some(pid) {
                            let guest_clock = self.clock_for(pid, now);
                            let clock = {
                                let peer = self.peers.get_mut(&pid).expect("peer");
                                if peer.kind69_sent {
                                    None
                                } else {
                                    peer.kind69_sent = true;
                                    Some(guest_clock)
                                }
                            };
                            if let Some(clock) = clock {
                                self.send_kind69_event(pid, clock, 60_000, now, out);
                                if let Some(peer) = self.peers.get_mut(&pid) {
                                    peer.kind69_stage2 = Some((
                                        clock.wrapping_add(60_000),
                                        now + Duration::from_millis(60_250),
                                    ));
                                }
                            }
                        }
                        // After the echo above: in the default mode
                        // quit the race (peer state 2, stay in the
                        // room - see `start_race`). In AI mode stay in
                        // the race like a real player: keep the session
                        // at 9, keep our objects and send our own car
                        // updates following the host (`ai_car_state`).
                        // The echo bundle above still needs the live
                        // session first.
                        if self.ai_slot {
                            log_info!(
                                "Stand-in: racing in AI mode (peer state 9 on PID {pid}, following the room host's car)"
                            );
                            self.send_ai_car_updates(now, out);
                        } else {
                            self.start_race(pid, now, out);
                        }
                    }
                }
                if self.ai_slot {
                    self.maybe_leave_ai_race(now, out);
                }
            }
            CLASS_GAME_SETUP => {
                // Game setup: difficulty in the high nibble of the
                // stream's first byte (`<difficulty << 4 | flag>`),
                // track in the third (`<mode> <track>`).
                let peer = self.peers.get_mut(&pid).expect("peer");
                if let Some(byte) = stream.first() {
                    peer.difficulty = Some(byte >> 4);
                }
                if let Some(track) = stream.get(2) {
                    peer.track = Some(*track);
                }
            }
            CLASS_ROOM_STATE => {
                let peer = self.peers.get_mut(&pid).expect("peer");
                // The seed stamp leads the stream (message offset 6).
                if let Some(seed) = u32_at(message, 6) {
                    peer.room_seed = seed;
                }
                for (index, slot) in peer.room_slots.iter_mut().enumerate() {
                    if let Some(handle) = u32_at(message, 14 + 4 * index) {
                        *slot = handle;
                    }
                }
            }
            CLASS_PLAYER_DO_HANDLES if dataset == 1 && stream.len() >= 35 => {
                if self.peers[&pid].peer_state >= 9 {
                    // Race end (peer state 9 -> 11): a real guest
                    // echoes each host slot update twice with the
                    // local byte cleared, on top of acking the
                    // subtype-1 migrations that arrive with it
                    // (match 279, race-1 end). The fake acked the
                    // migrations but never echoed, and the public
                    // rematch then never passed the host's gather:
                    // a slot updater stayed flagged migrating.
                    let mut echo = stream.to_vec();
                    echo[4] = 0;
                    let messages = vec![
                        self.update_message(handle, 1, &echo),
                        self.update_message(handle, 1, &echo),
                    ];
                    self.send_bundle(pid, &messages, now, out);
                }
                let gamemode = u32_at(stream, 0).unwrap_or(0);
                let car = u32_at(stream, 30).unwrap_or(0);
                // A sender's own player slot carries `local` = 1 and
                // names its own car handle: remember it so the room
                // host's car updates can be told apart from other cars
                // on that session and followed in AI mode.
                if stream.get(4).copied().unwrap_or(0) != 0 && (car >> 22) == CLASS_PLAYER_UPDATER {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    if peer.peer_car != car {
                        log_debug!("Stand-in: PID {pid}'s own player car handle is {car:#x}");
                        peer.peer_car = car;
                    }
                }
                // The host broadcasts this update on its own
                // PlayerDOHandles, carrying the game-mode and car
                // handles it just created for one slot as it
                // finalizes that slot. Our slot is the one whose car
                // handle's middle byte is our station number as the
                // host numbers it (or one less); the host's own slot
                // (index 7 in every capture) is never ours. Mark the
                // slot finalized: the owner's bundle answers it,
                // after our peer-state 4 echo (match 268).
                let mid = (car >> 8) & 0xFF;
                let station_mid = self.peers[&pid].my_station & 0xFF;
                let mine = car != 0
                    && gamemode != 0
                    && (car & 0xFF) != 7
                    && (mid == station_mid || mid == self.peers[&pid].my_index());
                if mine {
                    self.peers.get_mut(&pid).expect("peer").slot_finalized = true;
                    self.maybe_send_own_setup(pid, now, out);
                }
            }
            CLASS_PLAYER_UPDATER if dataset == 1 && stream.len() == 23 => {
                let mut race_sample = None;
                {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    if peer.grid_state.is_none() && stream[21] == 0xFF && stream[22] == 0xFF {
                        peer.grid_state = Some(stream.to_vec());
                    }
                    // The room host's own racing car updates: remember
                    // the latest states for the stand-in to follow in
                    // AI mode (a real grid/race state names a real
                    // track node, not the 0xFFFF lobby placeholder).
                    let node = u16::from_le_bytes([stream[21], stream[22]]);
                    if self.ai_slot
                        && node != 0xFFFF
                        && peer.peer_car != 0
                        && handle == peer.peer_car
                    {
                        let mut state = [0u8; 23];
                        state.copy_from_slice(stream);
                        race_sample = Some(state);
                    }
                }
                if let Some(state) = race_sample {
                    if self.race_host_pid() == Some(pid) {
                        if self.follow_history.is_empty() {
                            log_info!(
                                "Stand-in: following PID {pid}'s own car {handle:#x} in AI mode (first state, node {})",
                                u16::from_le_bytes([state[21], state[22]])
                            );
                        }
                        self.push_follow_sample(now, state);
                        self.send_ai_car_updates(now, out);
                    }
                }
            }
            CLASS_PLAYER_SETUP if dataset == 2 && car_model_at(stream).is_some() => {
                // The peer's vehicle data (its car, as a dataset):
                // keep it verbatim — ours mirrors it, and a change
                // is followed at once (see `vehicle_data_stream`).
                // Inside the start window (peer state 7, the last
                // seconds before racing) a car change is blocked:
                // our published car stays frozen for the match.
                let changed = {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    if peer.peer_state >= 7 {
                        log_info!(
                            "Stand-in: blocked PID {pid}'s car change inside the start window (peer state {})",
                            peer.peer_state
                        );
                        false
                    } else {
                        let changed = peer.host_vehicle_ds2.as_deref() != Some(stream);
                        if changed {
                            peer.host_vehicle_ds2 = Some(stream.to_vec());
                        }
                        changed
                    }
                };
                if changed {
                    self.maybe_send_vehicle_update(now, out);
                }
            }
            _ => {}
        }
        // A capture or any participant's car change above may complete
        // or re-roll the pick: publish the picked car everywhere it differs.
        self.maybe_send_ai_vehicle(now, out);
    }

    /// The room's race setup: difficulty (class 24) and seed (class 27)
    /// are room-wide, so take them from the room host when it has sent
    /// them and otherwise from whichever peer has.
    fn room_setup(&self) -> Option<(u8, u32)> {
        let prefer_host = self.room_host_pid.or(self.host_pid);
        let ordered = prefer_host
            .and_then(|host| self.peers.get(&host))
            .into_iter()
            .chain(self.peers.values());
        let mut difficulty = None;
        let mut seed = 0;
        for peer in ordered {
            if difficulty.is_none() {
                difficulty = peer.difficulty;
            }
            if seed == 0 {
                seed = peer.room_seed;
            }
            if difficulty.is_some() && seed != 0 {
                break;
            }
        }
        Some((difficulty?, seed)).filter(|(_, seed)| *seed != 0)
    }

    /// The AI drivers predicted for this lobby's race, from the room's
    /// seed and difficulty and **every** peer's latest captured car
    /// model, not just the host's. The pick bands candidates by rating
    /// distance from the players' cars, so any participant's car change
    /// re-rolls it; models are followed until the start window (peer
    /// state 7), as vehicle mirroring is.
    fn ai_pick(&self) -> Option<Vec<&'static crate::aidrivers::Driver>> {
        let (difficulty, seed) = self.room_setup()?;
        let mut cars: Vec<String> = Vec::new();
        for peer in self.peers.values() {
            let model = peer
                .host_vehicle_ds2
                .as_deref()
                .and_then(model_string)
                .or_else(|| peer.host_vehicle_segment.as_deref().and_then(model_string));
            if let Some(model) = model {
                if !cars.contains(&model) {
                    cars.push(model);
                }
            }
        }
        // No fallback through vehicle_data_stream here: in AI mode
        // that calls back into ai_pick (via ai_driver), and with
        // seed+difficulty captured before any car model (the host's
        // join bundle order) that recursed until the tunnel thread
        // overflowed its stack and the server died (2026-12-12,
        // lobby 14: stand-ins vanished from the lobby).
        if cars.is_empty() {
            return None;
        }
        let references: Vec<&str> = cars.iter().map(String::as_str).collect();
        crate::aidrivers::pick(&references, difficulty, seed)
    }

    /// Once seed, difficulty and a car model are all known (`ai_slot`
    /// only), publish the picked AI driver's own car as our vehicle
    /// dataset if what is out there differs (first prediction, or a
    /// re-pick after a car change re-rolls the pick). The published
    /// *name* never changes: it is the pool display name (a static
    /// full-pool surname, see `standin_display_name` in
    /// matchmaking), identical in participant lists, player data,
    /// slot, records and the host's "player left" toast - one
    /// server-published name, so lobby and game cannot desync.
    /// Only the car follows the per-race pick. Which driver: pool
    /// PIDs are allocated consecutively, so our own `pid % picks`
    /// gives consecutive stand-ins consecutive picked drivers (the
    /// host's own assignment, if the slot becomes a genuine AI
    /// slot, is separate).
    fn maybe_send_ai_vehicle(&mut self, now: Instant, out: &mut Vec<Out>) {
        if !self.ai_slot {
            return;
        }
        let Some(driver) = self.ai_driver() else {
            return;
        };
        let targets: Vec<u32> = self.peers.keys().copied().collect();
        for pid in targets {
            let vehicle = self.vehicle_data_stream(pid);
            let send = {
                let peer = &self.peers[&pid];
                peer.creates_sent && peer.vehicle_sent.as_deref() != Some(&vehicle[..])
            };
            if !send {
                continue;
            }
            log_info!(
                "Stand-in: publishing picked AI car {} for stand-in {} (to PID {pid}): {} (#{})",
                model_string(&vehicle).unwrap_or_default(),
                self.pid,
                driver.name,
                driver.number
            );
            self.peers.get_mut(&pid).expect("peer").vehicle_sent = Some(vehicle.clone());
            let setup = self.handle(self.station_of(pid), CLASS_PLAYER_SETUP);
            let message = self.update_message(setup, 2, &vehicle);
            self.send_bundle(pid, &[message], now, out);
        }
    }

    /// Hand our slot to the AI: republish our PlayerDOHandles with
    /// the human byte cleared (`mIsHumanPlayer`), everything else
    /// exactly as the owner bundle sent it. This is the update a
    /// host relays when a player quits mid-race and the slot is
    /// remapped onto an AI driver (`mStartedAsHumanPlayer` stays
    /// set, so the countdown gate — already passed — and slot
    /// population are unaffected). Sent at peer state 7, after
    /// the owner bundle registered the slot and the host
    /// populated the AI slots. Currently not called (see the
    /// peer-state handler).
    #[allow(dead_code)]
    fn send_ai_slot_flip(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let station = self.station_of(pid);
        let slot = self.handle(station, CLASS_PLAYER_DO_HANDLES);
        let peer_game_state = self.handle(station, CLASS_PEER_GAME_STATE);
        let setup = self.handle(station, CLASS_PLAYER_SETUP);
        let (gamemode, car) = {
            let peer = self.peers.get(&pid).expect("peer");
            (peer.own_gamemode, peer.own_car)
        };
        if gamemode == 0 || car == 0 {
            return;
        }
        log_info!(
            "Stand-in: handing PID {pid}'s slot to the AI (human byte cleared at peer state 7)"
        );
        // Which AI drivers this race picks (see `ai_pick`): if the
        // slot became a genuine AI slot, these are its names, cars
        // and liveries.
        if let Some(drivers) = self.ai_pick() {
            log_info!(
                "Stand-in: predicted AI drivers: {}",
                format_drivers(&drivers)
            );
        }
        let stream = self.slot_stream(gamemode, 1, peer_game_state, setup, car, false, &self.name);
        self.send_bundle(pid, &[self.update_message(slot, 1, &stream)], now, out);
    }

    /// Peer state reached race setup: refresh our player and vehicle
    /// data, as a real guest does at peer state 3 (match 268). The
    /// host then creates its copies of our car and game-mode objects
    /// (as for a real guest); our own copies follow at the host's
    /// finalize step, in `send_own_setup`.
    fn setup_race(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let station = self.station_of(pid);
        let setup = self.handle(station, CLASS_PLAYER_SETUP);
        let vehicle = self.vehicle_data_stream(pid);
        let messages = vec![
            self.update_message(setup, 1, &self.player_data_stream()),
            self.update_message(setup, 2, &vehicle),
        ];
        // No slot flip here either (see the peer-state handler): the
        // state-3 refresh used to republish our slot with the human
        // byte cleared and zeroed gamemode/car handles. The host
        // ignores it, but a real guest queues it through the
        // countdown with an invalid slot (no row, load abort).
        self.peers.get_mut(&pid).expect("peer").vehicle_sent = Some(vehicle);
        self.send_bundle(pid, &messages, now, out);
    }

    /// Peer state reached racing (9): the race is loaded and our
    /// cars are placed on the grid. They must not stay there as
    /// obstacles, and we must not leave the room either. Park
    /// the car under the track first (`parked_state`, sent from
    /// the owner bundle onward and in a burst here; the mesh the
    /// host keeps is then under the track surface — deleting
    /// objects alone does not move it, seen 2026-12-12). Then
    /// step the peer state back to 2 (lobby) and delete our car
    /// and game-mode objects (NetZ type 0x04, `<handle>`; the
    /// format is assumed from the dispatch table,
    /// `docs/race-protocol.md`), together with the host's own
    /// copies of them for our slot (the handles it renders) —
    /// but keep the session and our slot object: that is
    /// quitting the *race*, as a real guest backing out does,
    /// not leaving the room. A DISCONNECT instead read as
    /// leaving entirely: the host purged our lobby row at load
    /// ("ARMSTRONG HAS LEFT THE ROOM"), the lobby dropped below
    /// the countdown count after the race, and no rematch could
    /// form (seen live 2026-12-12 in both the lobby-return and
    /// rematch paths; a real guest on the ThinkPad kept its row
    /// through the same transitions). Staying connected also
    /// keeps the match-279 lifecycle: the host steps this
    /// session 10 -> 11 -> 2 at race end (we echo its slot
    /// updates as before), and a rematch runs setup on the live
    /// session. Called after the peer-state 9 echo, which still
    /// needs the live session.
    fn start_race(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        // Quit the race on every established session, not just
        // the one that reported racing: a guest session may
        // never step to 9 itself, and leaving it up keeps our
        // car parked on that screen (and its peer-state echoes
        // coming). Sessions that never completed the lobby join
        // (no creates sent: a guest that stalled syncing with
        // us) are left alone - there is no race presence to quit.
        let targets: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.my_id != 0 && peer.peer_sig != [0; 4] && peer.creates_sent)
            .map(|(other, _)| *other)
            .collect();
        if !targets.contains(&pid) {
            return;
        }
        log_info!(
            "Stand-in: quitting the race at load (peer state 2, staying in the room) on {} session(s)",
            targets.len()
        );
        for target in targets {
            self.quit_race(target, now, out, true);
        }
    }

    /// Reports a player's laps and finish as our car's own, on every
    /// session: the game lists on its results screen what each station says
    /// of its car, and our car runs no laps of its own to count.
    fn mirror_game_mode(&mut self, record: &[u8], now: Instant, out: &mut Vec<Out>) {
        let targets: Vec<(u32, u32)> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.own_gamemode != 0 && peer.creates_sent)
            .map(|(pid, peer)| (*pid, peer.own_gamemode))
            .collect();
        for (pid, gamemode) in targets {
            let update = self.update_message(gamemode, 1, record);
            self.send_bundle(pid, &[update], now, out);
        }
    }

    /// Once every human peer sharing our sessions is back in lobby state 2,
    /// the AI stand-in leaves the race for the lobby too: park the car,
    /// delete the race objects and reset the slot. Until then it follows
    /// their finish states (10, 11), so that it is still in the race when
    /// the results are counted.
    fn maybe_leave_ai_race(&mut self, now: Instant, out: &mut Vec<Out>) {
        if !self.ai_slot {
            return;
        }
        let targets: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.my_id != 0 && peer.peer_sig != [0; 4] && peer.creates_sent)
            .map(|(pid, _)| *pid)
            .collect();
        if targets.is_empty() {
            return;
        }
        let raced = targets.iter().any(|pid| self.peers[pid].racing);
        let all_done = targets.iter().all(|pid| self.peers[pid].peer_state == 2);
        if !(raced && all_done) {
            return;
        }
        log_info!(
            "Stand-in: leaving the race for the lobby (all {} human peer(s) in the lobby) on {} session(s)",
            targets.len(),
            targets.len()
        );
        for target in targets {
            self.quit_race(target, now, out, true);
        }
    }

    /// Sends parked car updates on our own car handle toward `target` (a
    /// short burst, since they are unreliable and the DELETE right behind
    /// them would otherwise leave the mesh at its last race position).
    fn send_parked_burst(&mut self, target: u32, now: Instant, out: &mut Vec<Out>) {
        if !self.ai_slot {
            for _ in 0..3 {
                self.car_updates(target, now, out);
            }
            return;
        }
        let Some(&car) = self.peers.get(&target).map(|peer| &peer.own_car) else {
            return;
        };
        if car == 0 {
            return;
        }
        let clock = self.clock_for(target, now);
        let state = {
            let peer = self.peers.get(&target).expect("peer");
            Self::parked_state(peer, clock)
        };
        let payload = bundle(&[self.update_message(car, 1, &state)]);
        for _ in 0..3 {
            self.send_unreliable(target, &payload, out);
        }
    }

    /// Leaves the race for the lobby on `target`: parks the car, optionally
    /// announces our peer state 2, deletes our car and game-mode objects
    /// and resets the per-race slot state, keeping the session alive.
    fn quit_race(&mut self, target: u32, now: Instant, out: &mut Vec<Out>, announce: bool) {
        self.send_parked_burst(target, now, out);
        if announce {
            let station = self.station_of(target);
            let peer_game_state = self.handle(station, CLASS_PEER_GAME_STATE);
            self.send_bundle(
                target,
                &[self.update_message(peer_game_state, 1, &[2])],
                now,
                out,
            );
        }
        let handles = {
            let peer = self.peers.get(&target).expect("peer");
            let mut handles: Vec<u32> = [peer.own_car, peer.own_gamemode]
                .into_iter()
                .filter(|handle| *handle != 0)
                .collect();
            for handle in &peer.host_copy_handles {
                if !handles.contains(handle) {
                    handles.push(*handle);
                }
            }
            handles
        };
        if !handles.is_empty() {
            let messages: Vec<Vec<u8>> = handles
                .iter()
                .map(|handle| {
                    let mut m = vec![0x04];
                    m.extend_from_slice(&handle.to_le_bytes());
                    m
                })
                .collect();
            self.send_bundle(target, &messages, now, out);
        }
        // Same setup reset the peer-state-2 handler applies when the host
        // steps us back, but in place: the PRUDP session, signatures,
        // reliable counters, objects and clock all stay (we remain in the
        // room). `own_car` stays set: it marks the rematch path in
        // `maybe_send_own_setup`.
        let peer = self.peers.get_mut(&target).expect("peer");
        peer.peer_state = 2;
        peer.racing = false;
        peer.slot_finalized = false;
        peer.host_slot_objects = false;
        peer.slot_objects_at = None;
        peer.setup4_at = None;
        peer.own_setup_sent = false;
        peer.last_own_setup_at = None;
        peer.own_gamemode = 0;
        peer.host_copy_handles.clear();
    }

    /// A station clock pulse: an RMC call on the SessionClock object
    /// (target handle in this session's numbering). The method ID is fixed by the class
    /// registration (AdjustTime 11, SyncRequest 12, SyncResponse 13 —
    /// read from the retail executable's `_DOC_SessionClock` constructor,
    /// confirmed by captures); it does not vary by station. The
    /// Flags word is fixed per method (0x043C request, 0x083C
    /// response in all captures, both stations); only the Source
    /// station varies.
    fn clock_packet(&mut self, pid: u32, now: Instant) -> Vec<u8> {
        // The SessionClock handle in this session's numbering (mid
        // byte = our station - 1), as the peer addresses it: a
        // hardcoded mid-0 handle made a real guest drop every clock
        // packet (it retries SyncRequest every 20 ms for 30 s, then
        // times out: the +30 s ack, missing row and load abort in
        // combined lobbies, 2026-12-13).
        let target = self.clock_target(self.station_of(pid));
        let clock = self.clock_for(pid, now);
        let peer = self.peers.get_mut(&pid).expect("peer");
        let counter = peer.next_counter();
        let mut body = Vec::new();
        body.extend_from_slice(&counter.to_le_bytes());
        body.extend_from_slice(&0x043Cu16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&peer.my_station.to_le_bytes());
        body.extend_from_slice(&target.to_le_bytes());
        body.extend_from_slice(&CLOCK_SYNC_REQUEST.to_le_bytes());
        body.extend_from_slice(&(clock as u64).to_le_bytes());
        netz_packet(0x0A, &body)
    }

    /// The reply to the peer's clock pulse (SyncResponse, method 13):
    /// the peer's clock echoed, our own clock, and zero.
    fn sync_response_packet(&mut self, pid: u32, echoed: u64, now: Instant) -> Vec<u8> {
        let target = self.clock_target(self.station_of(pid));
        let clock = self.clock_for(pid, now);
        log_debug!(
            "Stand-in {}: clock answer to PID {pid}: theirs {echoed}, ours {clock}",
            self.pid
        );
        let peer = self.peers.get_mut(&pid).expect("peer");
        let counter = peer.next_counter();
        let mut body = Vec::new();
        body.extend_from_slice(&counter.to_le_bytes());
        body.extend_from_slice(&0x083Cu16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&peer.my_station.to_le_bytes());
        body.extend_from_slice(&target.to_le_bytes());
        body.extend_from_slice(&CLOCK_SYNC_RESPONSE.to_le_bytes());
        body.extend_from_slice(&echoed.to_le_bytes());
        body.extend_from_slice(&(clock as u64).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        netz_packet(0x0A, &body)
    }

    /// Our car state with the car parked under the track: the
    /// captured grid state's motion and orientation, but the
    /// position rewritten to a moderate drop below track node 0
    /// (node bytes zeroed, y = -300 m relative to that node).
    /// Far-off positions were ignored (node 0xFFFF) or rejected
    /// (node 0 with a huge offset), both seen 2026-12-12, so the
    /// drop stays in the range a real relative position could
    /// plausibly reach. Deleting our objects at race load leaves
    /// the host's rendered mesh at its last position (seen
    /// 2026-12-12), so parking it under the track is what takes
    /// it off the grid.
    fn parked_state(peer: &Peer, clock: u32) -> Vec<u8> {
        let mut state = peer.grid_state.clone().unwrap_or_else(|| {
            vec![
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 8, 0x20, 0x80, 0, 0, 0x7F, 0xFF, 0xFF,
            ]
        });
        state.resize(23, 0);
        state[0..2].copy_from_slice(&f16_bits(0.0).to_le_bytes());
        state[2..4].copy_from_slice(&f16_bits(-300.0).to_le_bytes());
        state[4..6].copy_from_slice(&f16_bits(0.0).to_le_bytes());
        state[21] = 0;
        state[22] = 0;
        let ticks = (clock & 0x7FFF) as u16;
        state[18..20].copy_from_slice(&ticks.to_le_bytes());
        state
    }

    /// One parked car update on our own car handle, as a real
    /// owner's car updates go out (match 268), not on the host's
    /// copy. Sent from the owner bundle onward (`tick`), and in a
    /// burst at race load before the quit (`start_race`).
    /// The car-state placed event (kind `0x67`, state 3) for our
    /// slot, cloned from captures (match 346: header word
    /// `04 10 00 00`, sender station handle, our cDOMessages
    /// (class 23) handle as target, method 15). Sent at peer state
    /// 8, after the owner bundle: a real guest processes this
    /// session's queued messages in bursts flushed at load, and a
    /// placement queued before our car/gamemode creates aborted
    /// its load 8 -> 12 (lobby 7, 2026-12-13; with no placement at
    /// all the guest stalled ~5 s at 7 in lobbies 36-38). Car index
    /// is our station number minus one, as in the captures (host
    /// car 0, ours 2).
    fn send_placed_event(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let car_index = (self.station_of(pid) & 0xFF).saturating_sub(1);
        self.send_car_state_event(pid, car_index, CAR_STATE_PLACED, now, out);
    }

    fn send_car_state_event(
        &mut self,
        pid: u32,
        car_index: u32,
        state: u32,
        now: Instant,
        out: &mut Vec<Out>,
    ) {
        let station = self.station_of(pid);
        let clock = self.clock_for(pid, now);
        let counter = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            peer.next_counter()
        };
        let mut m = vec![0x0a];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&[0x04, 0x10, 0, 0]);
        m.extend_from_slice(&station.to_le_bytes());
        m.extend_from_slice(&self.handle_idx(station, CLASS_DO_MESSAGES, 4).to_le_bytes());
        m.extend_from_slice(&DOMESSAGES_PROCESS_MESSAGE.to_le_bytes());
        m.push(EVENT_CAR_STATE);
        m.extend_from_slice(&12u16.to_le_bytes());
        m.extend_from_slice(&car_index.to_le_bytes());
        m.extend_from_slice(&state.to_le_bytes());
        m.extend_from_slice(&clock.to_le_bytes());
        self.send_bundle(pid, &[m], now, out);
    }

    /// The race-progress load event (`EVENT_RACE_PROGRESS`, state
    /// one) the host sends a guest at load (21 bytes, captured on
    /// 2026-12-13): header word `0c 10 00 00`, sender station
    /// handle, sender cDOMessages (class 23) handle as target, and
    /// method 15. Mirrored toward guests by `on_update` at peer
    /// state 7, alongside `send_placed_event`.
    fn send_race_progress_event(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let station = self.station_of(pid);
        let counter = self.peers.get_mut(&pid).expect("peer").next_counter();
        let mut m = vec![0x0a];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&[0x0c, 0x10, 0, 0]);
        m.extend_from_slice(&station.to_le_bytes());
        m.extend_from_slice(&self.handle_idx(station, CLASS_DO_MESSAGES, 4).to_le_bytes());
        m.extend_from_slice(&DOMESSAGES_PROCESS_MESSAGE.to_le_bytes());
        // Payload: kind, state 1, progress byte — the host's rises
        // across the load burst to 100 (0x64) as loading completes.
        m.extend_from_slice(&[EVENT_RACE_PROGRESS, 1, 0, 100]);
        self.send_bundle(pid, &[m], now, out);
    }

    /// The host's kind-0x69 countdown/timer event (36 bytes,
    /// captured 2026-12-13: header word `04 10 00 00`, sender
    /// station, sender cDOMessages handle, method 15, body length
    /// 16, body `[0][clock][duration][-1]`; stage 1 duration
    /// 60000, stage 2 = 20000 at stage-1 clock + 60000). Toward a
    /// guest we send it in the guest's clock frame (see the
    /// peer-state-9 handling), stage 1 at load and stage 2
    /// scheduled 250 ms behind the host's phase boundary.
    fn send_kind69_event(
        &mut self,
        pid: u32,
        clock: u32,
        duration: u32,
        now: Instant,
        out: &mut Vec<Out>,
    ) {
        let station = self.station_of(pid);
        let counter = {
            let peer = self.peers.get_mut(&pid).expect("peer");
            peer.next_counter()
        };
        let mut m = vec![0x0a];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&[0x04, 0x10, 0, 0]);
        m.extend_from_slice(&station.to_le_bytes());
        m.extend_from_slice(&self.handle_idx(station, CLASS_DO_MESSAGES, 4).to_le_bytes());
        m.extend_from_slice(&DOMESSAGES_PROCESS_MESSAGE.to_le_bytes());
        m.push(EVENT_KIND_0X69);
        m.extend_from_slice(&16u16.to_le_bytes());
        m.extend_from_slice(&0u32.to_le_bytes());
        m.extend_from_slice(&clock.to_le_bytes());
        m.extend_from_slice(&duration.to_le_bytes());
        m.extend_from_slice(&(-1i32).to_le_bytes());
        self.send_bundle(pid, &[m], now, out);
    }

    fn race_host_pid(&self) -> Option<u32> {
        self.room_host_pid.or(self.host_pid)
    }

    /// The room host is at peer state 9 (racing): the stand-in stays in
    /// the race in AI mode and publishes its own car updates.
    fn host_is_racing(&self) -> bool {
        self.race_host_pid()
            .and_then(|pid| self.peers.get(&pid))
            .is_some_and(|peer| peer.peer_state == 9)
    }

    fn push_follow_sample(&mut self, now: Instant, state: [u8; 23]) {
        if let Some(drive) = self.drive.as_mut() {
            let (node, local) = car_place(&state);
            drive.saw_player(node, local);
        }
        self.follow_history.push_back((now, state));
        while self.follow_history.len() > 64
            || self
                .follow_history
                .front()
                .is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_secs(4))
        {
            self.follow_history.pop_front();
        }
    }

    /// How far behind the host this stand-in's car trails, staggered by
    /// our station number so two stand-ins do not overlap on the host's
    /// line.
    fn ai_follow_lag(&self, pid: u32) -> Duration {
        let station = self.station_of(pid) & 0xFF;
        let slot = station.saturating_sub(2).min(4);
        Duration::from_millis(600 + 600 * u64::from(slot))
    }

    /// The room host's car state from `lag` ago, with our own clock in
    /// the 15-bit clock field. Before the first old-enough sample the
    /// oldest one is held (the car waits on the grid, then sets off
    /// along the host's line).
    fn ai_car_state(&self, pid: u32, now: Instant) -> Option<[u8; 23]> {
        let history = &self.follow_history;
        let (_, first) = history.front()?;
        let lag = self.ai_follow_lag(pid);
        let mut chosen = *first;
        for (at, state) in history {
            if now.duration_since(*at) >= lag {
                chosen = *state;
            } else {
                break;
            }
        }
        let clock = (self.clock_for(pid, now) & 0x7FFF) as u16;
        chosen[18..20].copy_from_slice(&clock.to_le_bytes());
        Some(chosen)
    }

    /// The track the current race runs on, from any peer's captured setup.
    fn race_track(&self) -> Option<i16> {
        self.hosted_track
            .or_else(|| {
                self.race_host_pid()
                    .and_then(|pid| self.peers.get(&pid))
                    .and_then(|peer| peer.track)
            })
            .or_else(|| self.peers.values().find_map(|peer| peer.track))
            .map(i16::from)
    }

    /// If this race has a compiled recorded profile in the accounts store,
    /// start the closed-loop driver once. Missing profiles silently keep the
    /// existing host-follow fallback; lookup errors are logged and also fall
    /// back.
    fn maybe_start_drive(&mut self, now: Instant) {
        if self.drive.is_some() || self.drive_checked {
            return;
        }
        let Some(accounts) = self.accounts.clone() else {
            return;
        };
        let Some(track) = self.race_track() else {
            return;
        };
        // Cars wait on the grid until a player's moves: before GO there is
        // no telling where ours should be, and a game never takes a car that
        // starts elsewhere over there.
        let Some(sample) = self.follow_history.back().map(|sample| sample.1) else {
            return;
        };
        let place = car_place(&sample);
        let grid = *self.grid.get_or_insert(place);
        self.drive_waiting = !has_left(grid, place);
        if self.drive_waiting {
            return;
        }
        // One lookup per race, including misses: a missing, unreadable or
        // invalid profile keeps the host-follow fallback until the next setup.
        self.drive_checked = true;
        let json = match accounts.drive_profile(track) {
            Ok(json) => json,
            Err(error) => {
                log_warn!("Stand-in: reading drive profile track {track} failed: {error}");
                return;
            }
        };
        let profile: crate::standin_drive::DriveProfile = match json {
            Some(json) => match serde_json::from_str(&json) {
                Ok(profile) => profile,
                Err(error) => {
                    log_warn!("Stand-in: drive profile track {track} is invalid: {error}");
                    return;
                }
            },
            // Without a recording the road map alone is driven, at the default
            // speed: copying a player's car ignores that the two start apart,
            // and ends up off the road or facing backwards.
            None => match accounts
                .road_map(track)
                .ok()
                .flatten()
                .and_then(|map| serde_json::from_str(&map).ok())
            {
                Some(map) => crate::standin_drive::build_profile(track, &map, &[]),
                None => {
                    log_info!(
                        "Stand-in: no drive profile for track {track}; following the room host"
                    );
                    return;
                }
            },
        };
        if profile.version != crate::standin_drive::PROFILE_VERSION || profile.track != track {
            log_warn!(
                "Stand-in: drive profile track {track} is version {} for track {}; ignoring",
                profile.version,
                profile.track
            );
            return;
        }
        let car_model = self
            .ai_driver()
            .map(|driver| driver.car.to_string())
            .unwrap_or_else(|| "Musclecar_01".to_string());
        let slot = self
            .race_host_pid()
            .map(|pid| self.station_of(pid).saturating_sub(2) as usize)
            .unwrap_or(0)
            .min(4);
        let Some(drive) =
            crate::standin_drive::StandinDrive::new(&profile, &car_model, slot, Some(grid))
        else {
            return;
        };
        log_info!(
            "Stand-in: driving track {track} from recorded profile as {car_model} ({} sectors from {} replays)",
            profile.sectors.len(),
            profile.matches
        );
        let mut drive = drive;
        drive.set_fired(&self.fired);
        self.drive = Some(drive);
        self.drive_last = Some(now);
    }

    /// Send the stand-in's car state to every established peer session
    /// while the room host is racing. Called when a host car update
    /// arrives and as a tick fallback.
    fn send_ai_car_updates(&mut self, now: Instant, out: &mut Vec<Out>) {
        if !self.ai_slot || !self.host_is_racing() {
            return;
        }
        self.maybe_start_drive(now);
        let targets: Vec<u32> = self.order.clone();
        for pid in targets {
            let send = self
                .peers
                .get(&pid)
                .is_some_and(|peer| peer.own_car != 0 && peer.creates_sent);
            if !send {
                continue;
            }
            if self.car_updates(pid, now, out) {
                self.peers.get_mut(&pid).expect("peer").last_cars = now;
            }
        }
    }

    /// The time to stamp a car state we make ourselves with: the race's, as
    /// the last player car state told it. Our own session clocks count from
    /// when each session opened, and a game drops a state seconds old.
    fn race_clock(&self, now: Instant) -> Option<u16> {
        let (at, state) = self.follow_history.back()?;
        let then = u16::from_le_bytes([state[18], state[19]]);
        let since = now.saturating_duration_since(*at).as_millis() as u16;
        Some(then.wrapping_add(since) & 0x7FFF)
    }

    fn car_updates(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) -> bool {
        if self.ai_slot && self.host_is_racing() {
            self.maybe_start_drive(now);
        }
        let clock = self.clock_for(pid, now);
        let drive_clock = self.race_clock(now).unwrap_or((clock & 0x7FFF) as u16);
        let ai_state = if self.ai_slot {
            let driven = match self.drive.as_mut() {
                Some(drive) => {
                    let dt = self
                        .drive_last
                        .map(|at| now.saturating_duration_since(at).as_secs_f32())
                        .unwrap_or(0.0);
                    self.drive_last = Some(now);
                    // A wrecked car waits for its respawn.
                    if dt > 0.0 && self.respawning.is_none() {
                        drive.advance(dt);
                    }
                    Some(drive.state(drive_clock))
                }
                None => None,
            };
            match driven {
                Some(state) => Some(Some(state)),
                None if self.drive_waiting => Some(None),
                // Copying a player's car is the last resort, for a track
                // with nothing to drive by.
                None => Some(self.ai_car_state(pid, now)),
            }
        } else {
            None
        };
        let (car, state) = {
            let peer = &self.peers[&pid];
            if peer.own_car == 0 {
                return false;
            }
            let state = match ai_state {
                Some(Some(state)) => state.to_vec(),
                Some(None) => return false,
                None => Self::parked_state(&self.peers[&pid], clock),
            };
            (peer.own_car, state)
        };
        let payload = bundle(&[self.update_message(car, 1, &state)]);
        self.send_unreliable(pid, &payload, out);
        true
    }

    /// Periodic work: session initiation, resends, pings, clock packets,
    /// car updates. Called from the tunnel's receive timeouts.
    pub fn tick(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        for pid in self.order.clone() {
            if !self.peers.contains_key(&pid) {
                continue;
            }
            // Initiate our session when wanted (the joining station goes
            // first), or shortly after our announce when the peer went
            // first.
            let due = {
                let peer = &self.peers[&pid];
                self.seat_warmer.is_none()
                    && !peer.my_syn_sent
                    && peer.addr.is_some()
                    && (peer.syn_at.is_some_and(|at| now >= at)
                        // Initiate immediately only toward the lobby
                        // host: a non-host guest drops sessions we
                        // open (see `host_pid`), so toward anyone
                        // else wait briefly for theirs first — if
                        // no SYN arrives within INITIATE_AFTER,
                        // initiate anyway (the recorded host may be
                        // another lobby's, for a pooled stand-in
                        // serving two lobbies at once). The
                        // reciprocal session after their CONNECT
                        // (`peer_connected`) still goes out, now
                        // with their station handles learned from
                        // that CONNECT.
                        || (peer.want && !peer.peer_syn
                            && (self.host_pid == Some(pid)
                                || now.duration_since(peer.created) >= INITIATE_AFTER))
                        || peer.peer_connected)
            };
            if due {
                self.initiate(pid, now, &mut out);
            }
            // SYN retransmit until acknowledged.
            let resend_syn = {
                let peer = &self.peers[&pid];
                peer.my_syn_sent
                    && !peer.my_syn_acked
                    && now.duration_since(peer.syn_sent_at) >= SYN_RESEND
            };
            if resend_syn {
                // Probe again too: the first probe went out before the
                // peer's socket address was known and may have been lost,
                // and the peer may be waiting for it before answering.
                out.push((pid, self.probe_request(pid)));
                let syn = {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    peer.syn_sent_at = now;
                    encode_packet(
                        SYN,
                        FLAG_NEED_ACK | FLAG_HAS_SIZE,
                        0,
                        [0; 4],
                        0,
                        [0; 4],
                        0,
                        &[],
                    )
                };
                out.push((pid, syn));
            }
            if self.peers[&pid].my_syn_acked && !self.peers[&pid].my_connect_sent {
                self.send_connect(pid, now, &mut out);
            }
            // Reliable resends.
            let resends: Vec<Vec<u8>> = {
                let peer = self.peers.get_mut(&pid).expect("peer");
                let mut made = Vec::new();
                for unacked in peer.unacked.values_mut() {
                    if now.duration_since(unacked.sent) >= RESEND_AFTER
                        && unacked.tries < RESEND_TRIES
                    {
                        unacked.tries += 1;
                        unacked.sent = now;
                        made.push(unacked.datagram.clone());
                    }
                }
                made
            };
            for datagram in resends {
                out.push((pid, datagram));
            }
            // Ping about once a second on our session.
            let ping_due = {
                let peer = &self.peers[&pid];
                peer.my_id != 0
                    && peer.my_syn_acked
                    && now.duration_since(peer.last_ping) >= PING_EVERY
            };
            if ping_due {
                let ping = {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    peer.last_ping = now;
                    peer.ping_out = peer.ping_out.wrapping_add(1);
                    encode_packet(
                        PING,
                        FLAG_NEED_ACK | FLAG_HAS_SIZE,
                        peer.my_id,
                        peer.peer_sig,
                        peer.ping_out,
                        [0; 4],
                        0,
                        &[],
                    )
                };
                out.push((pid, ping));
            }
            // Clock packet every 2 s once the peer is connected (or
            // once we acted established toward it: a joining guest
            // may never open its reciprocal session to us, so
            // `peer_connected` alone never fires there).
            let clock_due = {
                let peer = &self.peers[&pid];
                (peer.peer_connected || peer.established_sent)
                    && now.duration_since(peer.last_clock) >= CLOCK_EVERY
            };
            if clock_due {
                if let Some(peer) = self.peers.get_mut(&pid) {
                    peer.last_clock = now;
                }
                let packet = self.clock_packet(pid, now);
                self.send_unreliable(pid, &packet, &mut out);
            }
            if let Some(config) = self.seat_warmer {
                let ready = {
                    let peer = self.peers.get_mut(&pid).expect("peer");
                    if let Some(synced) = peer.host_synced_at {
                        // The game pings every second; a long silence means
                        // the guest is gone, so start the stay window again.
                        if now.duration_since(peer.last_seen) > Duration::from_secs(5) {
                            peer.host_synced_at = Some(now);
                            false
                        } else {
                            now.duration_since(synced) >= config.grace
                        }
                    } else {
                        false
                    }
                };
                if self.host_race_on {
                    // Never "ready to leave": the lobby stays ours. The wait
                    // a public lobby usually has starts once the real guest
                    // is in with a stand-in, three stations in all: the
                    // game counts down only with three.
                    let is_standin =
                        |pid: u32| self.host_others.iter().any(|(other, _)| *other == pid);
                    let three = !self.host_others.is_empty()
                        && self.host_others.iter().all(|(other, _)| {
                            self.peers
                                .get(other)
                                .is_some_and(|peer| peer.host_synced_at.is_some())
                        });
                    // Counting down the moment the guest shows the lobby:
                    // with three in it and no start time it shows 1004,
                    // which its two digits draw as 10. The grace period is
                    // only the fallback.
                    // With a race already on, nobody has to be a third: a
                    // newcomer whose stand-in made way for it was otherwise
                    // never told the room's state and showed "10" (seen).
                    let waited = !is_standin(pid)
                        && (three || !self.host_races.is_empty())
                        && self.peers[&pid].host_synced_at.is_some_and(|synced| {
                            self.peers[&pid].lobby_shown
                                || now.duration_since(synced) >= config.grace
                        });
                    if waited && !self.seat_warmer_left {
                        self.host_race_start(pid, now, &mut out);
                    }
                    self.host_race_step(now, &mut out);
                } else if ready && !self.seat_warmer_ready && !self.seat_warmer_left {
                    self.seat_warmer_ready = true;
                    log_info!(
                        "Stand-in: seat warmer {} ready to leave; guest PID {pid} stayed {} ms",
                        self.pid,
                        config.grace.as_millis()
                    );
                }
                continue;
            }
            // Kind-0x69 stage-2 mirror toward a guest, due 250 ms
            // after the host's phase boundary (see the state-9
            // handling): guest-frame clock, 20000 duration.
            let stage2_clock = {
                let peer = self.peers.get_mut(&pid).expect("peer");
                match peer.kind69_stage2 {
                    Some((clock, at)) if now >= at => {
                        peer.kind69_stage2 = None;
                        Some(clock)
                    }
                    _ => None,
                }
            };
            if let Some(clock) = stage2_clock {
                self.send_kind69_event(pid, clock, 20_000, now, &mut out);
            }
            // Delayed setup trigger (see `maybe_send_own_setup`).
            self.maybe_send_own_setup(pid, now, &mut out);
            // Delayed slot updates toward a guest (see
            // `send_own_setup`): send every entry that is due,
            // once per tick - the slot stream (idempotent) and,
            // for the first entry only, the peer-state step to 6.
            let mut due_stream: Option<Vec<u8>> = None;
            let mut due_peer_state = false;
            if let Some(peer) = self.peers.get_mut(&pid) {
                let mut future = Vec::new();
                for (stream, due_at, peer_state) in peer.pending_slot_upd.drain(..) {
                    if now >= due_at {
                        due_stream.get_or_insert(stream);
                        due_peer_state |= peer_state;
                    } else {
                        future.push((stream, due_at, peer_state));
                    }
                }
                peer.pending_slot_upd = future;
            }
            if let Some(stream) = due_stream {
                let station = self.station_of(pid);
                let slot = self.handle(station, CLASS_PLAYER_DO_HANDLES);
                let mut messages = vec![self.update_message(slot, 1, &stream)];
                if due_peer_state {
                    let peer_game_state = self.handle(station, CLASS_PEER_GAME_STATE);
                    messages.push(self.update_message(peer_game_state, 1, &[6]));
                }
                self.send_bundle(pid, &messages, now, &mut out);
            }
            // Car updates. Default mode: parked updates from the owner
            // bundle onward (peer state 6) and while racing, so the car
            // is already under the track before the race loads and
            // stays there; `start_race` quits the session at peer
            // state 9. AI mode: no parked updates during setup; while
            // the room host is racing (state 9) every established
            // session gets our followed driving state (`ai_car_state`).
            let ai_race = self.ai_slot && self.host_is_racing();
            let cars_due = {
                let peer = &self.peers[&pid];
                peer.own_car != 0
                    && now.duration_since(peer.last_cars) >= CARS_EVERY
                    && if ai_race {
                        peer.creates_sent
                    } else {
                        !self.ai_slot && (peer.racing || peer.own_setup_sent)
                    }
            };
            if cars_due {
                if let Some(peer) = self.peers.get_mut(&pid) {
                    peer.last_cars = now;
                }
                self.car_updates(pid, now, &mut out);
            }
            // Fallback: our objects go out if the kind-0 answers never
            // complete (or never start) - after a grace period, so the
            // usual path (on_update) wins.
            let fallback = {
                let peer = &self.peers[&pid];
                !peer.creates_sent
                    && peer.peer_connected
                    && peer.objects.len() > 4
                    && match peer.kind0_at {
                        Some(at) => now.duration_since(at) >= Duration::from_secs(3),
                        None => now.duration_since(peer.created) >= Duration::from_secs(10),
                    }
            };
            if fallback {
                self.send_own_objects(pid, now, &mut out);
            }
        }
        out
    }
}

/// Take every reliable sequence that is now ready, in order: CONNECT
/// markers (`None`) consume their number silently, DATA fragments are
/// reassembled until the last one (`fragment == 0`) yields a payload.
/// Never skips a missing sequence.
fn drain_reliable(peer: &mut Peer) -> Vec<Vec<u8>> {
    let mut ready = Vec::new();
    while let Some(next) = peer.ahead.remove(&peer.reliable_in_next) {
        peer.reliable_in_next = peer.reliable_in_next.wrapping_add(1);
        let Some(next) = next else {
            continue;
        };
        if next.fragment != 0 {
            peer.fragments.extend_from_slice(&next.payload);
        } else if !peer.fragments.is_empty() {
            peer.fragments.extend_from_slice(&next.payload);
            ready.push(std::mem::take(&mut peer.fragments));
        } else {
            ready.push(next.payload);
        }
    }
    ready
}

impl Peer {
    fn available(&mut self, sequence: u16) {
        // CONNECT occupies a reliable sequence too, but carries no NetZ
        // payload (docs: CONNECT is sequence 1 of the reliable space, and
        // when our own announce/0x15 was numbered before it, the peer's
        // CONNECT is the next sequence rather than 1). Put it in the same
        // in-order buffer as DATA so it consumes its number even when it
        // arrives before or after the surrounding DATA, never moving the
        // cursor past a still missing packet. Old retransmissions are
        // ignored once already consumed.
        let ahead = sequence.wrapping_sub(self.reliable_in_next) as i16;
        if ahead >= 0 {
            self.ahead.insert(sequence, None);
        }
    }
}

// What a stand-in station keeps across a server restart. A game that is
// mid-session never handshakes again: after a restart it keeps sending on
// the same PRUDP session and sequences and waits for the station to carry
// on. So the whole per-peer session state is written, with instants as
// ages relative to one `now` and rebased on restore. The transient
// pieces (out-of-order `ahead` packets, partial `fragments`, and the
// per-bundle `pending_answers` queue) are dropped: they live for at most
// one datagram or one bundle.
fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bool(out: &mut Vec<u8>, value: bool) {
    out.push(u8::from(value));
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_u16(out, value.len() as u16 + 1);
    out.extend_from_slice(value.as_bytes());
    out.push(0);
}

fn put_buffer(out: &mut Vec<u8>, value: &[u8]) {
    put_u32(out, value.len() as u32);
    out.extend_from_slice(value);
}

fn put_opt_buffer(out: &mut Vec<u8>, value: &Option<Vec<u8>>) {
    match value {
        Some(bytes) => {
            out.push(1);
            put_buffer(out, bytes);
        }
        None => out.push(0),
    }
}

fn put_opt_u32(out: &mut Vec<u8>, value: Option<u32>) {
    match value {
        Some(value) => {
            out.push(1);
            put_u32(out, value);
        }
        None => out.push(0),
    }
}

fn put_age(out: &mut Vec<u8>, now: Instant, at: Instant) {
    let ms = now.duration_since(at).as_millis().min(u128::from(u32::MAX)) as u32;
    put_u32(out, ms);
}

fn put_opt_age(out: &mut Vec<u8>, now: Instant, at: Option<Instant>) {
    match at {
        Some(at) => {
            out.push(1);
            put_age(out, now, at);
        }
        None => out.push(0),
    }
}

fn put_opt_clock(out: &mut Vec<u8>, now: Instant, base: Option<(u32, Instant)>) {
    match base {
        Some((value, at)) => {
            out.push(1);
            put_u32(out, value);
            put_age(out, now, at);
        }
        None => out.push(0),
    }
}

fn get_age(r: &mut Reader, now: Instant) -> Option<Instant> {
    let ms = u64::from(r.u32()?);
    Some(now.checked_sub(Duration::from_millis(ms)).unwrap_or(now))
}

fn get_opt_age(r: &mut Reader, now: Instant) -> Option<Option<Instant>> {
    match r.u8()? {
        0 => Some(None),
        _ => Some(Some(get_age(r, now)?)),
    }
}

fn get_opt_u32(r: &mut Reader) -> Option<Option<u32>> {
    match r.u8()? {
        0 => Some(None),
        _ => Some(Some(r.u32()?)),
    }
}

fn get_opt_clock(r: &mut Reader, now: Instant) -> Option<Option<(u32, Instant)>> {
    match r.u8()? {
        0 => Some(None),
        _ => Some(Some((r.u32()?, get_age(r, now)?))),
    }
}

fn get_opt_buffer(r: &mut Reader) -> Option<Option<Vec<u8>>> {
    match r.u8()? {
        0 => Some(None),
        _ => Some(Some(r.buffer()?.to_vec())),
    }
}

fn get_sig(r: &mut Reader) -> Option<[u8; 4]> {
    r.bytes(4)?.try_into().ok()
}

fn write_peer(out: &mut Vec<u8>, now: Instant, peer: &Peer) {
    put_string(out, &peer.addr.map(|a| a.to_string()).unwrap_or_default());
    put_bool(out, peer.want);
    put_string(out, &peer.announce_url);
    out.push(peer.my_id);
    out.extend_from_slice(&peer.my_sig);
    out.push(peer.peer_id);
    out.extend_from_slice(&peer.peer_sig);
    put_u32(out, peer.peer_station);
    put_u32(out, peer.my_station);
    let mut flags = 0u8;
    for (bit, value) in [
        peer.peer_syn,
        peer.peer_connected,
        peer.my_syn_sent,
        peer.my_syn_acked,
        peer.my_connect_sent,
        peer.my_connected,
        peer.announced,
        peer.registered,
    ]
    .into_iter()
    .enumerate()
    {
        if value {
            flags |= 1 << bit;
        }
    }
    out.push(flags);
    put_u16(out, peer.reliable_out);
    put_u16(out, peer.unreliable_out);
    put_u16(out, peer.ping_out);
    put_u16(out, peer.reliable_in_next);
    put_u32(out, peer.unacked.len() as u32);
    for (&sequence, unacked) in &peer.unacked {
        put_u16(out, sequence);
        put_buffer(out, &unacked.datagram);
        put_age(out, now, unacked.sent);
        out.push(unacked.tries);
    }
    put_age(out, now, peer.last_ping);
    put_age(out, now, peer.syn_sent_at);
    put_opt_age(out, now, peer.syn_at);
    put_u32(out, peer.create_counter);
    put_u16(out, peer.event_counter);
    put_u32(out, peer.event_target);
    put_u32(out, peer.objects.len() as u32);
    for (&handle, &(class, master)) in &peer.objects {
        put_u32(out, handle);
        put_u32(out, class);
        put_u32(out, master);
    }
    put_u32(out, peer.class5.len() as u32);
    for &handle in &peer.class5 {
        put_u32(out, handle);
    }
    put_bool(out, peer.seen_room_state);
    put_bool(out, peer.lobby_objects_done);
    put_bool(out, peer.creates_sent);
    put_bool(out, peer.kind0_sent);
    put_u32(out, peer.kind0_answers as u32);
    put_opt_age(out, now, peer.kind0_at);
    put_bool(out, peer.established_sent);
    put_u32(out, peer.established_cls5.len() as u32);
    for &handle in &peer.established_cls5 {
        put_u32(out, handle);
    }
    put_u32(out, peer.kind0_answers_sent as u32);
    put_u32(out, peer.kind0_answered_mask);
    put_bool(out, peer.kind0_from_peer_done);
    put_bool(out, peer.guest_slot_seen);
    out.push(peer.peer_state);
    put_opt_clock(out, now, peer.clock_base);
    put_opt_clock(out, now, peer.host_clock_base);
    for slot in peer.room_slots {
        put_u32(out, slot);
    }
    put_u32(out, peer.room_seed);
    match peer.difficulty {
        Some(difficulty) => {
            out.push(1);
            out.push(difficulty);
        }
        None => out.push(0),
    }
    put_bool(out, peer.slot_finalized);
    put_bool(out, peer.host_slot_objects);
    put_opt_age(out, now, peer.slot_objects_at);
    put_opt_age(out, now, peer.setup4_at);
    put_bool(out, peer.own_setup_sent);
    put_bool(out, peer.load_events_sent);
    put_bool(out, peer.kind69_sent);
    match peer.kind69_stage2 {
        Some((stage, at)) => {
            out.push(1);
            put_u32(out, stage);
            put_age(out, now, at);
        }
        None => out.push(0),
    }
    put_u32(out, peer.pending_slot_upd.len() as u32);
    for (stream, due, include_peer_state) in &peer.pending_slot_upd {
        put_buffer(out, stream);
        put_age(out, now, *due);
        put_bool(out, *include_peer_state);
    }
    put_opt_age(out, now, peer.last_own_setup_at);
    put_u32(out, peer.own_idx33);
    put_u32(out, peer.own_idx29);
    put_u32(out, peer.own_gamemode);
    put_u32(out, peer.own_car);
    put_u32(out, peer.host_copy_handles.len() as u32);
    for &handle in &peer.host_copy_handles {
        put_u32(out, handle);
    }
    put_opt_buffer(out, &peer.grid_state);
    put_opt_buffer(out, &peer.host_vehicle_ds2);
    put_opt_buffer(out, &peer.host_vehicle_segment);
    put_opt_buffer(out, &peer.vehicle_sent);
    put_bool(out, peer.racing);
    put_age(out, now, peer.last_clock);
    put_age(out, now, peer.last_cars);
    put_age(out, now, peer.created);
    put_age(out, now, peer.last_seen);
    put_u32(out, peer.guest_urls.len() as u32);
    for url in &peer.guest_urls {
        put_string(out, url);
    }
    put_opt_age(out, now, peer.host_synced_at);
    put_bool(out, peer.host_objects_sent);
    put_bool(out, peer.host_announced_seen);
    put_bool(out, peer.host_join_seen);
}

fn read_peer(r: &mut Reader, now: Instant) -> Option<Peer> {
    let mut peer = Peer::new(now);
    let addr = r.string()?;
    if !addr.is_empty() {
        peer.addr = Some(addr.parse().ok()?);
    }
    peer.want = r.u8()? != 0;
    peer.announce_url = r.string()?;
    peer.my_id = r.u8()?;
    peer.my_sig = get_sig(r)?;
    peer.peer_id = r.u8()?;
    peer.peer_sig = get_sig(r)?;
    peer.peer_station = r.u32()?;
    peer.my_station = r.u32()?;
    let flags = r.u8()?;
    peer.peer_syn = flags & 1 != 0;
    peer.peer_connected = flags & 2 != 0;
    peer.my_syn_sent = flags & 4 != 0;
    peer.my_syn_acked = flags & 8 != 0;
    peer.my_connect_sent = flags & 16 != 0;
    peer.my_connected = flags & 32 != 0;
    peer.announced = flags & 64 != 0;
    peer.registered = flags & 128 != 0;
    peer.reliable_out = r.u16()?;
    peer.unreliable_out = r.u16()?;
    peer.ping_out = r.u16()?;
    peer.reliable_in_next = r.u16()?;
    for _ in 0..r.u32()? {
        let sequence = r.u16()?;
        let datagram = r.buffer()?.to_vec();
        let sent = get_age(r, now)?;
        let tries = r.u8()?;
        peer.unacked.insert(
            sequence,
            Unacked {
                datagram,
                sent,
                tries,
            },
        );
    }
    peer.last_ping = get_age(r, now)?;
    peer.syn_sent_at = get_age(r, now)?;
    peer.syn_at = get_opt_age(r, now)?;
    peer.create_counter = r.u32()?;
    peer.event_counter = r.u16()?;
    peer.event_target = r.u32()?;
    for _ in 0..r.u32()? {
        let handle = r.u32()?;
        let class = r.u32()?;
        let master = r.u32()?;
        peer.objects.insert(handle, (class, master));
    }
    for _ in 0..r.u32()? {
        peer.class5.push(r.u32()?);
    }
    peer.seen_room_state = r.u8()? != 0;
    peer.lobby_objects_done = r.u8()? != 0;
    peer.creates_sent = r.u8()? != 0;
    peer.kind0_sent = r.u8()? != 0;
    peer.kind0_answers = r.u32()? as usize;
    peer.kind0_at = get_opt_age(r, now)?;
    peer.established_sent = r.u8()? != 0;
    for _ in 0..r.u32()? {
        peer.established_cls5.push(r.u32()?);
    }
    peer.kind0_answers_sent = r.u32()? as usize;
    peer.kind0_answered_mask = r.u32()?;
    peer.kind0_from_peer_done = r.u8()? != 0;
    peer.guest_slot_seen = r.u8()? != 0;
    peer.peer_state = r.u8()?;
    peer.clock_base = get_opt_clock(r, now)?;
    peer.host_clock_base = get_opt_clock(r, now)?;
    for slot in &mut peer.room_slots {
        *slot = r.u32()?;
    }
    peer.room_seed = r.u32()?;
    peer.difficulty = if r.u8()? != 0 { Some(r.u8()?) } else { None };
    peer.slot_finalized = r.u8()? != 0;
    peer.host_slot_objects = r.u8()? != 0;
    peer.slot_objects_at = get_opt_age(r, now)?;
    peer.setup4_at = get_opt_age(r, now)?;
    peer.own_setup_sent = r.u8()? != 0;
    peer.load_events_sent = r.u8()? != 0;
    peer.kind69_sent = r.u8()? != 0;
    peer.kind69_stage2 = if r.u8()? != 0 {
        let stage = r.u32()?;
        let at = get_age(r, now)?;
        Some((stage, at))
    } else {
        None
    };
    for _ in 0..r.u32()? {
        let stream = r.buffer()?.to_vec();
        let due = get_age(r, now)?;
        let include_peer_state = r.u8()? != 0;
        peer.pending_slot_upd
            .push((stream, due, include_peer_state));
    }
    peer.last_own_setup_at = get_opt_age(r, now)?;
    peer.own_idx33 = r.u32()?;
    peer.own_idx29 = r.u32()?;
    peer.own_gamemode = r.u32()?;
    peer.own_car = r.u32()?;
    for _ in 0..r.u32()? {
        peer.host_copy_handles.push(r.u32()?);
    }
    peer.grid_state = get_opt_buffer(r)?;
    peer.host_vehicle_ds2 = get_opt_buffer(r)?;
    peer.host_vehicle_segment = get_opt_buffer(r)?;
    peer.vehicle_sent = get_opt_buffer(r)?;
    peer.racing = r.u8()? != 0;
    peer.last_clock = get_age(r, now)?;
    peer.last_cars = get_age(r, now)?;
    peer.created = get_age(r, now)?;
    peer.last_seen = get_age(r, now)?;
    for _ in 0..r.u32()? {
        peer.guest_urls.push(r.string()?);
    }
    peer.host_synced_at = get_opt_age(r, now)?;
    peer.host_objects_sent = r.u8()? != 0;
    peer.host_announced_seen = r.u8()? != 0;
    peer.host_join_seen = r.u8()? != 0;
    Some(peer)
}

impl FakeStation {
    /// The station's account PID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The whole station, to carry across a server restart. Without it a
    /// restored lobby keeps the stand-in in its player list, the host keeps
    /// polling, and the stand-in has forgotten the session the host is
    /// still sending on: no stand-in traffic ever resumes.
    pub fn save(&self, now: Instant) -> Vec<u8> {
        let mut out = Vec::new();
        put_u32(&mut out, self.pid);
        put_string(&mut out, &self.name);
        put_bool(&mut out, self.ai_slot);
        put_u32(
            &mut out,
            self.start_delay.as_millis().min(u128::from(u32::MAX)) as u32,
        );
        put_age(&mut out, now, self.created);
        put_opt_u32(&mut out, self.host_pid);
        put_opt_u32(&mut out, self.room_host_pid);
        put_bool(&mut out, self.id_block_frozen);
        put_u32(&mut out, self.id_block_votes.len() as u32);
        for (&block, &votes) in &self.id_block_votes {
            put_u32(&mut out, block);
            put_u32(&mut out, votes);
        }
        put_u32(&mut out, self.class_blocks.len() as u32);
        for (&class, &block) in &self.class_blocks {
            put_u32(&mut out, class);
            put_u32(&mut out, block);
        }
        put_u32(&mut out, self.station_list.len() as u32);
        for (handle, urls) in &self.station_list {
            put_u32(&mut out, *handle);
            put_u32(&mut out, urls.len() as u32);
            for url in urls {
                put_string(&mut out, url);
            }
        }
        put_opt_buffer(&mut out, &self.cls0_sub3_template);
        put_opt_buffer(&mut out, &self.cls0_sub1_template);
        put_opt_clock(&mut out, now, self.clock_base);
        put_u32(&mut out, self.order.len() as u32);
        for &pid in &self.order {
            put_u32(&mut out, pid);
        }
        put_u32(&mut out, self.peers.len() as u32);
        for (&pid, peer) in &self.peers {
            put_u32(&mut out, pid);
            write_peer(&mut out, now, peer);
        }
        if let Some(config) = self.seat_warmer {
            out.push(1);
            out.push(config.mode);
            out.push(config.track);
            out.push(config.difficulty);
            put_u32(
                &mut out,
                config.grace.as_millis().min(u128::from(u32::MAX)) as u32,
            );
            put_bool(&mut out, self.seat_warmer_ready);
            put_bool(&mut out, self.seat_warmer_left);
        } else {
            out.push(0);
        }
        out
    }

    /// Reads what `save` wrote. `None` if it is damaged.
    pub fn restore(data: &[u8]) -> Option<FakeStation> {
        let now = Instant::now();
        let mut r = Reader(data);
        let pid = r.u32()?;
        let name = r.string()?;
        let mut fake = FakeStation::new(pid, &name);
        // The saved flag is kept in the state layout, but the current
        // SPLITSECPC_STANDIN_AI setting (already read by `new`) wins, so
        // changing it applies to restored stand-ins too.
        let _saved_ai_slot = r.u8()?;
        fake.start_delay = Duration::from_millis(u64::from(r.u32()?));
        fake.created = get_age(&mut r, now)?;
        fake.host_pid = get_opt_u32(&mut r)?;
        fake.room_host_pid = get_opt_u32(&mut r)?;
        fake.id_block_frozen = r.u8()? != 0;
        for _ in 0..r.u32()? {
            let block = r.u32()?;
            let votes = r.u32()?;
            fake.id_block_votes.insert(block, votes);
        }
        for _ in 0..r.u32()? {
            let class = r.u32()?;
            let block = r.u32()?;
            fake.class_blocks.insert(class, block);
        }
        for _ in 0..r.u32()? {
            let handle = r.u32()?;
            let urls = (0..r.u32()?)
                .map(|_| r.string())
                .collect::<Option<Vec<_>>>()?;
            fake.station_list.push((handle, urls));
        }
        fake.cls0_sub3_template = get_opt_buffer(&mut r)?;
        fake.cls0_sub1_template = get_opt_buffer(&mut r)?;
        fake.clock_base = get_opt_clock(&mut r, now)?;
        for _ in 0..r.u32()? {
            fake.order.push(r.u32()?);
        }
        for _ in 0..r.u32()? {
            let peer_pid = r.u32()?;
            let peer = read_peer(&mut r, now)?;
            fake.peers.insert(peer_pid, peer);
        }
        if r.u8()? != 0 {
            let mode = r.u8()?;
            let track = r.u8()?;
            let difficulty = r.u8()?;
            let grace = Duration::from_millis(u64::from(r.u32()?));
            fake.seat_warmer = Some(SeatWarmerConfig {
                mode,
                track,
                difficulty,
                grace,
            });
            fake.seat_warmer_ready = r.u8()? != 0;
            fake.seat_warmer_left = r.u8()? != 0;
        }
        Some(fake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newcomer_does_not_take_a_departed_stations_number() {
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        let mut out = Vec::new();
        let now = Instant::now();
        for pid in [1025, 1000] {
            fake.want_guest(pid, None, String::new());
            fake.send_host_lobby(pid, now, &mut out);
        }
        fake.forget_peer(1025);
        fake.want_guest(1026, None, String::new());
        fake.send_host_lobby(1026, now, &mut out);
        assert_eq!(fake.peers[&1026].peer_station & 0xFF, 4);
        assert_eq!(fake.peers[&1000].peer_station & 0xFF, 3);
    }

    #[test]
    fn a_crashed_game_is_disconnected_after_its_last_reliable_packet() {
        let reliable = FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE;
        let sig = [1, 2, 3, 4];
        let mut sent = None;
        let data = encode_packet(DATA, reliable, 7, sig, 41, [0; 4], 0, b"x");
        note_session(&data, &mut sent);
        // An acknowledgement carries the other side's numbers.
        let ack = encode_packet(DATA, FLAG_ACK | FLAG_HAS_SIZE, 7, sig, 900, [0; 4], 0, &[]);
        note_session(&ack, &mut sent);
        let datagrams = leave_datagrams(sent.expect("a session"), 0x00C0_0002, &[0x0700_0101]);
        let got: Vec<(u8, u8, [u8; 4], u16)> = datagrams
            .iter()
            .map(|datagram| {
                let (packet, _) = parse_packet(datagram).expect("packet");
                (
                    packet.kind,
                    packet.session,
                    packet.signature,
                    packet.sequence,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (DATA, 7, sig, 42),
                (DATA, 7, sig, 43),
                (DISCONNECT, 7, sig, 44)
            ]
        );
        // As a recorded game marked its station on leaving.
        assert_eq!(farewell(0x00C0_0002, &[]).1, [2, 2, 0, 0xC0, 0, 4, 4, 0]);
    }

    #[test]
    fn cls5_answers_match_captures() {
        // Index 0x05 (b0=0x22): host answer bundle, capture 235403.
        let [upd, resp] = cls5_answer_messages(5, 0x0140_0005, 0x22, 0x00);
        assert_eq!(
            upd,
            vec![
                0x02, 0x05, 0x00, 0x40, 0x01, 0x01, 0x22, 0x01, 0x00, 0x00, 0xFE, 0xFF, 0x3F, 0x00
            ]
        );
        assert_eq!(
            resp,
            vec![
                0x0B, 0x05, 0x00, 0x01, 0x00, 0x06, 0x00, 0x22, 0x00, 0x00, 0x00, 0x22, 0x01, 0x00,
                0x00
            ]
        );
        // Index 0x03 (b0=0x02, b1=0x01): same capture.
        let [upd, resp] = cls5_answer_messages(3, 0x0140_0003, 0x02, 0x01);
        assert_eq!(
            upd,
            vec![
                0x02, 0x03, 0x00, 0x40, 0x01, 0x01, 0x02, 0x02, 0x00, 0x00, 0xFE, 0xFF, 0x3F, 0x00
            ]
        );
        assert_eq!(
            resp,
            vec![
                0x0B, 0x03, 0x00, 0x01, 0x00, 0x06, 0x00, 0x02, 0x01, 0x00, 0x00, 0x02, 0x02, 0x00,
                0x00
            ]
        );
        // Class-0 handles carry the station in bits 16-21.
        assert_eq!(((2 & 0x3F) << 16) | 1, 0x0002_0001);
        assert_eq!(((3 & 0x3F) << 16) | 1, 0x0003_0001);
        // The table covers exactly the captured index set.
        assert_eq!(CLS5_OBJECTS.len(), 21);
        assert_eq!(CLS5_OBJECTS[0].0, 0x02);
        assert_eq!(CLS5_OBJECTS[20].0, 0x21);
    }

    #[test]
    fn bundle_checksum_matches_the_games() {
        let messages = [vec![0x02, 1, 0, 0, 7, 1, 2]];
        let payload = bundle(&messages);
        assert_eq!(payload.len(), 4 + 1 + 4 + 7 + 4 + 1);
        assert_eq!(
            checksum_with(0, &payload[..payload.len() - 1]),
            *payload.last().unwrap()
        );
        assert_eq!(netz_messages(&payload).unwrap(), messages);
    }

    #[test]
    fn parked_state_is_node_zero_below_the_track() {
        assert_eq!(f16_bits(-300.0), 0xDCB0);
        let now = Instant::now();
        let peer = Peer::new(now);
        let state = FakeStation::parked_state(&peer, 0);
        assert_eq!(state.len(), 23);
        assert_eq!(&state[0..2], &f16_bits(0.0).to_le_bytes());
        assert_eq!(&state[2..4], &f16_bits(-300.0).to_le_bytes());
        assert_eq!(&state[4..6], &f16_bits(0.0).to_le_bytes());
        assert_eq!(&state[21..23], &[0, 0]);
        assert_eq!(state[20], 0x7F);
    }

    #[test]
    fn syn_packet_shape() {
        let sig = [0x5F, 0x7E, 0x00, 0x5A];
        let packet = encode_packet(
            SYN,
            FLAG_NEED_ACK | FLAG_HAS_SIZE,
            0,
            [0; 4],
            0,
            sig,
            0,
            &[],
        );
        assert_eq!(packet.len(), 17);
        assert_eq!(packet[2], 0x60);
        assert_eq!(&packet[10..14], &sig);
        let (parsed, rest) = parse_packet(&packet).unwrap();
        assert_eq!(parsed.kind, SYN);
        assert_eq!(parsed.conn_sig, sig);
        assert!(rest.is_empty());
    }

    #[test]
    fn slot_stream_layout() {
        let fake = FakeStation::new(1007, "Stand-in");
        let stream = fake.slot_stream(
            0x0840_0201,
            1,
            0x0700_0201,
            0x0640_0201,
            0x0740_0201,
            true,
            "Stand-in",
        );
        assert_eq!(stream.len(), 35);
        assert_eq!(u32_at(&stream, 0), Some(0x0840_0201));
        assert_eq!(stream[4], 1);
        assert_eq!(&stream[5..13], b"Stand-in");
        assert_eq!(u32_at(&stream, 22), Some(0x0700_0201));
        assert_eq!(u32_at(&stream, 26), Some(0x0640_0201));
        let message = fake.update_message(0x0680_0201, 1, &stream);
        assert_eq!(message.len(), 41);
        assert_eq!(u32_at(&message, 36), Some(0x0740_0201));
        assert_eq!(message[40], 1);
        // Clearing the human byte (`send_ai_slot_flip`) gives
        // the same stream with only that last byte cleared.
        let ai_stream = fake.slot_stream(
            0x0840_0201,
            1,
            0x0700_0201,
            0x0640_0201,
            0x0740_0201,
            false,
            "Stand-in",
        );
        assert_eq!(ai_stream.len(), 35);
        assert_eq!(&ai_stream[..34], &stream[..34]);
        assert_eq!(ai_stream[34], 0);
        // No predicted driver yet: the racing number is the safe
        // default 99, not 255 (plates as 55, reads as -1).
        assert_eq!(fake.player_data_stream()[29], 99);
    }

    #[test]
    fn predicted_ai_names_match_the_private_race_pick() {
        // The race checked against the game's entrant list in
        // `aidrivers` (difficulty 0, seed 330): names, numbers and
        // each driver's own car, in the order the AI slots take them.
        assert_eq!(
            predicted_ai_names(&["Supercar_07", "Musclecar_01"], 0, 330).as_deref(),
            Some(
                "SAMPSON #61 Musclecar_02, MOORE #62 Musclecar_08, \
                 DRAY #65 Musclecar_02, WILDING #66 Musclecar_08, \
                 PEPPER #67 Musclecar_02, POOK #73 Supercar_03, \
                 GRIFFIN #75 Supercar_03, GEDDES #87 Musclecar_04"
            )
        );
        assert_eq!(predicted_ai_names(&["Spaceship_01"], 0, 330), None);
    }

    #[test]
    fn ai_vehicle_published_name_stays_ai() {
        // The published name is always the pool name (`AI` in AI
        // mode): player data carries it at every phase, so lobby,
        // records and toasts cannot desync. Only the car follows
        // the pick (this stand-in's own pid % picks).
        let mut fake = FakeStation::new(1024, "AI");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        let mut ds2 = vec![2, 0, 0, 0];
        ds2.extend_from_slice(b"Supercar_07\0");
        ds2.resize(36, 0);
        let mirror = ds2.clone();
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.room_seed = 330;
            peer.difficulty = Some(0);
            peer.host_vehicle_ds2 = Some(ds2);
        }
        let picked = crate::aidrivers::pick(&["Supercar_07"], 0, 330).expect("pick");
        let expected_driver = &picked[(1024usize) % picked.len()];
        // The published vehicle is the picked driver's own car,
        // not the mirrored host car (Supercar_07 in the ds2).
        let vehicle = fake.vehicle_data_stream(1000);
        assert_eq!(vehicle.len(), 36);
        assert_eq!(model_string(&vehicle).as_deref(), Some(expected_driver.car));
        assert_eq!(
            model_string(&fake.vehicle_segment_stream(1000)).as_deref(),
            Some(expected_driver.car)
        );
        let stream = fake.player_data_stream();
        assert_eq!(&stream[12..14], b"AI");
        assert_eq!(stream[29], 99, "the racing number is always 99");
        // Before our objects exist nothing is sent; after them a
        // mirrored dataset on the wire is replaced by the pick's
        // car exactly once.
        let mut out = Vec::new();
        fake.maybe_send_ai_vehicle(Instant::now(), &mut out);
        assert!(out.is_empty());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.creates_sent = true;
            peer.vehicle_sent = Some(mirror);
        }
        fake.maybe_send_ai_vehicle(Instant::now(), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            model_string(fake.peers[&1000].vehicle_sent.as_deref().expect("sent")),
            Some(expected_driver.car.to_string())
        );
        fake.maybe_send_ai_vehicle(Instant::now(), &mut out);
        assert_eq!(out.len(), 1, "unchanged pick does not resend");
    }

    #[test]
    fn a_lobby_car_change_updates_the_standin_car_but_not_its_name() {
        // A real player changing their car in the lobby sends its class-25
        // dataset 2 again. The stand-in follows the car with its own
        // dataset-2 update (same slot/handles and the same server-published
        // name); nothing about its name or player setup changes.
        let mut fake = FakeStation::new(1007, "ARMSTRONG");
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.creates_sent = true;
            peer.peer_state = 4;
        }
        let car_update = |model: &str| {
            let mut vehicle = vec![2, 0, 0, 0];
            vehicle.extend_from_slice(model.as_bytes());
            vehicle.push(0);
            vehicle.resize(36, 0);
            let mut message = vec![0x02];
            message.extend_from_slice(&((CLASS_PLAYER_SETUP << 22) | (1 << 8) | 1).to_le_bytes());
            message.push(2);
            message.extend_from_slice(&vehicle);
            message
        };
        let now = Instant::now();
        let mut out = Vec::new();
        fake.on_update(1000, &car_update("Supercar_07"), now, &mut out);
        assert!(!out.is_empty(), "the stand-in resends its car dataset");
        assert_eq!(
            model_string(fake.peers[&1000].vehicle_sent.as_deref().unwrap()).as_deref(),
            Some("Supercar_07")
        );
        out.clear();
        fake.on_update(1000, &car_update("Musclecar_01"), now, &mut out);
        assert!(!out.is_empty());
        assert_eq!(
            model_string(fake.peers[&1000].vehicle_sent.as_deref().unwrap()).as_deref(),
            Some("Musclecar_01")
        );
        assert_eq!(fake.name, "ARMSTRONG", "the name never changes");
        // Inside the start window (peer state 7+) the car is frozen.
        out.clear();
        fake.peers.get_mut(&1000).unwrap().peer_state = 7;
        fake.on_update(1000, &car_update("Supercar_09"), now, &mut out);
        assert!(out.is_empty());
        assert_eq!(
            model_string(fake.peers[&1000].vehicle_sent.as_deref().unwrap()).as_deref(),
            Some("Musclecar_01")
        );
        assert_eq!(fake.name, "ARMSTRONG");
    }

    #[test]
    fn ai_pick_without_any_car_model_does_not_recurse() {
        // Seed+difficulty known but no peer car model captured yet
        // (the host's join bundle order): ai_pick must give up, and
        // the vehicle stream must fall back to the mirror/fallback
        // instead of recursing ai_pick -> vehicle_data_stream ->
        // ai_driver -> ai_pick until the stack overflows (lobby 14,
        // 2026-12-12: server thread died, stand-ins left the lobby).
        let mut fake = FakeStation::new(1024, "Stand-in");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.room_seed = 330;
            peer.difficulty = Some(0);
        }
        assert!(fake.ai_pick().is_none());
        assert!(fake.ai_driver().is_none());
        let vehicle = fake.vehicle_data_stream(1000);
        assert_eq!(vehicle.len(), 36);
        assert_eq!(model_string(&vehicle).as_deref(), Some("Musclecar_01"));
        let mut out = Vec::new();
        fake.maybe_send_ai_vehicle(Instant::now(), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn ai_pick_counts_every_participants_car_and_updates_every_session() {
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        fake.want_peer(1005, None, String::new());
        let car = |model: &str| {
            let mut vehicle = vec![2, 0, 0, 0];
            vehicle.extend_from_slice(model.as_bytes());
            vehicle.push(0);
            vehicle.resize(36, 0);
            vehicle
        };
        for pid in [1000, 1005] {
            let peer = fake.peers.get_mut(&pid).expect("peer");
            peer.my_id = 7;
            peer.creates_sent = true;
            peer.peer_state = 4;
        }
        {
            let host = fake.peers.get_mut(&1000).expect("host");
            host.room_seed = 330;
            host.difficulty = Some(0);
            host.host_vehicle_ds2 = Some(car("Supercar_07"));
        }
        {
            let guest = fake.peers.get_mut(&1005).expect("guest");
            // The guest has its own car but no room seed or difficulty:
            // those are room-wide, taken from the host session.
            guest.host_vehicle_ds2 = Some(car("Musclecar_01"));
        }
        let expected =
            crate::aidrivers::pick(&["Supercar_07", "Musclecar_01"], 0, 330).expect("pick");
        let expected_driver = expected[(1024usize) % expected.len()].clone();
        assert_eq!(fake.ai_driver().as_ref(), Some(&expected_driver));
        let mut out = Vec::new();
        fake.maybe_send_ai_vehicle(Instant::now(), &mut out);
        assert_eq!(out.len(), 2, "published to host and guest sessions");
        for pid in [1000, 1005] {
            assert_eq!(
                model_string(fake.peers[&pid].vehicle_sent.as_deref().unwrap()).as_deref(),
                Some(expected_driver.car)
            );
        }
        // Any participant's car change re-rolls the pick and reaches every
        // session, while the stand-in keeps its static published name.
        let mut update = vec![0x02];
        update.extend_from_slice(&((CLASS_PLAYER_SETUP << 22) | (1 << 8) | 1).to_le_bytes());
        update.push(2);
        update.extend_from_slice(&car("Supercar_09"));
        out.clear();
        fake.on_update(1005, &update, Instant::now(), &mut out);
        assert!(!out.is_empty());
        let new_pick =
            crate::aidrivers::pick(&["Supercar_07", "Supercar_09"], 0, 330).expect("pick");
        let new_driver = new_pick[(1024usize) % new_pick.len()].clone();
        for pid in [1000, 1005] {
            assert_eq!(
                model_string(fake.peers[&pid].vehicle_sent.as_deref().unwrap()).as_deref(),
                Some(new_driver.car)
            );
        }
        assert_eq!(fake.name, "ARMSTRONG", "the name never changes");
    }

    #[test]
    fn ai_mode_stays_in_the_race_and_does_not_delete_its_car() {
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("host");
            peer.my_station = (CLASS_STATION << 22) | 2;
            peer.peer_state = 8;
            peer.creates_sent = true;
            peer.own_car = 0x0740_0201;
            peer.own_gamemode = 0x0840_0201;
        }
        let state = fake.update_message((CLASS_PEER_GAME_STATE << 22) | 0x0201, 1, &[9]);
        let mut out = Vec::new();
        fake.on_update(1000, &state, now, &mut out);
        let host = &fake.peers[&1000];
        assert_eq!(host.peer_state, 9, "stays racing instead of quitting to 2");
        assert!(host.racing);
        assert_eq!(host.own_car, 0x0740_0201, "car object is not deleted");
        assert_eq!(host.own_gamemode, 0x0840_0201);
    }

    #[test]
    fn a_driven_car_is_stamped_with_the_players_clock() {
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        assert_eq!(fake.race_clock(now), None);
        let mut state = [0u8; 23];
        state[18..20].copy_from_slice(&32_700u16.to_le_bytes());
        fake.push_follow_sample(now, state);
        // 15 bits, so it wraps.
        assert_eq!(fake.race_clock(now + Duration::from_millis(100)), Some(32));
    }

    #[test]
    fn ai_reports_the_hosts_lap_record_as_its_own() {
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        fake.room_host_pid = Some(1000);
        let peer = fake.peers.get_mut(&1000).expect("peer");
        peer.my_station = (CLASS_STATION << 22) | 2;
        peer.creates_sent = true;
        peer.clock_base = Some((1000, now));
        peer.my_id = 1;
        peer.peer_sig = [1; 4];
        peer.peer_car = 0x0740_0201;
        peer.own_gamemode = 0x0840_0401;
        let record = [7u8; 16];
        let mut out = Vec::new();
        // The record of another car (an AI the host runs) is not copied.
        let other = fake.update_message(0x0840_0202, 1, &record);
        fake.on_update(1000, &other, now, &mut out);
        assert!(out.is_empty());
        let own = fake.update_message(0x0840_0201, 1, &record);
        fake.on_update(1000, &own, now, &mut out);
        assert!(!out.is_empty());
    }

    #[test]
    fn ai_leaves_the_race_for_the_lobby_once_all_humans_have_finished() {
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        fake.want_peer(1005, None, String::new());
        fake.room_host_pid = Some(1000);
        for pid in [1000, 1005] {
            let peer = fake.peers.get_mut(&pid).expect("peer");
            peer.my_station = (CLASS_STATION << 22) | 2;
            peer.creates_sent = true;
            peer.peer_state = 8;
            peer.clock_base = Some((1000, now));
            peer.my_id = 1;
            peer.peer_sig = [1; 4];
            peer.own_car = 0x0740_0200 | pid;
            peer.own_gamemode = 0x0840_0200 | pid;
            peer.host_copy_handles = vec![0x0740_0300 | pid];
        }
        let state = |fake: &FakeStation, value: u8| {
            fake.update_message((CLASS_PEER_GAME_STATE << 22) | 0x0201, 1, &[value])
        };
        let mut out = Vec::new();
        for pid in [1000, 1005] {
            let message = state(&fake, 9);
            fake.on_update(pid, &message, now, &mut out);
        }
        assert!(fake.peers[&1000].racing && fake.peers[&1005].racing);

        // The host finishes and returns to the lobby while the guest is
        // still racing: the stand-in stays in the race for that guest.
        for value in [10, 11, 2] {
            out.clear();
            let message = state(&fake, value);
            fake.on_update(1000, &message, now, &mut out);
        }
        assert_eq!(fake.peers[&1000].peer_state, 2);
        assert_ne!(fake.peers[&1000].own_gamemode, 0);
        assert!(!fake.peers[&1000].host_copy_handles.is_empty());
        assert!(fake.peers[&1000].racing);

        // The guest finishes too. The stand-in is still in the race when
        // the results are counted, and leaves once the guest is in the lobby.
        for value in [10, 11, 2] {
            out.clear();
            let message = state(&fake, value);
            fake.on_update(1005, &message, now, &mut out);
            let left = fake.peers[&1005].own_gamemode == 0;
            assert_eq!(left, value == 2, "at state {value}");
        }
        for pid in [1000, 1005] {
            let peer = &fake.peers[&pid];
            assert_eq!(peer.peer_state, 2);
            assert!(!peer.racing);
            assert_eq!(peer.own_gamemode, 0);
            assert!(peer.host_copy_handles.is_empty());
            assert_eq!(peer.own_car, 0x0740_0200 | pid);
        }
    }

    #[test]
    fn ai_car_follows_the_hosts_state_with_its_own_clock() {
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.ai_slot = true;
        fake.want_peer(1000, None, String::new());
        fake.want_peer(1005, None, String::new());
        fake.room_host_pid = Some(1000);
        for pid in [1000, 1005] {
            let peer = fake.peers.get_mut(&pid).expect("peer");
            // Station 2 => 600 ms behind the host.
            peer.my_station = (CLASS_STATION << 22) | 2;
            peer.creates_sent = true;
            peer.peer_state = 8;
            peer.clock_base = Some((1000, now));
            peer.my_id = 1;
            peer.peer_sig = [1; 4];
            peer.own_car = if pid == 1000 {
                0x0740_0201
            } else {
                0x0740_0301
            };
        }
        {
            let host = fake.peers.get_mut(&1000).expect("host");
            host.peer_state = 9;
            host.peer_car = 0x0740_0101;
        }
        let mut host_state = [0u8; 23];
        host_state[0..2].copy_from_slice(&f16_bits(12.5).to_le_bytes());
        host_state[18..20].copy_from_slice(&111u16.to_le_bytes());
        host_state[20] = 0x7F;
        host_state[21..23].copy_from_slice(&5u16.to_le_bytes());
        let first = fake.update_message(0x0740_0101, 1, &host_state);
        let mut out = Vec::new();
        fake.on_update(1000, &first, now, &mut out);
        // The host's own car state was captured and sent to both sessions
        // immediately (not the host's AI car or a parked state).
        assert_eq!(fake.follow_history.len(), 1);
        assert_eq!(out.len(), 2, "car update goes to host and guest sessions");
        let state = fake.ai_car_state(1005, now).expect("followed state");
        assert_eq!(&state[..18], &host_state[..18]);
        assert_eq!(&state[21..], &host_state[21..]);
        let expected_clock = (fake.clock_for(1005, now) & 0x7FFF) as u16;
        assert_eq!(
            u16::from_le_bytes([state[18], state[19]]),
            expected_clock,
            "host's packet clock is replaced by our session clock"
        );

        // A later host state is followed only after the lag has passed;
        // until then the car holds the previous sample.
        let mut newer = host_state;
        newer[18..20].copy_from_slice(&222u16.to_le_bytes());
        newer[21..23].copy_from_slice(&9u16.to_le_bytes());
        let second = fake.update_message(0x0740_0101, 1, &newer);
        let later = now + Duration::from_millis(500);
        out.clear();
        fake.on_update(1000, &second, later, &mut out);
        assert_eq!(fake.follow_history.len(), 2);
        let held = fake
            .ai_car_state(1005, later + Duration::from_millis(100))
            .expect("held state");
        assert_eq!(
            u16::from_le_bytes([held[21], held[22]]),
            5,
            "100 ms after the newer state, it is still inside the lag"
        );
        let moved = fake
            .ai_car_state(1005, later + Duration::from_millis(600))
            .expect("moved state");
        assert_eq!(u16::from_le_bytes([moved[21], moved[22]]), 9);

        // A different host car (or any peer that is not the room host)
        // is not followed, and the stopped race stops car updates.
        fake.peers.get_mut(&1000).expect("host").peer_state = 10;
        assert!(!fake.host_is_racing());
        out.clear();
        fake.send_ai_car_updates(later + Duration::from_millis(400), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_granted_block_is_the_frozen_majority_not_the_station_number() {
        // 2-real + 1-stand-in lobby (live 2026-12-16): the stand-in
        // mapped to station 3 was answered with 15 block-2 and 6
        // block-3 answers. Block 2 was the host's allocation (its copies
        // and the guest's load validation used it); overriding with the
        // station number 3 made every guest abort 8 -> 12 at load.
        let mut fake = FakeStation::new(1024, "Stand-in");
        fake.want_peer(1039, None, String::new());
        fake.peers.get_mut(&1039).expect("peer").my_station = 0x00C0_0003;
        for _ in 0..3 {
            fake.note_id_block(1039, 0x301, 0x003F_FFFE);
        }
        for _ in 0..7 {
            fake.note_id_block(1039, 0x201, 0x003F_FFFE);
        }
        assert_eq!(fake.own_block(0x00C0_0003), 2);
        // The eighth vote freezes block 2; a later block-3 answer naming
        // our station number must not move handles already sent.
        fake.note_id_block(1039, 0x201, 0x003F_FFFE);
        assert!(fake.id_block_frozen);
        for _ in 0..6 {
            fake.note_id_block(1039, 0x301, 0x003F_FFFE);
        }
        assert_eq!(fake.own_block(0x00C0_0003), 2);
        assert_eq!(
            fake.handle(0x00C0_0003, CLASS_PLAYER_SETUP),
            (CLASS_PLAYER_SETUP << 22) | (2 << 8) | 1
        );
    }

    #[test]
    fn out_of_order_reliable_fragments_wait_for_the_missing_one() {
        // A lost or reordered UDP fragment (live 2026-12-18: a host join
        // burst left a stand-in stuck at SYNCING until a retry minutes
        // later) must wait for the missing reliable sequence. The game
        // resends it and acknowledges each sequence individually; skipping
        // ahead delivered the tail as a standalone NetZ payload and
        // dropped the retransmitted head as old.
        let mut fake = FakeStation::new(1007, "Stand-in");
        let addr: SocketAddr = "127.0.0.1:9103".parse().unwrap();
        fake.want_peer(1000, Some(addr), String::new());
        let now = Instant::now();
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.peer_sig = [5, 6, 7, 8];
            peer.my_connected = true;
            peer.peer_connected = true;
            peer.peer_syn = true;
            peer.peer_id = 9;
            peer.reliable_in_next = 4;
        }
        // Answering 0x15 makes the fake send its JOIN_REQUEST, observable
        // only after the whole reliable NetZ bundle is restored.
        let full = bundle(&[vec![0x15, 1, 0, 0, 0, 0, 0]]);
        let frag1 = encode_packet(
            DATA,
            FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
            7,
            [1, 2, 3, 4],
            4,
            [0; 4],
            1,
            &full[..5],
        );
        let frag2 = encode_packet(
            DATA,
            FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
            7,
            [1, 2, 3, 4],
            5,
            [0; 4],
            0,
            &full[5..],
        );
        let out = fake.on_datagram(1000, addr, &frag2, now);
        assert_eq!(fake.peers[&1000].reliable_in_next, 4);
        assert!(fake.peers[&1000].ahead.contains_key(&5));
        assert!(
            out.iter().all(|(_, packet)| {
                parse_packet(packet).is_some_and(|(p, _)| p.kind == DATA && p.flags & FLAG_ACK != 0)
            }),
            "only the seen packet is acknowledged, nothing is delivered yet"
        );
        let out = fake.on_datagram(1000, addr, &frag1, now);
        assert_eq!(fake.peers[&1000].reliable_in_next, 6);
        assert!(fake.peers[&1000].ahead.is_empty());
        assert!(
            out.iter().any(|(_, packet)| {
                parse_packet(packet).is_some_and(|(p, _)| {
                    p.kind == DATA && p.flags & FLAG_RELIABLE != 0 && p.flags & FLAG_ACK == 0
                })
            }),
            "the missing first fragment restores the bundle and its reply"
        );
    }

    #[test]
    fn an_announce_answered_before_our_connect_is_still_registered() {
        let mut fake = FakeStation::new(1007, "Stand-in");
        let addr: SocketAddr = "127.0.0.1:9103".parse().unwrap();
        fake.want_peer(1000, Some(addr), String::new());
        let now = Instant::now();
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.peer_sig = [5, 6, 7, 8];
        }
        let mut out = Vec::new();
        fake.on_message(1000, &[0x15, 1, 0, 0, 0, 0, 0], now, &mut out);
        assert!(out.is_empty(), "our session is not up yet");
        fake.peers.get_mut(&1000).expect("peer").my_connected = true;
        fake.register_if_ready(1000, now, &mut out);
        assert_eq!(out.len(), 1);
        fake.register_if_ready(1000, now, &mut out);
        assert_eq!(out.len(), 1, "once only");
    }

    #[test]
    fn only_the_host_offers_a_session_clock() {
        let clock_offered = |mut fake: FakeStation| {
            fake.want_peer(1000, None, String::new());
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            let mut out = Vec::new();
            fake.send_established(1000, Instant::now(), &mut out);
            let station = fake.peers[&1000].my_station;
            let clock = fake
                .handle_idx(station, CLASS_SESSION_CLOCK, 3)
                .to_le_bytes();
            out.iter()
                .filter_map(|(_, datagram)| parse_packet(datagram))
                .flat_map(|(packet, _)| packet.payload)
                .collect::<Vec<u8>>()
                .windows(4)
                .any(|window| window == clock)
        };
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        assert!(clock_offered(FakeStation::new_seat_warmer(
            1024, "Stand-in", config
        )));
        assert!(!clock_offered(FakeStation::new(1025, "Stand-in 2")));
    }

    #[test]
    fn reordered_connect_does_not_skip_the_data_before_it() {
        // CONNECT consumes a reliable sequence, but it is not DATA. If the
        // DATA numbered before it arrives first (or the CONNECT arrives
        // before its preceding DATA), it must still be consumed in order:
        // moving `reliable_in_next` straight past CONNECT skipped the
        // missing DATA as old and left the host waiting.
        let mut fake = FakeStation::new(1007, "Stand-in");
        let addr: SocketAddr = "127.0.0.1:9103".parse().unwrap();
        fake.want_peer(1000, Some(addr), String::new());
        let now = Instant::now();
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.my_connected = true;
        }
        let full = bundle(&[vec![0x15, 1, 0, 0, 0, 0, 0]]);
        let data = encode_packet(
            DATA,
            FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
            7,
            [1, 2, 3, 4],
            2,
            [0; 4],
            0,
            &full,
        );
        let connect = encode_packet(
            CONNECT,
            FLAG_RELIABLE | FLAG_NEED_ACK | FLAG_HAS_SIZE,
            7,
            [1, 2, 3, 4],
            1,
            [5, 6, 7, 8],
            0,
            &[8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        // DATA sequence 2 arrives before CONNECT sequence 1.
        let out = fake.on_datagram(1000, addr, &data, now);
        assert_eq!(fake.peers[&1000].reliable_in_next, 1);
        assert!(fake.peers[&1000].ahead.contains_key(&2));
        assert!(
            out.iter().all(|(_, packet)| {
                parse_packet(packet).is_some_and(|(p, _)| p.kind == DATA && p.flags & FLAG_ACK != 0)
            }),
            "nothing is delivered before CONNECT consumes sequence 1"
        );
        // CONNECT fills the gap and releases the held 0x15 reply.
        let out = fake.on_datagram(1000, addr, &connect, now);
        assert_eq!(fake.peers[&1000].reliable_in_next, 3);
        assert!(fake.peers[&1000].ahead.is_empty());
        assert!(
            out.iter().any(|(_, packet)| {
                parse_packet(packet).is_some_and(|(p, _)| {
                    p.kind == DATA && p.flags & FLAG_RELIABLE != 0 && p.flags & FLAG_ACK == 0
                })
            }),
            "the held DATA is delivered once CONNECT arrives"
        );
        // A retransmitted CONNECT must not move the cursor backwards or
        // consume the next data sequence.
        fake.on_datagram(1000, addr, &connect, now);
        assert_eq!(fake.peers[&1000].reliable_in_next, 3);
    }

    #[test]
    fn a_station_round_trips_through_the_saved_state() {
        // A server restart must not lose the session the host is still
        // sending on (live 2026-12-14: after a restart the host kept
        // polling and the stand-in answered nothing).
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "Stand-in");
        fake.ai_slot = !crate::server::switched_on("SPLITSECPC_STANDIN_AI");
        fake.want_peer(
            1039,
            Some("10.0.0.5:9103".parse().unwrap()),
            "prudp:/address=10.0.0.1;port=4000".into(),
        );
        fake.room_host_pid = Some(1039);
        fake.id_block_votes.insert(2, 21);
        fake.id_block_frozen = true;
        fake.station_list
            .push((0x00C0_0002, vec!["prudp:/address=10.0.0.2;port=2".into()]));
        fake.clock_base = Some((12345, now - Duration::from_secs(3)));
        fake.cls0_sub1_template = Some(vec![0x16, 1, 2, 3]);
        {
            let peer = fake.peers.get_mut(&1039).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.peer_id = 9;
            peer.peer_sig = [5, 6, 7, 8];
            peer.peer_station = 0x00C0_0001;
            peer.my_station = 0x00C0_0002;
            peer.peer_connected = true;
            peer.my_connected = true;
            peer.announced = true;
            peer.registered = true;
            peer.reliable_out = 41;
            peer.unreliable_out = 17;
            peer.ping_out = 3;
            peer.reliable_in_next = 23;
            peer.create_counter = 77;
            peer.event_counter = 500;
            peer.objects.insert(0x1234_0005, (5, 0x0140_0005));
            peer.objects.insert(0x8C00_0201, (35, 0));
            peer.class5.push(0x0140_0005);
            peer.event_target = 0x5C00_0001;
            peer.seen_room_state = true;
            peer.lobby_objects_done = true;
            peer.creates_sent = true;
            peer.kind0_sent = true;
            peer.kind0_answers = 21;
            peer.peer_state = 4;
            peer.room_slots[2] = 0x00C0_0002;
            peer.room_seed = 330;
            peer.difficulty = Some(1);
            peer.slot_finalized = true;
            peer.own_setup_sent = true;
            peer.own_idx33 = 2;
            peer.own_idx29 = 2;
            peer.own_car = 0x7400_0201;
            peer.host_copy_handles.push(0x7400_0202);
            peer.grid_state = Some(vec![1, 2, 3]);
            peer.racing = true;
            peer.unacked.insert(
                22,
                Unacked {
                    datagram: vec![9, 9],
                    sent: now,
                    tries: 1,
                },
            );
        }
        let handle_before = fake.handle(0x00C0_0002, CLASS_PLAYER_UPDATER);

        let saved = fake.save(now);
        let restored = FakeStation::restore(&saved).expect("restores");
        assert_eq!(restored.pid, 1024);
        assert_eq!(restored.name, "Stand-in");
        assert_eq!(
            restored.ai_slot,
            crate::server::switched_on("SPLITSECPC_STANDIN_AI")
        );
        assert_eq!(restored.host_pid, Some(1039));
        assert_eq!(restored.room_host_pid, Some(1039));
        assert_eq!(restored.id_block_votes.get(&2), Some(&21));
        assert!(restored.id_block_frozen);
        assert_eq!(restored.station_list, fake.station_list);
        assert_eq!(restored.cls0_sub1_template, Some(vec![0x16, 1, 2, 3]));
        assert_eq!(restored.clock_base.map(|(v, _)| v), Some(12345));
        assert_eq!(
            restored.handle(0x00C0_0002, CLASS_PLAYER_UPDATER),
            handle_before
        );
        let peer = restored.peers.get(&1039).expect("peer restored");
        assert_eq!(
            (peer.my_id, peer.my_sig, peer.peer_id, peer.peer_sig),
            (7, [1, 2, 3, 4], 9, [5, 6, 7, 8])
        );
        assert_eq!(
            (peer.my_station, peer.peer_station),
            (0x00C0_0002, 0x00C0_0001)
        );
        assert!(peer.peer_connected && peer.my_connected && peer.announced && peer.registered);
        assert_eq!(
            (
                peer.reliable_out,
                peer.unreliable_out,
                peer.ping_out,
                peer.reliable_in_next
            ),
            (41, 17, 3, 23)
        );
        assert_eq!(peer.objects.len(), 2);
        assert_eq!(peer.objects.get(&0x1234_0005), Some(&(5, 0x0140_0005)));
        assert_eq!(peer.class5, vec![0x0140_0005]);
        assert_eq!(peer.event_target, 0x5C00_0001);
        assert_eq!(peer.peer_state, 4);
        assert_eq!(peer.room_slots[2], 0x00C0_0002);
        assert_eq!(peer.room_seed, 330);
        assert_eq!(peer.difficulty, Some(1));
        assert_eq!(peer.own_idx33, 2);
        assert_eq!(peer.own_car, 0x7400_0201);
        assert_eq!(peer.host_copy_handles, vec![0x7400_0202]);
        assert_eq!(peer.grid_state, Some(vec![1, 2, 3]));
        assert!(peer.racing);
        assert_eq!(
            peer.unacked.get(&22).map(|u| u.datagram.clone()),
            Some(vec![9, 9])
        );
    }

    #[test]
    fn a_paired_standin_never_becomes_the_session_host() {
        // Pairing stand-ins runs before the host's port mapping (see
        // `RaceTunnel::set_standin_peers`); the other stand-in is a
        // station, not the session's host.
        let mut fake = FakeStation::new(1025, "Stand-in 2");
        fake.want_station_peer(1024, None, "prudp:/address=1.2.3.4;port=31200".into());
        assert_eq!(fake.host_pid, None);
        fake.want_peer(1039, None, "prudp:/address=1.2.3.4;port=31203".into());
        assert_eq!(fake.host_pid, Some(1039));
        assert!(fake.peers.contains_key(&1024));
        assert!(fake.peers.contains_key(&1039));
    }

    #[test]
    fn the_registration_after_the_0x15_is_the_captured_constant() {
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.peer_sig = [5, 6, 7, 8];
            peer.my_connected = true;
        }
        let mut out = Vec::new();
        fake.on_message(1000, &[0x15, 1, 0, 0, 0, 0], Instant::now(), &mut out);
        assert_eq!(out.len(), 1);
        let (packet, rest) = parse_packet(&out[0].1).unwrap();
        assert!(rest.is_empty());
        assert_eq!(packet.kind, DATA);
        assert_eq!(packet.sequence, 1);
        // The captured packet (matches 160 to 171), checksum included.
        assert_eq!(
            packet
                .payload
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "230000000002020c0100110096001007680400000000000002003000010000000000000000000092"
        );
        // And only once.
        let mut out = Vec::new();
        fake.on_message(1000, &[0x15, 1, 0, 0, 0, 0], Instant::now(), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn clock_packet_shape() {
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        let packet = fake.clock_packet(1000, Instant::now());
        assert_eq!(packet.len(), 30);
        assert_eq!(packet[4], 0x0A);
        assert_eq!(u32_at(&packet, 11), Some(MY_STATION));
        assert_eq!(packet[15], 3);
        assert_eq!(u16_at(&packet, 19), Some(12));
        assert_eq!(checksum_with(0, &packet[..29]), packet[29]);
        assert!(netz_messages(&packet).is_some());
    }

    #[test]
    fn station_clock_adopts_the_host_once() {
        // The single station clock comes from the room host's first
        // SyncRequest; a guest pulse in a different frame must not
        // rebase it (lobby 43: per-peer adoption froze the guest's
        // elimination timer at 0).
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new()); // host_pid = host
        fake.want_peer(1005, None, String::new());
        let t0 = Instant::now();
        let sync_request = |clock: u64| {
            let mut body = Vec::new();
            body.extend_from_slice(&1u16.to_le_bytes());
            body.extend_from_slice(&0x043Cu16.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&0x00C0_0001u32.to_le_bytes());
            body.extend_from_slice(&0x0480_0003u32.to_le_bytes());
            body.extend_from_slice(&CLOCK_SYNC_REQUEST.to_le_bytes());
            body.extend_from_slice(&clock.to_le_bytes());
            netz_packet(0x0A, &body)
        };
        let mut out = Vec::new();
        fake.on_netz(1000, sync_request(123_456), t0, &mut out);
        assert_eq!(
            fake.station_clock(t0 + Duration::from_secs(2)),
            123_456 + 2_000
        );
        fake.on_netz(
            1005,
            sync_request(999_999),
            t0 + Duration::from_secs(3),
            &mut out,
        );
        assert_eq!(
            fake.station_clock(t0 + Duration::from_secs(4)),
            123_456 + 4_000
        );
    }

    #[test]
    fn guest_clock_readopts_on_every_pulse() {
        // Toward a guest we present its own frame, re-adopted on
        // every SyncRequest, so a pause in its clock (wall time
        // passing during loading while its clock stands still)
        // cannot drift ours ahead of it (lobby 43 frozen timer),
        // and the host session's separate epoch never leaks in
        // (lobby 44's -13 s jump).
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        fake.want_peer(1005, None, String::new());
        let t0 = Instant::now();
        let sync_request = |clock: u64| {
            let mut body = Vec::new();
            body.extend_from_slice(&1u16.to_le_bytes());
            body.extend_from_slice(&0x043Cu16.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&0x00C0_0002u32.to_le_bytes());
            body.extend_from_slice(&0x0480_0003u32.to_le_bytes());
            body.extend_from_slice(&CLOCK_SYNC_REQUEST.to_le_bytes());
            body.extend_from_slice(&clock.to_le_bytes());
            netz_packet(0x0A, &body)
        };
        let mut out = Vec::new();
        fake.on_netz(1005, sync_request(500_000), t0, &mut out);
        assert_eq!(fake.clock_for(1005, t0 + Duration::from_secs(2)), 502_000);
        // 10 s of wall time pass (loading) while the guest clock
        // advances only 5 s; re-adoption keeps us with it.
        fake.on_netz(
            1005,
            sync_request(505_000),
            t0 + Duration::from_secs(10),
            &mut out,
        );
        assert_eq!(fake.clock_for(1005, t0 + Duration::from_secs(12)), 507_000);
        let packet = fake.clock_packet(1005, t0 + Duration::from_secs(12));
        assert_eq!(u64_at(&packet, 21), Some(507_000));
    }

    #[test]
    fn host_guest_clock_tap_sets_the_guest_frame() {
        // The tunnel taps the host's SyncRequest clock from the
        // host->guest session; presented toward the guest, that
        // frame pools consistently with its host-session offset
        // (no jump when our pulses start, lobby 47).
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        fake.want_peer(1005, None, String::new());
        fake.room_host_pid = Some(1000);
        let t0 = Instant::now();
        let mut body = Vec::new();
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&0x043Cu16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0x00C0_0001u32.to_le_bytes());
        body.extend_from_slice(&0x0480_0003u32.to_le_bytes());
        body.extend_from_slice(&CLOCK_SYNC_REQUEST.to_le_bytes());
        body.extend_from_slice(&777_000u64.to_le_bytes());
        let payload = netz_packet(0x0A, &body);
        let datagram = encode_packet(DATA, FLAG_HAS_SIZE, 7, [1, 2, 3, 4], 1, [0; 4], 0, &payload);
        fake.note_host_guest_clock(1000, 1005, &datagram, t0);
        assert_eq!(fake.clock_for(1005, t0 + Duration::from_secs(3)), 780_000);
        // The host's SyncResponse to a guest pulse carries the same
        // host clock as its second argument - and host SyncRequests
        // to the guest are rare, so tap those too.
        let mut body = Vec::new();
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&0x083Cu16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0x00C0_0001u32.to_le_bytes());
        body.extend_from_slice(&0x0480_0103u32.to_le_bytes());
        body.extend_from_slice(&CLOCK_SYNC_RESPONSE.to_le_bytes());
        body.extend_from_slice(&111u64.to_le_bytes());
        body.extend_from_slice(&888_000u64.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        let payload = netz_packet(0x0A, &body);
        let datagram = encode_packet(DATA, FLAG_HAS_SIZE, 7, [1, 2, 3, 4], 2, [0; 4], 0, &payload);
        fake.note_host_guest_clock(1000, 1005, &datagram, t0 + Duration::from_secs(10));
        assert_eq!(fake.clock_for(1005, t0 + Duration::from_secs(12)), 890_000);
        // The reverse direction is not a host->guest tap.
        fake.note_host_guest_clock(1005, 1000, &datagram, t0 + Duration::from_secs(14));
        assert_eq!(fake.clock_for(1005, t0 + Duration::from_secs(15)), 893_000);
    }

    #[test]
    fn handshake_between_two_fake_stations() {
        // Two stand-ins talking PRUDP to each other complete both
        // handshakes and exchange announces, pumping datagrams between
        // them with time advancing in 200 ms steps.
        let addr_a: SocketAddr = "127.0.0.1:9103".parse().unwrap();
        let addr_b: SocketAddr = "127.0.0.1:9104".parse().unwrap();
        let mut a = FakeStation::new(1007, "Stand-in");
        let mut b = FakeStation::new(1000, "Host");
        a.want_peer(
            1000,
            Some(addr_b),
            "prudp:/address=127.0.0.1;port=9104".into(),
        );
        b.want_peer(
            1007,
            Some(addr_a),
            "prudp:/address=127.0.0.1;port=9103".into(),
        );
        let mut now = Instant::now();
        let mut a_out = a.tick(now);
        let mut b_out: Vec<Out> = Vec::new();
        for _ in 0..40 {
            now += Duration::from_millis(200);
            let mut next_a = Vec::new();
            let mut next_b = Vec::new();
            for (dest, datagram) in a_out.drain(..) {
                assert_eq!(dest, 1000);
                next_b.extend(b.on_datagram(1007, addr_a, &datagram, now));
            }
            for (dest, datagram) in b_out.drain(..) {
                assert_eq!(dest, 1007);
                next_a.extend(a.on_datagram(1000, addr_b, &datagram, now));
            }
            next_a.extend(a.tick(now));
            next_b.extend(b.tick(now));
            a_out = next_a;
            b_out = next_b;
            if a.peers[&1000].my_connected
                && b.peers[&1007].my_connected
                && a.peers[&1000].announced
                && b.peers[&1007].announced
            {
                break;
            }
        }
        assert!(
            a.peers[&1000].my_connected,
            "A's initiated session connects"
        );
        assert!(
            b.peers[&1007].my_connected,
            "B's initiated session connects"
        );
        assert!(a.peers[&1000].announced, "A announced its stations");
        assert!(b.peers[&1007].announced, "B announced its stations");
    }

    #[test]
    fn stray_datagrams_after_a_clear_do_not_resurrect_the_peer() {
        // Lobbies 30-32 (2026-12-13): after `clear_peers` the games
        // kept resending the dead lobby's reliable data to the
        // stand-in's ports. Each datagram recreated the peer and
        // marked it wanted, so `tick` initiated seconds later to
        // a peer with no station mapping; the game's
        // dropped zero-handle CONNECT left a half-open zombie that
        // then blocked the next lobby. While idle (no `host_pid`)
        // a datagram must not mark the peer wanted; a `want_peer`
        // (this station seeded in a lobby) still initiates at once.
        let addr: SocketAddr = "127.0.0.1:9103".parse().unwrap();
        let mut fake = FakeStation::new(1024, "Stand-in");
        fake.want_peer(1000, Some(addr), "prudp:/address=127.0.0.1;port=1".into());
        fake.clear_peers();
        let now = Instant::now();
        let stale = encode_packet(DATA, FLAG_HAS_SIZE, 7, [0; 4], 5, [0; 4], 0, &[1, 2, 3]);
        fake.on_datagram(1000, addr, &stale, now);
        assert!(
            !fake.peers[&1000].want,
            "a stray datagram while idle does not mark the peer wanted"
        );
        let out = fake.tick(now + Duration::from_secs(10));
        assert!(out.is_empty(), "nothing initiated toward a zombie peer");
        assert!(!fake.peers[&1000].my_syn_sent);
        // Seeded in a lobby again: the tunnel asks for the peer and
        // initiation proceeds (hosts go first, immediately).
        fake.want_peer(1000, Some(addr), "prudp:/address=127.0.0.1;port=1".into());
        let out = fake.tick(now + Duration::from_secs(10));
        assert!(!out.is_empty(), "wanted peer initiates");
        assert!(fake.peers[&1000].my_syn_sent);
    }

    /// The captured four-station mapping (125649): A is us (station 4),
    /// B the host (station 1), then a u16 count and per-station handle,
    /// URL count and URLs. The old parser read offset 12 as a single
    /// "third station"; with two real guests it saw station 2 and lost
    /// station 3 entirely.
    #[test]
    fn mapping_lists_every_other_station() {
        let a = 0x00C0_0004u32;
        let b = 0x00C0_0001u32;
        let mut message = vec![0x01, 0x01];
        message.extend_from_slice(&a.to_le_bytes());
        message.extend_from_slice(&b.to_le_bytes());
        message.extend_from_slice(&2u16.to_le_bytes());
        let entries: [(u32, [&str; 2], usize); 2] = [
            (
                0x00C0_0002,
                [
                    "prudp:/address=192.168.3.30;port=9103\0",
                    "prudp:/address=192.168.3.30;port=31200;sid=1\0",
                ],
                2,
            ),
            (
                0x00C0_0003,
                [
                    "prudp:/address=192.168.3.3;port=9103\0",
                    "prudp:/address=192.168.3.30;port=31202;sid=1\0",
                ],
                2,
            ),
        ];
        for (station, urls, count) in entries {
            message.extend_from_slice(&station.to_le_bytes());
            message.extend_from_slice(&(count as u32).to_le_bytes());
            for url in &urls[..count] {
                message.extend_from_slice(&(url.len() as u16).to_le_bytes());
                message.extend_from_slice(url.as_bytes());
            }
        }
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.peer_sig = [5, 6, 7, 8];
            peer.my_connected = true;
        }
        let mut out = Vec::new();
        fake.on_message(1000, &message, Instant::now(), &mut out);
        {
            let peer = &fake.peers[&1000];
            assert_eq!(peer.my_station, a, "A names our station");
            assert_eq!(peer.peer_station, b, "B names the sender's station");
        }
        assert_eq!(fake.station_list.len(), 2);
        assert_eq!(fake.station_list[0].0, 0x00C0_0002);
        assert_eq!(fake.station_list[0].1.len(), 2);
        assert_eq!(fake.station_list[1].0, 0x00C0_0003);
        assert_eq!(
            fake.station_list[1].1[1],
            "prudp:/address=192.168.3.30;port=31202;sid=1"
        );
        // The 0x0d ack echoes B then A, as the captured mapping answer.
        let mut ack = vec![0x0D, 1, 0];
        ack.extend_from_slice(&b.to_le_bytes());
        ack.extend_from_slice(&a.to_le_bytes());
        assert_eq!(out.len(), 1);
        assert!(
            out[0].1.windows(ack.len()).any(|window| window == ack),
            "the mapping is acked: {:02x?}",
            out[0].1
        );
    }

    /// In a two-real-player lobby the host's list has exactly one other
    /// station, which identifies the peer when its session never carried
    /// the mapping itself.
    #[test]
    fn a_single_listed_station_resolves_the_peer() {
        let mut message = vec![0x01, 0x01];
        message.extend_from_slice(&0x00C0_0003u32.to_le_bytes());
        message.extend_from_slice(&0x00C0_0001u32.to_le_bytes());
        message.extend_from_slice(&1u16.to_le_bytes());
        message.extend_from_slice(&0x00C0_0002u32.to_le_bytes());
        message.extend_from_slice(&0u32.to_le_bytes());
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        let mut out = Vec::new();
        fake.on_message(1000, &message, Instant::now(), &mut out);
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.peer_station = 0; // no direct session knowledge
        }
        assert_eq!(fake.resolve_peer_station(1000, 0x00C0_0003), 0x00C0_0002);
    }

    /// A host method RESPONSE (`0x0B`) to a kind-0 IDGenerator event,
    /// carrying `new_start` in its new `m_oMasterRange` at offset 11.
    fn grant_response(counter: u16, new_start: u32) -> Vec<u8> {
        let mut message = vec![0x0B];
        message.extend_from_slice(&counter.to_le_bytes());
        message.extend_from_slice(&[0x01, 0x00, 0x06, 0x00]);
        // The granted range starts one block below the generator's new one.
        message.extend_from_slice(&(new_start - 0x100).to_le_bytes());
        message.extend_from_slice(&new_start.to_le_bytes());
        message
    }

    /// A broadcast dataset-1 UPDATE of an IDGenerator (class 5).
    fn id_generator_update(start: u32, size: u32) -> Vec<u8> {
        let mut answer = vec![0x02];
        answer.extend_from_slice(&0x0140_0002u32.to_le_bytes());
        answer.push(1);
        answer.extend_from_slice(&start.to_le_bytes());
        answer.extend_from_slice(&size.to_le_bytes());
        answer
    }

    /// The host's IDGenerator response grants a 0x100 object-ID block;
    /// it is not `(station - 1)`. The four-station capture: station 3
    /// held block 1, station 4 block 3, with per-class answers 0x0301,
    /// 0x0402 and 0x0322 - the majority carries the block. Only the
    /// method RESPONSE to our own kind-0 events grants a block; the
    /// dataset-1 UPDATE broadcasts seen on the same connection do not.
    #[test]
    fn granted_block_names_our_object_handles() {
        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        let now = Instant::now();
        let mut out = Vec::new();
        for (counter, start) in [(3u16, 0x0301u32), (4, 0x0402), (5, 0x0322)] {
            fake.on_message(1000, &grant_response(counter, start), now, &mut out);
        }
        assert_eq!(fake.own_block(3), 3, "the majority block is the station's");
        // Broadcast updates naming another station's allocation must
        // neither vote nor freeze (two stand-ins requesting in the same
        // host tick see the other's block-1 broadcast before their own
        // response, live 2026-12-17).
        for _ in 0..8 {
            fake.on_update(
                1000,
                &id_generator_update(0x0901, 0x003F_FFFE),
                now,
                &mut out,
            );
        }
        assert!(!fake.id_block_frozen);
        assert_eq!(fake.own_block(3), 3);
        // Eight responses for a block decide it; a later response granting
        // another must not move handles already sent.
        for counter in 6..14 {
            fake.on_update(
                1000,
                &id_generator_update(0x0701, 0x003F_FFFE),
                now,
                &mut out,
            );
            fake.on_message(1000, &grant_response(counter, 0x0301), now, &mut out);
        }
        assert!(fake.id_block_frozen);
        fake.on_message(1000, &grant_response(14, 0x0901), now, &mut out);
        assert_eq!(fake.own_block(3), 3, "the frozen block stays");
        assert_eq!(
            fake.handle_idx(3, CLASS_PLAYER_UPDATER, 1),
            (CLASS_PLAYER_UPDATER << 22) | (3 << 8) | 1
        );
        assert_eq!(
            fake.handle(3, CLASS_PLAYER_SETUP),
            (CLASS_PLAYER_SETUP << 22) | (3 << 8) | 1
        );
        // The clock target keeps the captured per-session numbering
        // (station - 1), which a real guest accepted live.
        assert_eq!(
            fake.clock_target(3),
            (CLASS_SESSION_CLOCK << 22) | (2 << 8) | 3
        );
        // A size other than the ID space's bound is not a grant.
        let mut other = FakeStation::new(1008, "Stand-in 2");
        other.want_peer(1000, None, String::new());
        other.note_id_block(1000, 0x0A01, 0x0000_00FF);
        assert!(other.id_block_votes.is_empty());
        assert_eq!(other.own_block(3), 2, "no vote keeps the fallback");
    }

    /// Two stand-ins joining a solo host in the same tick both see the
    /// host's block-1 broadcast updates; only the responses to their own
    /// kind-0 events grant their block, and broadcast updates must not
    /// count as answers (all 21 responses are needed before our objects).
    #[test]
    fn simultaneous_standins_take_their_own_response_block() {
        let now = Instant::now();
        let mut out = Vec::new();
        let mut station3 = FakeStation::new(1025, "SMITH");
        station3.want_peer(1041, None, String::new());
        {
            let peer = station3.peers.get_mut(&1041).expect("peer");
            peer.my_station = 0x00C0_0003;
            peer.class5 = (0..21u32)
                .map(|i| (CLASS_ID_GENERATOR << 22) | (2 + i))
                .collect();
            peer.kind0_sent = true;
            peer.kind0_at = Some(now);
        }
        // The other station's 21 block-1 broadcast updates arrive first.
        for i in 0..21u32 {
            let mut start = 0x0101u32;
            if matches!(i, 1 | 7 | 9 | 12 | 13 | 15) {
                start = 0x0202;
            }
            let block = start >> 8;
            assert_eq!(
                block,
                if matches!(i, 1 | 7 | 9 | 12 | 13 | 15) {
                    2
                } else {
                    1
                }
            );
            station3.on_update(
                1041,
                &id_generator_update(start, 0x003F_FFFE),
                now,
                &mut out,
            );
        }
        assert_eq!(
            station3.peers[&1041].kind0_answers, 0,
            "updates are not answers"
        );
        assert!(station3.id_block_votes.is_empty(), "updates do not vote");
        assert!(!station3.peers[&1041].creates_sent);
        // Only our own responses (block 2 on the base-0 generators)
        // grant block 2; earlier broadcast votes never entered.
        for i in 0..21u16 {
            let mut start = 0x0201u32;
            if matches!(i, 1 | 7 | 9 | 12 | 13 | 15) {
                start = 0x0302;
            }
            station3.on_message(1041, &grant_response(7 + i, start), now, &mut out);
            if i == 19 {
                assert!(!station3.peers[&1041].creates_sent, "not all answered yet");
            }
        }
        assert!(station3.id_block_frozen);
        assert_eq!(station3.own_block(0x00C0_0003), 2);
        assert!(station3.peers[&1041].creates_sent);
        assert_eq!(station3.peers[&1041].kind0_answers, 21);
    }

    /// The whole joiner flow the 2-real-player + 1 stand-in lobby runs,
    /// in wire order: the host's ver-01 mapping names our station, its
    /// lobby objects (21 IDGenerators, message pump, room state) make us
    /// send kind-0 events, its dataset-1 answers grant our ID block, and
    /// our own objects and owner bundle must then carry that block.
    #[test]
    fn joiner_flow_uses_the_mapping_and_the_granted_block() {
        fn creates_in(out: &[Out]) -> Vec<(u32, u32)> {
            let mut handles = Vec::new();
            for (_, packet) in out {
                let Some((parsed, _)) = parse_packet(packet) else {
                    continue;
                };
                if parsed.kind != DATA {
                    continue;
                }
                let Some(messages) = netz_messages(&parsed.payload) else {
                    continue;
                };
                for message in messages {
                    if message.len() >= 26 && message[0] == 0x10 {
                        let handle = u32_at(&message, 9).unwrap_or(0);
                        handles.push((handle >> 22, handle));
                    }
                }
            }
            handles
        }

        let mut fake = FakeStation::new(1007, "Stand-in");
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 7;
            peer.my_sig = [1, 2, 3, 4];
            peer.peer_sig = [5, 6, 7, 8];
            peer.my_connected = true;
        }
        let now = Instant::now();
        let mut out = Vec::new();

        // 1. The host's mapping: we are its station 3, it is station 1.
        let mut mapping = vec![0x01, 0x01];
        mapping.extend_from_slice(&0x00C0_0003u32.to_le_bytes());
        mapping.extend_from_slice(&0x00C0_0001u32.to_le_bytes());
        mapping.extend_from_slice(&0u16.to_le_bytes());
        fake.on_netz(1000, bundle(&[mapping]), now, &mut out);
        assert_eq!(fake.peers[&1000].my_station, 0x00C0_0003);
        assert_eq!(fake.peers[&1000].peer_station, 0x00C0_0001);
        assert!(!out.is_empty(), "the mapping is acked");

        // 2. The host's lobby objects, in its captured order: the 21
        // IDGenerators, then the message pump (class 23) and the room
        // state (class 27, the last create - the trigger).
        let indexes = [
            0x02u32, 0x03, 0x04, 0x05, 0x06, 0x0C, 0x12, 0x13, 0x14, 0x16, 0x17, 0x18, 0x19, 0x1A,
            0x1B, 0x1C, 0x1D, 0x1E, 0x1F, 0x20, 0x21,
        ];
        let mut creates = Vec::new();
        for index in indexes {
            creates.push(fake.create_message(1000, (CLASS_ID_GENERATOR << 22) | index, &[]));
        }
        creates.push(fake.create_message(1000, (CLASS_DO_MESSAGES << 22) | 4, &[]));
        creates.push(fake.create_message(1000, (CLASS_ROOM_STATE << 22) | 7, &[]));
        out.clear();
        fake.on_netz(1000, bundle(&creates), now, &mut out);
        {
            let peer = &fake.peers[&1000];
            assert_eq!(peer.class5.len(), 21);
            assert!(
                peer.kind0_sent,
                "the kind-0 burst follows the lobby objects"
            );
            assert_eq!(peer.event_target, (CLASS_DO_MESSAGES << 22) | 4);
        }
        // One event per IDGenerator, each 21 bytes (type 0x0a, the
        // captured [.., 8, 0, 0, station, handle, 4, 0, 0, 1, 0, 0]).
        let mut events = 0;
        for (_, packet) in &out {
            let Some((parsed, _)) = parse_packet(packet) else {
                continue;
            };
            let Some(messages) = netz_messages(&parsed.payload) else {
                continue;
            };
            for message in messages {
                if message.len() == 21 && message[0] == 0x0A && message[4] == 8 {
                    events += 1;
                }
            }
        }
        assert_eq!(events, 21, "one kind-0 event per IDGenerator");

        // 3. The host's answers: one dataset-1 UPDATE + one method
        // RESPONSE per kind-0 event, as the captured host sends to the
        // first joiner. It already holds block 0 of the station-level
        // classes, so those grant block 1; of the others it holds
        // nothing, so cars and game modes are granted block 0.
        let mut answers = Vec::new();
        for (at, index) in indexes.into_iter().enumerate() {
            let handle = (CLASS_ID_GENERATOR << 22) | index;
            let start = match index {
                0x03 | 0x05 | 0x13 | 0x16 | 0x19 | 0x1A | 0x1C => 0x0201u32,
                _ => 0x0101,
            };
            let mut update = vec![0x02];
            update.extend_from_slice(&handle.to_le_bytes());
            update.push(1);
            update.extend_from_slice(&start.to_le_bytes());
            update.extend_from_slice(&0x003F_FFFEu32.to_le_bytes());
            answers.push(update);
            answers.push(grant_response(7 + at as u16, start));
        }
        out.clear();
        fake.on_netz(1000, bundle(&answers), now, &mut out);
        assert!(
            fake.peers[&1000].creates_sent,
            "all answers bring our objects"
        );
        assert_eq!(fake.own_block(0x00C0_0003), 1);

        // 4. Our join-time objects carry the block their classes were granted.
        let handles = creates_in(&out);
        for (class, expected) in [
            (CLASS_LIVE_DO_STATION, 0x04C0_0101u32),
            (CLASS_NET_CHAT_PARTICIPANT, 0x0580_0101),
            (CLASS_PLAYER_SETUP, 0x0640_0101),
            (CLASS_PLAYER_DO_HANDLES, 0x0680_0101),
            (CLASS_PEER_GAME_STATE, 0x0700_0101),
        ] {
            assert!(
                handles.contains(&(class, expected)),
                "class {class} should be created at {expected:#x}: {handles:?}"
            );
        }

        // 5. The owner's setup bundle uses the car and game-mode
        // grants, so the slot refs cannot dangle.
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.peer_state = 5;
            peer.own_setup_sent = false;
        }
        let mut setup_out = Vec::new();
        fake.send_own_setup(1000, now, &mut setup_out);
        let owner = creates_in(&setup_out);
        for (class, expected) in [
            (CLASS_GAME_MODE_UPDATER, 0x0840_0001u32),
            (CLASS_PLAYER_UPDATER, 0x0740_0001),
        ] {
            assert!(
                owner.contains(&(class, expected)),
                "class {class} owner object at {expected:#x}: {owner:?}"
            );
        }

        // 6. The AI (Nemesis truck) updaters the host migrates to this
        // station arrive as creates, and each is an RMC call: a real
        // guest answers it by the new handle's index, and the host's
        // gather resets 4 -> 2 within ~250 ms without them.
        out.clear();
        let ai_updater =
            fake.create_message(1000, (CLASS_NEMESIS_TRUCK_UPDATER << 22) | 0x0103, &[]);
        fake.on_netz(1000, bundle(&[ai_updater]), now, &mut out);
        let mut outcomes = 0;
        for (_, packet) in &out {
            let Some((parsed, _)) = parse_packet(packet) else {
                continue;
            };
            let Some(messages) = netz_messages(&parsed.payload) else {
                continue;
            };
            for message in messages {
                // The handle index is the low byte (the host's are
                // ...0201 to ...0208, answered 1 to 8).
                if message.len() >= 3 && message[0] == 0x08 && u16_at(&message, 1) == Some(0x0003) {
                    outcomes += 1;
                }
            }
        }
        assert_eq!(
            outcomes, 1,
            "the AI updater create is answered by handle index"
        );

        // The host also creates our slot's physics updater as a call.
        out.clear();
        let physics = fake.create_message(1000, (CLASS_PHYSICS_OBJECT_UPDATER << 22) | 0x0104, &[]);
        fake.on_netz(1000, bundle(&[physics]), now, &mut out);
        let mut answered = false;
        for (_, packet) in &out {
            let Some((parsed, _)) = parse_packet(packet) else {
                continue;
            };
            let Some(messages) = netz_messages(&parsed.payload) else {
                continue;
            };
            answered |= messages.iter().any(|message| {
                message.len() >= 3 && message[0] == 0x08 && u16_at(message, 1) == Some(0x0004)
            });
        }
        assert!(
            answered,
            "the physics updater create is answered by handle index"
        );
    }

    #[test]
    fn seat_warmer_class0_and_station_match_capture() {
        let host_station = (CLASS_STATION << 22) | 1;
        let guest_station = (CLASS_STATION << 22) | 2;
        let sub3 = FakeStation::cls0_sub3_message(
            28,
            guest_station,
            host_station,
            "prudp:/address=192.168.3.30;port=31200;sid=1",
        );
        assert_eq!(
            sub3,
            crate::prudp::hex("101c0000000300000001000200c0000100c000026d0000006900000001002d0070727564703a2f616464726573733d3139322e3136382e332e33303b706f72743d33313230303b7369643d3100010000010000010000010000000000000000000000000000000000000102003000010000000000000000000001000000000000000001010000000000")
        );
        let sub1 = FakeStation::cls0_sub1_message(27, host_station, guest_station);
        assert_eq!(
            sub1,
            crate::prudp::hex("101b0000000100000001000100c0000200c0000200c0000300000000")
        );
        let host = FakeStation::new_seat_warmer(
            2000,
            "VM1",
            SeatWarmerConfig {
                mode: 0,
                track: 6,
                difficulty: 1,
                grace: Duration::from_millis(4000),
            },
        );
        let mut peer = Peer::new(Instant::now());
        peer.announce_url = "prudp:/address=192.168.3.3;port=9103".into();
        assert_eq!(
            host.station_stream(&peer),
            crate::prudp::hex("01250070727564703a2f616464726573733d3139322e3136382e332e333b706f72743d39313033000100000100000100000100000000000000000000000000000000000001010000010000000000000000000001000000000303a8c0010300")
        );
    }

    #[test]
    fn seat_warmer_host_syncs_a_guest_and_becomes_ready() {
        let host_addr: SocketAddr = "127.0.0.1:9103".parse().unwrap();
        let guest_addr: SocketAddr = "127.0.0.1:9104".parse().unwrap();
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_millis(600),
        };
        let mut host = FakeStation::new_seat_warmer(2000, "Seat", config);
        let mut guest = FakeStation::new(1000, "Guest");
        host.want_guest(
            1000,
            Some(guest_addr),
            "prudp:/address=127.0.0.1;port=4000".into(),
        );
        guest.want_peer(
            2000,
            Some(host_addr),
            "prudp:/address=127.0.0.1;port=4001".into(),
        );

        let mut now = Instant::now();
        let mut host_out: Vec<Out> = host.tick(now);
        let mut guest_out: Vec<Out> = guest.tick(now);
        let mut host_packets: Vec<Vec<u8>> = Vec::new();
        let mut host_sent_setup = false;
        for _ in 0..400 {
            now += Duration::from_millis(200);
            let mut next_host = Vec::new();
            let mut next_guest = Vec::new();
            for (dest, datagram) in host_out.drain(..) {
                assert_eq!(dest, 1000);
                host_packets.push(datagram.clone());
                next_guest.extend(guest.on_datagram(2000, host_addr, &datagram, now));
            }
            for (dest, datagram) in guest_out.drain(..) {
                assert_eq!(dest, 2000);
                next_host.extend(host.on_datagram(1000, guest_addr, &datagram, now));
            }
            next_host.extend(host.tick(now));
            next_guest.extend(guest.tick(now));
            host_out = next_host;
            guest_out = next_guest;
            if host_packets
                .iter()
                .any(|d| crate::raceprotocol::match_info(d).setup == Some((0, 4)))
            {
                host_sent_setup = true;
            }
            if host
                .peers
                .get(&1000)
                .and_then(|p| p.host_synced_at)
                .is_some()
            {
                break;
            }
        }
        assert!(host_sent_setup, "the host published its chosen map");
        let peer = host.peers.get(&1000).expect("guest peer");
        assert!(peer.peer_connected, "guest connected to the host");
        assert!(peer.my_connected, "host connected to the guest");
        assert!(peer.guest_slot_seen, "guest sent its slot");
        assert!(peer.host_synced_at.is_some(), "guest completed lobby sync");
        assert!(!host.peers[&1000].guest_urls.is_empty());
        assert!(!host.seat_warmer_ready());
        // Staying in the lobby for the grace period makes it ready to leave.
        for _ in 0..8 {
            now += Duration::from_millis(200);
            let mut next_host = Vec::new();
            let mut next_guest = Vec::new();
            for (dest, datagram) in host_out.drain(..) {
                assert_eq!(dest, 1000);
                next_guest.extend(guest.on_datagram(2000, host_addr, &datagram, now));
            }
            for (dest, datagram) in guest_out.drain(..) {
                assert_eq!(dest, 2000);
                next_host.extend(host.on_datagram(1000, guest_addr, &datagram, now));
            }
            next_host.extend(host.tick(now));
            next_guest.extend(guest.tick(now));
            host_out = next_host;
            guest_out = next_guest;
        }
        assert!(host.seat_warmer_ready(), "guest stayed long enough");
        let mut leaves = host.leave_seat_warmer(now);
        assert!(!leaves.is_empty());
        let (dest, datagram) = leaves.remove(0);
        assert_eq!(dest, 1000);
        let (parsed, _) = parse_packet(&datagram).expect("disconnect packet");
        assert_eq!(parsed.kind, DISCONNECT);
    }

    struct ProfileAccounts(String);

    impl crate::accounts::Accounts for ProfileAccounts {
        fn by_name(&self, _name: &str) -> Result<Option<crate::accounts::Account>, String> {
            Ok(None)
        }

        fn by_pid(&self, _pid: u32) -> Result<Option<crate::accounts::Account>, String> {
            Ok(None)
        }

        fn drive_profile(&self, track: i16) -> Result<Option<String>, String> {
            Ok((track == 4).then(|| self.0.clone()))
        }
    }

    fn recorded_test_profile() -> String {
        let speed = crate::standin_drive::SpeedProfile {
            samples: 10,
            p25: 18.0,
            p50: 20.0,
            p85: 22.0,
            p95: 24.0,
        };
        let sector =
            |node: u16, x: f32, next: u16, heading: [f32; 2]| crate::standin_drive::DriveSector {
                node,
                origin: [x, 0.0, 0.0],
                center: [x, 0.0, 0.0],
                heading,
                half_width: 8.0,
                successors: vec![next],
                overall: speed.clone(),
                models: std::collections::BTreeMap::from([(
                    "Supercar_01".to_string(),
                    speed.clone(),
                )]),
            };
        serde_json::to_string(&crate::standin_drive::DriveProfile {
            gates: Vec::new(),
            version: crate::standin_drive::PROFILE_VERSION,
            track: 4,
            matches: 1,
            sectors: vec![
                sector(1, 0.0, 2, [1.0, 0.0]),
                sector(2, 100.0, 1, [-1.0, 0.0]),
            ],
        })
        .unwrap()
    }

    #[test]
    fn a_recorded_profile_drives_the_standin_without_host_following() {
        let now = Instant::now();
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.ai_slot = true;
        fake.set_accounts(Some(Arc::new(ProfileAccounts(recorded_test_profile()))));
        fake.want_peer(1000, None, String::new());
        fake.want_peer(1005, None, String::new());
        fake.room_host_pid = Some(1000);
        for pid in [1000, 1005] {
            let peer = fake.peers.get_mut(&pid).expect("peer");
            peer.my_station = (CLASS_STATION << 22) | 2;
            peer.creates_sent = true;
            peer.peer_state = 8;
            peer.clock_base = Some((1000, now));
            peer.my_id = 1;
            peer.peer_sig = [1; 4];
            peer.own_car = if pid == 1000 {
                0x0740_0201
            } else {
                0x0740_0202
            };
        }
        {
            let host = fake.peers.get_mut(&1000).expect("host");
            host.peer_state = 9;
            host.peer_car = 0x0740_0101;
            host.room_seed = 330;
            host.difficulty = Some(0);
            host.track = Some(4);
            host.host_vehicle_segment = Some(b"\x02\x00\x00\x00Supercar_01\0".to_vec());
        }
        let mut out = Vec::new();
        // On the grid: nothing drives until the player's car moves.
        let mut player = [0u8; 23];
        fake.push_follow_sample(now, player);
        fake.send_ai_car_updates(now, &mut out);
        assert!(fake.drive.is_none() && out.is_empty(), "waits for GO");
        player[0..2].copy_from_slice(&f16_bits(5.0).to_le_bytes());
        fake.push_follow_sample(now, player);
        fake.send_ai_car_updates(now, &mut out);
        assert!(
            fake.drive.is_some(),
            "recorded profile selected the closed-loop driver"
        );
        assert!(out.len() >= 2, "sent to both sessions");
        let extract_states = |outs: &[Out]| -> Vec<[u8; 23]> {
            let mut states = Vec::new();
            for (_, datagram) in outs {
                let Some((parsed, _)) = parse_packet(datagram) else {
                    continue;
                };
                let Some(messages) = netz_messages(&parsed.payload) else {
                    continue;
                };
                for message in messages {
                    if message.len() == 29
                        && message[0] == 0x02
                        && message[5] == 1
                        && (u32_at(&message, 1).unwrap_or(0) >> 22) == CLASS_PLAYER_UPDATER
                    {
                        states.push(message[6..].try_into().unwrap());
                    }
                }
            }
            states
        };
        let first = extract_states(&out);
        assert_eq!(first.len(), 2);
        let first_node = u16::from_le_bytes([first[0][21], first[0][22]]);
        assert!(matches!(first_node, 1 | 2), "node {first_node}");
        let motion = u64::from_le_bytes(first[0][6..14].try_into().unwrap());
        assert_ne!(motion & 0x3FFF_FFFF, 0, "the closed-loop car is moving");
        // Half a second later the car has advanced without any host update.
        let later = now + Duration::from_millis(500);
        let mut next = Vec::new();
        fake.send_ai_car_updates(later, &mut next);
        let second = extract_states(&next);
        assert_eq!(second.len(), 2);
        assert_ne!(
            &first[0][..18],
            &second[0][..18],
            "the closed-loop pose advances on the tick fallback"
        );
    }

    #[test]
    fn each_class_is_numbered_from_its_own_granted_range() {
        let mut fake = FakeStation::new(1004, "Stand-in");
        fake.want_peer(1000, None, String::new());
        fake.room_host_pid = Some(1000);
        fake.id_block_votes.insert(1, 8);
        fake.id_block_frozen = true;
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.id_requests.insert(7, CLASS_PLAYER_SETUP);
            peer.id_requests.insert(8, CLASS_PLAYER_UPDATER);
        }
        let mut out = Vec::new();
        // The host holds block 0 of player setups and none of cars.
        for (counter, start) in [(7u16, 0x101u32), (8, 0x001)] {
            let mut message = vec![0x0B];
            message.extend_from_slice(&counter.to_le_bytes());
            message.extend_from_slice(&[1, 0, 6, 0]);
            message.extend_from_slice(&start.to_le_bytes());
            message.extend_from_slice(&(start + 0x100).to_le_bytes());
            fake.on_message(1000, &message, Instant::now(), &mut out);
        }
        assert_eq!(fake.handle(3, CLASS_PLAYER_SETUP), 0x0640_0101);
        assert_eq!(fake.handle(3, CLASS_PLAYER_UPDATER), 0x0740_0001);
        assert_eq!(fake.handle(3, CLASS_GAME_MODE_UPDATER), 0x0840_0101);
        let restored = FakeStation::restore(&fake.save(Instant::now())).expect("restores");
        assert_eq!(restored.handle(3, CLASS_PLAYER_UPDATER), 0x0740_0001);
    }
}
