//! Looks at the traffic the race tunnel carries: counts what happens in races
//! and notes what no game was seen to send. It only watches; nothing is dropped
//! or changed. The format is in `docs/race-protocol.md`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::classes::{
    CAR_STATE_RESET, CAR_STATE_WRECKED, EVENT_CAR_STATE, EVENT_POWER_PLAY, EVENT_TAKEDOWN,
};
use crate::prudp;

/// A message is sent to each other player, and again until acknowledged.
const REPEATS: Duration = Duration::from_secs(5);
/// Messages remembered at once, so that a flood cannot use up memory.
const REMEMBERED: usize = 4096;

/// Datagrams of another kind that the games also send here, undecoded.
const PROBE: ([u8; 2], usize) = ([0x51, 0x51], 24);
const PORTS: [u8; 2] = [0x11, 0x11];

/// The steering values a car update was seen to hold.
const STEERING: [u8; 15] = [
    0, 18, 36, 54, 73, 91, 109, 127, 145, 163, 181, 200, 218, 236, 254,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anomaly {
    Packet,
    Bundle,
    EventLength,
    CarNumber,
    Steering,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    PowerPlay { car: u32 },
    Wreck { car: u32 },
    Takedown { by: u32, car: u32 },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Findings {
    pub anomalies: Vec<Anomaly>,
    pub events: Vec<Event>,
}

/// What a race datagram says about the match itself: the host's mode, track and
/// difficulty choice, the room state's stamp, and a player's car. Only the
/// first of each is taken.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MatchInfo {
    /// `(mode, track)`, from the host's nine-byte setup message.
    pub setup: Option<(u8, u8)>,
    /// The AI difficulty from the same message: 0 easy, 1 medium, 2 hard.
    pub difficulty: Option<u8>,
    /// The room state's stamp, the seed of the AI drivers' pick.
    pub stamp: Option<u32>,
    /// The first `(Musclecar|Supercar|Truck|Unique)_...` string in a player
    /// message.
    pub car: Option<String>,
}

/// One car update, as the replay viewer needs it: which car, where it was and
/// what it was doing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarSample {
    pub object: u32,
    pub position: [f32; 3],
    /// Metres a second, in the same frame as the position: the first three of
    /// the six 10-bit floats packed into the u64 at state bytes 6-13 (verified
    /// against the game's memory, `docs/race-protocol.md`). Each has a 5-bit
    /// mantissa, so it is only good to about 3%.
    pub velocity: [f32; 3],
    pub clock: u16,
    pub steering: u8,
    pub place: u8,
    /// The last byte of the car state, still not understood; maybe the cell.
    pub extra: u8,
}

/// Reads every car update out of one datagram. It never fails.
pub fn car_samples(datagram: &[u8]) -> Vec<CarSample> {
    let mut out = Vec::new();
    let mut rest = datagram;
    while let Some((packet, after)) = split_packet(rest) {
        rest = after;
        if let Some(payload) = packet {
            bundle_cars(payload, &mut out);
        }
    }
    out
}

/// One player-slot message (`cATVNetDOPlayerDOHandles`, class 26) that names
/// its car.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// The slot's own handle, as the room state lists it.
    pub slot: u32,
    /// The car updater's handle (class 29), the object of the car updates.
    pub car: u32,
    /// The slot's player byte: set only by the machine whose own player
    /// drives that car; the other machine relays the same slot with it clear,
    /// and an AI car's slot has it clear everywhere. Verified 2026-12-08 in
    /// every local recording with the message (155 to 162): each set flag came
    /// from the machine sending that car's updates, beside the player's name.
    pub local: bool,
    /// The last byte: 1 for a player's car and 0 for an AI car, in every copy,
    /// relayed or not (verified 2026-12-08 in matches 7, 12, 13 and 16).
    pub human: bool,
}

/// Every player-slot message in one datagram that names a car.
///
/// Layout (41 bytes): `02 <slot handle u32> 01 <game mode handle u32>
/// <player byte> <name, NUL-terminated> ... <car handle u32> <human byte>`, the
/// car handle at offset 36. In the lobby the same message has no car handle
/// (zero).
pub fn player_slots(datagram: &[u8]) -> Vec<Slot> {
    let mut out = Vec::new();
    each_message(datagram, |message| {
        if message.len() != 41 || message[0] != 0x02 || message[5] != 0x01 {
            return;
        }
        // Class 26 (PlayerDOHandles) is the slot, class 29 (PlayerUpdater)
        // the car updater.
        let (slot, car) = (u32_at(message, 1), u32_at(message, 36));
        if slot >> 22 == crate::classes::CLASS_PLAYER_DO_HANDLES
            && car >> 22 == crate::classes::CLASS_PLAYER_UPDATER
            && message[10] <= 1
            && message[40] <= 1
        {
            out.push(Slot {
                slot,
                car,
                local: message[10] == 1,
                human: message[40] == 1,
            });
        }
    });
    out
}

/// The host's room state (`cATVNetDORoomState`, class 27, one per lobby).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomState {
    /// The seed of the AI drivers' pick: the host's clock in milliseconds
    /// since the lobby opened, restamped when the lobby opens, when a race
    /// starts, at the finish and when the players return to the lobby
    /// (`docs/game-internals.md`, AI drivers).
    pub stamp: u32,
    /// The eight player slots' handles, in the game's car-number order
    /// (players first, then the AI); all zero in the lobby before the first
    /// race.
    pub slots: [u32; 8],
}

/// The room state in one datagram, if any: the 103-byte update
/// `02 <handle u32> 01 <stamp u32> <u32> <8 slot handles> <8 truck handles>
/// ...`, or the 124-byte message that creates it, which carries the stamp at
/// offset 27 and no slots. Verified 2026-12-08 in matches 7 to 17.
pub fn room_states(datagram: &[u8]) -> Vec<RoomState> {
    let mut out = Vec::new();
    each_message(datagram, |message| {
        if let Some(state) = room_state(message) {
            out.push(state);
        }
    });
    out
}

fn room_state(message: &[u8]) -> Option<RoomState> {
    if message.len() == 103 && message[0] == 0x02 && message[5] == 0x01 {
        if u32_at(message, 1) >> 22 != crate::classes::CLASS_ROOM_STATE {
            return None;
        }
        let mut slots = [0; 8];
        for (n, slot) in slots.iter_mut().enumerate() {
            *slot = u32_at(message, 14 + 4 * n);
        }
        return Some(RoomState {
            stamp: u32_at(message, 6),
            slots,
        });
    }
    // `10 <counter u32> 02 00 00 00 <handle u32> 01 00 c0 00 02 66 00 00 00 62
    // 00 00 00 01 <stamp u32> ...`
    if message.len() == 124
        && message[0] == 0x10
        && message[5..9] == [0x02, 0x00, 0x00, 0x00]
        && u32_at(message, 9) >> 22 == crate::classes::CLASS_ROOM_STATE
        && message[13..18] == [0x01, 0x00, 0xc0, 0x00, 0x02]
        && message[26] == 0x01
    {
        return Some(RoomState {
            stamp: u32_at(message, 27),
            slots: [0; 8],
        });
    }
    None
}

fn u32_at(message: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([
        message[at],
        message[at + 1],
        message[at + 2],
        message[at + 3],
    ])
}

/// Calls `f` with every message of every well-formed bundle in a datagram.
fn each_message(datagram: &[u8], mut f: impl FnMut(&[u8])) {
    let mut rest = datagram;
    while let Some((packet, after)) = split_packet(rest) {
        rest = after;
        let Some(payload) = packet else {
            continue;
        };
        let mut data = payload;
        let Some(size) = number(&mut data) else {
            continue;
        };
        if size as usize + 5 != payload.len() || take(&mut data, 1) != Some(&[0x0f]) {
            continue;
        }
        while let Some(length) = number(&mut data).filter(|&length| length != 0) {
            let Some(message) = take(&mut data, length as usize) else {
                break;
            };
            f(message);
        }
    }
}

fn bundle_cars(payload: &[u8], out: &mut Vec<CarSample>) {
    let mut data = payload;
    let Some(size) = number(&mut data) else {
        return;
    };
    if size as usize + 5 != payload.len() || take(&mut data, 1) != Some(&[0x0f]) {
        return;
    }
    loop {
        let message = match number(&mut data) {
            Some(0) | None => return,
            Some(length) => match take(&mut data, length as usize) {
                Some(message) => message,
                None => return,
            },
        };
        // A 29-byte car update: type 0x02, object ID, 0x01, then the state.
        if message.len() != 29 || message[0] != 0x02 || message[5] != 0x01 {
            continue;
        }
        let object = u32::from_le_bytes([message[1], message[2], message[3], message[4]]);
        let position = [
            half_to_f32(u16::from_le_bytes([message[6], message[7]])),
            half_to_f32(u16::from_le_bytes([message[8], message[9]])),
            half_to_f32(u16::from_le_bytes([message[10], message[11]])),
        ];
        let motion = u64::from_le_bytes(message[12..20].try_into().unwrap_or([0; 8]));
        let velocity = [0, 1, 2].map(|i| tiny_float((motion >> (10 * i)) as u16 & 0x3ff));
        out.push(CarSample {
            object,
            position,
            velocity,
            clock: u16::from_le_bytes([message[24], message[25]]),
            steering: message[26],
            place: message[27],
            extra: message[28],
        });
    }
}

/// The game's 10-bit float from the car state's motion field: sign, four
/// exponent bits (bias 7) and five mantissa bits; exponent 15 with mantissa 30
/// is infinity, 31 not a number.
pub(crate) fn tiny_float(bits: u16) -> f32 {
    let mantissa = f32::from(bits & 0x1f);
    let exponent = i32::from((bits >> 5) & 0xf);
    let sign = if bits & 0x200 != 0 { -1.0 } else { 1.0 };
    match (exponent, bits & 0x1f) {
        (15, 30) => sign * f32::INFINITY,
        (15, 31) => f32::NAN,
        (0, _) => sign * mantissa / 32.0 * 2f32.powi(-6),
        _ => sign * (1.0 + mantissa / 32.0) * 2f32.powi(exponent - 7),
    }
}

/// A half-precision float from the car state, as a normal `f32`.
pub(crate) fn half_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = u32::from(bits & 0x03ff);
    match exponent {
        0 if fraction == 0 => f32::from_bits(sign),
        0 => {
            // A subnormal: shift the fraction up and lower the exponent.
            let mut fraction = fraction;
            let mut exponent = -14;
            while fraction & 0x400 == 0 {
                fraction <<= 1;
                exponent -= 1;
            }
            f32::from_bits(sign | (((exponent + 127) as u32) << 23) | ((fraction & 0x3ff) << 13))
        }
        31 => f32::from_bits(sign | 0x7f80_0000 | (fraction << 13)),
        _ => f32::from_bits(sign | (((exponent - 15 + 127) as u32) << 23) | (fraction << 13)),
    }
}

/// Reads the setup and car messages out of one datagram. It never fails: an
/// unreadable datagram simply has nothing to report.
pub fn match_info(datagram: &[u8]) -> MatchInfo {
    let mut info = MatchInfo::default();
    let mut rest = datagram;
    while let Some((packet, after)) = split_packet(rest) {
        rest = after;
        if let Some(payload) = packet {
            bundle_info(payload, &mut info);
            if info.setup.is_some() && info.car.is_some() && info.stamp.is_some() {
                break;
            }
        }
    }
    info
}

fn bundle_info(payload: &[u8], info: &mut MatchInfo) {
    let mut data = payload;
    let Some(size) = number(&mut data) else {
        return;
    };
    if size as usize + 5 != payload.len() || take(&mut data, 1) != Some(&[0x0f]) {
        return;
    }
    loop {
        let message = match number(&mut data) {
            Some(0) | None => return,
            Some(length) => match take(&mut data, length as usize) {
                Some(message) => message,
                None => return,
            },
        };
        message_info(message, info);
    }
}

fn message_info(message: &[u8], info: &mut MatchInfo) {
    // `02 05 00 00 06 01 <b6> <mode> <track>`. The seventh byte's high nibble
    // is the AI difficulty: 0 easy, 1 medium, 2 hard (verified 2026-12-08 in
    // match 16, the host stepping through all three in the lobby). Its low bit
    // was 1 in every message of that lobby and of matches 82 and 86, 0 in most
    // older captures; its meaning is not known. `00`, `01`, `10`, `11`, `20`
    // and `21` are all verified, with the mode and track in the same place.
    if info.setup.is_none()
        && message.len() == 9
        && message.starts_with(&[0x02, 0x05, 0x00, 0x00, 0x06, 0x01])
        && matches!(message[6], 0x00 | 0x01 | 0x10 | 0x11 | 0x20 | 0x21)
    {
        info.setup = Some((message[7], message[8]));
        info.difficulty = Some(message[6] >> 4);
    }
    // The same object's state sent reliably, as the host does to a player who
    // joins (about a second after the join; verified in matches 155, 160, 162
    // and 169 to 171, and absent where both were in the lobby at the launch):
    // `10 <counter u32> 02 00 00 00 05 00 00 06 01 00 c0 00 02 08 00 00 00
    // 04 00 00 00 01 <b6> <mode> <track>`. The seventh byte of the short form
    // is `<b6>` here too, seen as `11` and `21`.
    // Without it, a lobby whose guest joined after the host opened it (the
    // launch comes at once then) recorded no track: the host had no one to
    // send a change to before the join.
    const RELIABLE: [u8; 21] = [
        0x02, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x06, 0x01, 0x00, 0xc0, 0x00, 0x02, 0x08, 0x00,
        0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
    ];
    if info.setup.is_none()
        && message.len() == 30
        && message[0] == 0x10
        && message[5..26] == RELIABLE
        && message[26] == 0x01
    {
        info.setup = Some((message[28], message[29]));
        info.difficulty = Some(message[27] >> 4).filter(|&difficulty| difficulty <= 2);
    }
    if let Some(state) = room_state(message) {
        info.stamp = Some(state.stamp);
    }
    if info.car.is_none() {
        info.car = car_name(message);
    }
}

/// Every car model carried by class-25 dataset-2 messages in one datagram.
/// The recording knows which sender (machine) sent it, so the model belongs to
/// that machine's own player car; AI cars have no player-setup message and
/// take their model from the game's driver pick instead.
pub fn car_models(datagram: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = datagram;
    while let Some((packet, after)) = split_packet(rest) {
        rest = after;
        if let Some(payload) = packet {
            bundle_models(payload, &mut out);
        }
    }
    out
}

fn bundle_models(payload: &[u8], out: &mut Vec<String>) {
    let mut data = payload;
    let Some(size) = number(&mut data) else {
        return;
    };
    if size as usize + 5 != payload.len() || take(&mut data, 1) != Some(&[0x0f]) {
        return;
    }
    loop {
        let message = match number(&mut data) {
            Some(0) | None => return,
            Some(length) => match take(&mut data, length as usize) {
                Some(message) => message,
                None => return,
            },
        };
        if message.len() >= 6
            && message[0] == 0x02
            && u32_at(message, 1) >> 22 == crate::classes::CLASS_PLAYER_SETUP
            && message[5] == 2
        {
            if let Some(name) = car_name(&message[6..]) {
                out.push(name);
            }
        }
    }
}

/// The first car model ID in a message, as a player-data message carries it.
fn car_name(message: &[u8]) -> Option<String> {
    const PREFIXES: [&[u8]; 4] = [b"Musclecar_", b"Supercar_", b"Truck_", b"Unique_"];
    for prefix in PREFIXES {
        let Some(at) = message
            .windows(prefix.len())
            .position(|window| window == prefix)
        else {
            continue;
        };
        let rest = &message[at..];
        let end = rest
            .iter()
            .position(|&byte| !(byte.is_ascii_alphanumeric() || byte == b'_'))
            .unwrap_or(rest.len())
            .min(64);
        if end > prefix.len() {
            return Some(String::from_utf8_lossy(&rest[..end]).into_owned());
        }
    }
    None
}

/// One event in a race, with the game's car numbers (0-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaceEvent {
    /// `id` names the power play, the same in every race on its track;
    /// `stage` tells apart what firing it again does.
    PowerPlay {
        car: u8,
        id: u32,
        stage: u32,
    },
    Wreck {
        car: u8,
    },
    Reset {
        car: u8,
    },
    Takedown {
        by: u8,
        car: u8,
    },
}

/// Every event in one datagram, with a key for removing repeated copies.
/// It never fails.
pub fn race_events(datagram: &[u8]) -> Vec<(RaceEvent, Vec<u8>)> {
    let mut out = Vec::new();
    let mut rest = datagram;
    while let Some((packet, after)) = split_packet(rest) {
        rest = after;
        if let Some(payload) = packet {
            bundle_events(payload, &mut out);
        }
    }
    out
}

fn bundle_events(payload: &[u8], out: &mut Vec<(RaceEvent, Vec<u8>)>) {
    let mut data = payload;
    let Some(size) = number(&mut data) else {
        return;
    };
    if size as usize + 5 != payload.len() || take(&mut data, 1) != Some(&[0x0f]) {
        return;
    }
    loop {
        let message = match number(&mut data) {
            Some(0) | None => return,
            Some(length) => match take(&mut data, length as usize) {
                Some(message) => message,
                None => return,
            },
        };
        event_message(message, out);
    }
}

fn event_message(message: &[u8], out: &mut Vec<(RaceEvent, Vec<u8>)>) {
    if message.len() < 20 || message[0] != 0x0a {
        return;
    }
    let (header, body) = message.split_at(20);
    if usize::from(u16::from_le_bytes([header[18], header[19]])) != body.len() {
        return;
    }
    let word = |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
    let event = match (header[17], body.len()) {
        (EVENT_POWER_PLAY, 20) => {
            let car = word(12);
            if car > 7 {
                return;
            }
            RaceEvent::PowerPlay {
                car: car as u8,
                id: word(0),
                stage: word(8),
            }
        }
        (EVENT_CAR_STATE, 12) => {
            let car = word(0);
            if car > 7 {
                return;
            }
            match word(4) {
                CAR_STATE_WRECKED => RaceEvent::Wreck { car: car as u8 },
                CAR_STATE_RESET => RaceEvent::Reset { car: car as u8 },
                _ => return,
            }
        }
        (EVENT_TAKEDOWN, 16) => {
            if body[0] > 7 || body[1] > 7 {
                return;
            }
            RaceEvent::Takedown {
                by: body[0],
                car: body[1],
            }
        }
        _ => return,
    };
    let mut key = vec![header[17]];
    key.extend_from_slice(body);
    out.push((event, key));
}

#[derive(Default)]
pub struct Inspector {
    /// By sender and event message, when it was last counted.
    seen: HashMap<(u32, Vec<u8>), Instant>,
}

impl Inspector {
    /// What there is to say about a datagram that `sender` sent.
    pub fn inspect(&mut self, sender: u32, datagram: &[u8], now: Instant) -> Findings {
        let mut found = Findings::default();
        if datagram.starts_with(&PROBE.0) && datagram.len() == PROBE.1 {
            return found;
        }
        let mut rest = datagram;
        while !rest.is_empty() {
            let Some((packet, after)) = split_packet(rest) else {
                found.anomalies.push(Anomaly::Packet);
                break;
            };
            rest = after;
            if let Some(payload) = packet {
                self.bundle(sender, payload, now, &mut found);
            }
        }
        found
    }

    /// `size, 0x0f, (length, message)..., 0, one more byte`. Anything whose size
    /// does not say that it is one is left alone.
    fn bundle(&mut self, sender: u32, payload: &[u8], now: Instant, found: &mut Findings) {
        let mut data = payload;
        let size = number(&mut data);
        if size.map(|size| size as usize + 5) != Some(payload.len())
            || take(&mut data, 1) != Some(&[0x0f])
        {
            return;
        }
        loop {
            let message = match number(&mut data) {
                Some(0) => return,
                Some(length) => take(&mut data, length as usize),
                None => None,
            };
            let Some(message) = message else {
                found.anomalies.push(Anomaly::Bundle);
                return;
            };
            self.message(sender, message, now, found);
        }
    }

    fn message(&mut self, sender: u32, message: &[u8], now: Instant, found: &mut Findings) {
        // A car update.
        if message.len() == 29 && message[0] == 0x02 && message[5] == 0x01 {
            if !STEERING.contains(&message[26]) {
                found.anomalies.push(Anomaly::Steering);
            }
            return;
        }
        // An event: 20 bytes of header, then the body it gives the length of.
        if message.len() < 20 || message[0] != 0x0a {
            return;
        }
        let (header, body) = message.split_at(20);
        if usize::from(u16::from_le_bytes([header[18], header[19]])) != body.len() {
            found.anomalies.push(Anomaly::EventLength);
            return;
        }
        let word =
            |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
        let (cars, event) = match (header[17], body.len()) {
            (EVENT_POWER_PLAY, 20) => ([word(12); 2], Some(Event::PowerPlay { car: word(12) })),
            (EVENT_CAR_STATE, 12) => (
                [word(0); 2],
                (word(4) == CAR_STATE_WRECKED).then(|| Event::Wreck { car: word(0) }),
            ),
            (EVENT_TAKEDOWN, 16) => {
                let (by, car) = (u32::from(body[0]), u32::from(body[1]));
                ([by, car], Some(Event::Takedown { by, car }))
            }
            _ => return,
        };
        if cars.iter().any(|&car| car > 7) {
            found.anomalies.push(Anomaly::CarNumber);
            return;
        }
        let Some(event) = event else {
            return;
        };
        // The header differs from copy to copy, so it is not compared.
        let mut key = vec![header[17]];
        key.extend_from_slice(body);
        if self.seen.len() >= REMEMBERED {
            self.seen.retain(|_, at| now.duration_since(*at) < REPEATS);
            if self.seen.len() >= REMEMBERED {
                return;
            }
        }
        let before = self.seen.insert((sender, key), now);
        if before.is_none_or(|before| now.duration_since(before) >= REPEATS) {
            found.events.push(event);
        }
    }
}

fn take<'a>(data: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (head, tail) = data.split_at_checked(length)?;
    *data = tail;
    Some(head)
}

fn number(data: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take(data, 4)?.try_into().ok()?))
}

/// The first packet's payload, if it is data that is whole, and what follows.
/// `None` if the datagram does not start with a packet.
fn split_packet(data: &[u8]) -> Option<(Option<&[u8]>, &[u8])> {
    let mut rest = data;
    let header = take(&mut rest, 10)?;
    if header[..2] != PORTS {
        return None;
    }
    let (kind, flags) = (header[2] & 0x7, header[2] >> 3);
    let mut fragment = 0;
    if kind == prudp::TYPE_SYN || kind == prudp::TYPE_CONNECT {
        take(&mut rest, 4)?;
    } else if kind == prudp::TYPE_DATA {
        fragment = take(&mut rest, 1)?[0];
    }
    let size = if flags & 0x8 != 0 {
        usize::from(u16::from_le_bytes(take(&mut rest, 2)?.try_into().ok()?))
    } else {
        rest.len().checked_sub(1)?
    };
    let payload = take(&mut rest, size)?;
    let length = data.len() - rest.len();
    let checksum = take(&mut rest, 1)?[0];
    // Unlike the server's traffic, keyed with nothing.
    if prudp::checksum_with(0, &data[..length]) != checksum {
        return None;
    }
    let whole = kind == prudp::TYPE_DATA && flags & prudp::FLAG_ACK == 0 && fragment == 0;
    Some((whole.then_some(payload), rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    /// The host's room state in match 12 (2026-12-08): created as the lobby
    /// opened (stamp 331), and updated at the race's start (77204, with the
    /// slots and trucks listed).
    #[test]
    fn reads_the_room_states_stamp_and_slots() {
        let created = unhex("105c000000020000000700c0060100c000026600000062000000014b0100000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000efbeadde000000000000000000000000014b01000000000000");
        let started = unhex("020700c00601942d01000000000001008006010180060200800603008006040080060500800606008006070080060101c0070201c0070301c0070401c0070501c0070601c0070701c0070801c00708000000010180070000000000000000070c1a010000000000");
        assert_eq!(
            room_states(&packet(&bundle(&[&created]))),
            [RoomState {
                stamp: 331,
                slots: [0; 8]
            }]
        );
        assert_eq!(
            room_states(&packet(&bundle(&[&started]))),
            [RoomState {
                stamp: 77_204,
                slots: [
                    0x0680_0001,
                    0x0680_0101,
                    0x0680_0002,
                    0x0680_0003,
                    0x0680_0004,
                    0x0680_0005,
                    0x0680_0006,
                    0x0680_0007
                ]
            }]
        );
        assert_eq!(match_info(&packet(&bundle(&[&created]))).stamp, Some(331));
    }

    /// The host stepping through the difficulties in match 16's lobby:
    /// hard, easy, medium, all on Downtown.
    #[test]
    fn reads_the_difficulty_from_the_event() {
        for (b6, difficulty) in [(0x21, 2), (0x01, 0), (0x11, 1), (0x20, 2), (0x00, 0)] {
            let message = [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, b6, 0, 4];
            let info = match_info(&packet(&bundle(&[&message])));
            assert_eq!(info.setup, Some((0, 4)));
            assert_eq!(info.difficulty, Some(difficulty), "{b6:#04x}");
        }
    }

    /// An unreliable data packet made up here, shaped like the games'.
    fn packet(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![
            0x11,
            0x11,
            prudp::TYPE_DATA | (0x8 << 3),
            1,
            0,
            0,
            0,
            0,
            1,
            0,
            0,
        ];
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(payload);
        out.push(prudp::checksum_with(0, &out));
        out
    }

    fn bundle(messages: &[&[u8]]) -> Vec<u8> {
        let mut list = Vec::new();
        for message in messages {
            list.extend_from_slice(&(message.len() as u32).to_le_bytes());
            list.extend_from_slice(message);
        }
        list.extend_from_slice(&0u32.to_le_bytes());
        let mut out = (list.len() as u32 + 1).to_le_bytes().to_vec();
        out.push(0x0f);
        out.extend(list);
        out.push(0);
        out
    }

    fn event(kind: u8, words: &[u32]) -> Vec<u8> {
        let mut out = vec![0; 20];
        out[0] = 0x0a;
        out[17] = kind;
        out[18] = 4 * words.len() as u8;
        out.extend(words.iter().flat_map(|word| word.to_le_bytes()));
        out
    }

    fn car(steering: u8) -> Vec<u8> {
        let mut out = vec![0; 29];
        (out[0], out[5], out[26]) = (0x02, 0x01, steering);
        out
    }

    fn inspect(datagram: &[u8]) -> Findings {
        Inspector::default().inspect(1, datagram, Instant::now())
    }

    #[test]
    fn counts_each_event_once() {
        let wreck = event(EVENT_CAR_STATE, &[4, CAR_STATE_WRECKED, 100]);
        let back = event(EVENT_CAR_STATE, &[4, CAR_STATE_RESET, 200]);
        let play = event(EVENT_POWER_PLAY, &[7, 0, 0, 2, 300]);
        let takedown = event(EVENT_TAKEDOWN, &[0x0000_0402, 7, 0, 0]);
        let mut datagram = packet(&bundle(&[&wreck, &back, &car(127)]));
        datagram.extend(packet(&bundle(&[&play, &takedown])));
        let mut inspector = Inspector::default();
        let now = Instant::now();
        let found = inspector.inspect(1, &datagram, now);
        assert_eq!(found.anomalies, []);
        assert_eq!(
            found.events,
            [
                Event::Wreck { car: 4 },
                Event::PowerPlay { car: 2 },
                Event::Takedown { by: 2, car: 4 },
            ]
        );
        assert_eq!(inspector.inspect(1, &datagram, now).events, []);
        assert_eq!(
            inspector.inspect(1, &datagram, now + REPEATS).events.len(),
            3
        );
    }

    #[test]
    fn reads_the_hosts_setup_and_a_car() {
        let setup = [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x20, 4, 6];
        let car = b"..\0Musclecar_01\0..";
        let datagram = packet(&bundle(&[&setup, car]));
        let info = match_info(&datagram);
        assert_eq!(info.setup, Some((4, 6)));
        assert_eq!(info.car.as_deref(), Some("Musclecar_01"));

        let car = b"Supercar_04\0extra";
        assert_eq!(
            match_info(&packet(&bundle(&[car]))).car.as_deref(),
            Some("Supercar_04")
        );
        assert_eq!(match_info(b"not a packet"), MatchInfo::default());
    }

    #[test]
    fn reads_the_setup_the_host_sends_a_player_who_joins() {
        // Real messages: match 155 (the host's first to the guest, Downtown
        // Central), 160 (Airport Terminal) and 162 (another host, `11` form).
        let joins: [([u8; 30], (u8, u8)); 3] = [
            (
                [
                    0x10, 0x41, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x06,
                    0x01, 0x00, 0xc0, 0x00, 0x02, 0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
                    0x01, 0x21, 0x00, 0x04,
                ],
                (0, 4),
            ),
            (
                [
                    0x10, 0x73, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x06,
                    0x01, 0x00, 0xc0, 0x00, 0x02, 0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
                    0x01, 0x21, 0x00, 0x00,
                ],
                (0, 0),
            ),
            (
                [
                    0x10, 0x59, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x06,
                    0x01, 0x00, 0xc0, 0x00, 0x02, 0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
                    0x01, 0x11, 0x00, 0x04,
                ],
                (0, 4),
            ),
        ];
        for (message, setup) in joins {
            assert_eq!(match_info(&packet(&bundle(&[&message]))).setup, Some(setup));
        }
        // Another reliable message of the same length is not a setup.
        let mut other = joins[0].0;
        other[9] = 0x09;
        assert_eq!(match_info(&packet(&bundle(&[&other]))).setup, None);
    }

    #[test]
    fn reads_every_observed_form_of_the_setup_message() {
        // The ninth bytes are real: match 82 and 86 carry the `01` form, and the
        // older captures carry `00`; all say Downtown Central (mode 0, track 4).
        for setup in [
            [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x00, 0x00, 0x04],
            [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x01, 0x00, 0x04],
            [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x20, 0x00, 0x04],
            [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x21, 0x00, 0x04],
        ] {
            assert_eq!(
                match_info(&packet(&bundle(&[&setup]))).setup,
                Some((0, 4)),
                "setup {}",
                crate::hex(&setup)
            );
        }
        // A mode and a track the game never sends stay readable; the caller
        // validates them.
        let pontiac = [0x02, 0x05, 0x00, 0x00, 0x06, 0x01, 0x01, 0x07, 0x0e];
        assert_eq!(
            match_info(&packet(&bundle(&[&pontiac]))).setup,
            Some((7, 14))
        );
    }

    #[test]
    fn reads_car_models_from_class25_dataset_two() {
        let mut car = vec![0x02];
        car.extend_from_slice(&((crate::classes::CLASS_PLAYER_SETUP << 22) | 0x101).to_le_bytes());
        car.push(2);
        car.extend_from_slice(&[2, 0, 0, 0]);
        car.extend_from_slice(b"Supercar_04\0");
        car.resize(car.len() + 16, 0);
        let datagram = packet(&bundle(&[&car]));
        assert_eq!(car_models(&datagram), vec!["Supercar_04".to_string()]);
        // Dataset 1 (player data) can contain a model string but is not the
        // vehicle assignment; older captures have none in it anyway.
        let mut player = car.clone();
        player[5] = 1;
        assert!(car_models(&packet(&bundle(&[&player]))).is_empty());
    }

    #[test]
    fn reads_car_positions_as_floats() {
        let mut car = vec![0; 29];
        car[0] = 0x02;
        car[1..5].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        car[5] = 0x01;
        car[6..8].copy_from_slice(&0x3c00u16.to_le_bytes()); // 1.0
        car[8..10].copy_from_slice(&0x4000u16.to_le_bytes()); // 2.0
        car[10..12].copy_from_slice(&0xc200u16.to_le_bytes()); // -3.0
                                                               // Velocity 12.5, -3.0 and 0.75 m/s as the game's 10-bit floats.
        let motion: u64 = 338 | 784 << 10 | 208 << 20;
        car[12..20].copy_from_slice(&motion.to_le_bytes());
        car[24..26].copy_from_slice(&0x1234u16.to_le_bytes());
        car[26] = 127;
        car[27] = 4;
        let samples = car_samples(&packet(&bundle(&[&car])));
        assert_eq!(
            samples,
            [CarSample {
                object: 0x1234_5678,
                position: [1.0, 2.0, -3.0],
                velocity: [12.5, -3.0, 0.75],
                clock: 0x1234,
                steering: 127,
                place: 4,
                extra: 0,
            }]
        );
        assert_eq!(car_samples(b"not a packet"), []);
    }

    #[test]
    fn notes_what_no_game_sent() {
        let anomalies = |datagram: &[u8]| inspect(datagram).anomalies;
        let in_bundle = |message: &[u8]| anomalies(&packet(&bundle(&[message])));
        assert_eq!(in_bundle(&car(128)), [Anomaly::Steering]);
        assert_eq!(
            in_bundle(&event(EVENT_CAR_STATE, &[8, CAR_STATE_WRECKED, 0])),
            [Anomaly::CarNumber]
        );
        assert_eq!(
            in_bundle(&event(EVENT_TAKEDOWN, &[0x0900, 0, 0, 0])),
            [Anomaly::CarNumber]
        );
        let mut short = event(EVENT_POWER_PLAY, &[0; 5]);
        short.pop();
        assert_eq!(in_bundle(&short), [Anomaly::EventLength]);

        let mut overrun = bundle(&[&car(127)]);
        overrun[5] = 200;
        assert_eq!(anomalies(&packet(&overrun)), [Anomaly::Bundle]);

        let mut damaged = packet(&bundle(&[]));
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(anomalies(&damaged), [Anomaly::Packet]);
        assert_eq!(anomalies(b"hello"), [Anomaly::Packet]);
    }

    #[test]
    fn leaves_alone_what_it_does_not_know() {
        let mut probe = [0; 24];
        probe[..2].copy_from_slice(&[0x51, 0x51]);
        assert_eq!(inspect(&probe), Findings::default());
        assert_eq!(inspect(&packet(b"something else")), Findings::default());
    }
}
