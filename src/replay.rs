//! Reads a private `.race` file into the frames the public replay viewer sees.
//!
//! The file is written by `racetunnel.rs`. It holds the match's datagrams; this
//! module turns the car updates into positions and never exposes the datagrams,
//! station URLs or addresses themselves.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use crate::raceprotocol::{self, RaceEvent};

const MAGIC: &[u8; 8] = b"SSRACE1\0";
const VERSION: u32 = 1;
/// A sanity limit: a 64 MB file is far more than a real race.
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// A sanity limit for the API: several races' worth of updates.
const MAX_FRAMES: usize = 200_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub time_ms: u32,
    /// The player whose game sent this update.
    pub sender: u32,
    /// The game's object ID for the car.
    pub object: u32,
    pub position: [f32; 3],
    /// Metres a second (`raceprotocol::CarSample::velocity`).
    pub velocity: [f32; 3],
    /// The sender's millisecond clock, 15 bits (the top bit is masked off).
    pub clock: u16,
    pub steering: u8,
    pub place: u8,
    /// The last car-state byte, still not understood.
    pub extra: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub time_ms: u32,
    pub event: raceprotocol::RaceEvent,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Car {
    /// The game's car number, 0-7.
    pub number: u8,
    /// The object ID used in the car updates.
    pub object: u32,
    pub sender: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Replay {
    pub match_id: u32,
    pub players: Vec<u32>,
    /// The cell size used to unwrap the half-float positions; 0 means raw.
    pub cell: f32,
    pub frames: Vec<Frame>,
    pub events: Vec<Event>,
    pub cars: Vec<Car>,
}

/// The game's half-float positions wrap inside a cell. This is the size used
/// until a real race says otherwise; the API lets a caller override it.
pub const DEFAULT_CELL: f32 = 512.0;

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn take_u32(data: &mut &[u8]) -> io::Result<u32> {
    let (head, tail) = data
        .split_at_checked(4)
        .ok_or_else(|| invalid("truncated replay"))?;
    *data = tail;
    Ok(u32::from_le_bytes(head.try_into().unwrap()))
}

fn take_u16(data: &mut &[u8]) -> io::Result<u16> {
    let (head, tail) = data
        .split_at_checked(2)
        .ok_or_else(|| invalid("truncated replay"))?;
    *data = tail;
    Ok(u16::from_le_bytes(head.try_into().unwrap()))
}

/// Reads a replay file. The caller is responsible for keeping the path private;
/// what this returns has no raw packets and no addresses.
pub fn read(path: &Path) -> io::Result<Replay> {
    read_with_cell(path, DEFAULT_CELL)
}

/// The mode and track the race in a replay file was run on, read from the
/// host's own messages: the last valid event before the first car update (a
/// change after that is for the next race). For matches recorded before the
/// tunnel read the event a late guest is sent. None if the file has none.
pub fn setup(path: &Path) -> io::Result<Option<(u8, u8)>> {
    if fs::metadata(path)?.len() > MAX_BYTES {
        return Err(invalid("replay file is too large"));
    }
    let contents = fs::read(path)?;
    let mut data = contents.as_slice();
    if data.len() < MAGIC.len() || &data[..MAGIC.len()] != MAGIC {
        return Err(invalid("not a replay file"));
    }
    data = &data[MAGIC.len()..];
    if take_u32(&mut data)? != VERSION {
        return Err(invalid("unsupported replay version"));
    }
    take_u32(&mut data)?;
    let players = take_u32(&mut data)?.min(64);
    for _ in 0..players {
        take_u32(&mut data)?;
    }
    let mut found = None;
    while data.len() >= 10 {
        take_u32(&mut data)?;
        take_u32(&mut data)?;
        let length = usize::from(take_u16(&mut data)?);
        let (datagram, rest) = data
            .split_at_checked(length)
            .ok_or_else(|| invalid("truncated replay"))?;
        data = rest;
        if !crate::raceprotocol::car_samples(datagram).is_empty() {
            break;
        }
        if let Some(setup) = crate::raceprotocol::match_info(datagram)
            .setup
            .filter(|&setup| crate::racetunnel::valid_setup(setup))
        {
            found = Some(setup);
        }
    }
    Ok(found)
}

/// As `read`, but with a chosen cell size; 0 leaves the half-float positions
/// exactly as the game sent them.
pub fn read_with_cell(path: &Path, cell: f32) -> io::Result<Replay> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_BYTES {
        return Err(invalid("replay file is too large"));
    }
    let contents = fs::read(path)?;
    let mut data = contents.as_slice();
    if data.len() < MAGIC.len() || &data[..MAGIC.len()] != MAGIC {
        return Err(invalid("not a replay file"));
    }
    data = &data[MAGIC.len()..];
    if take_u32(&mut data)? != VERSION {
        return Err(invalid("unsupported replay version"));
    }
    let match_id = take_u32(&mut data)?;
    let player_count = take_u32(&mut data)?.min(64);
    let mut players = Vec::with_capacity(player_count as usize);
    for _ in 0..player_count {
        players.push(take_u32(&mut data)?);
    }

    let mut frames = Vec::new();
    // Retransmissions repeat the same car state; keep only the first copy.
    let mut seen = HashSet::new();
    let mut events = Vec::new();
    let mut event_keys = HashSet::new();
    let mut order: HashMap<u32, Vec<u32>> = HashMap::new();
    // The file records the players in the lobby when the host launched, so a
    // guest who joined later is only known from the car updates themselves.
    let mut senders = players.clone();
    // Per sender, how many of its events named an even and an odd car.
    let mut parity: HashMap<u32, [u32; 2]> = HashMap::new();
    while data.len() >= 10 {
        let time_ms = take_u32(&mut data)?;
        let sender = take_u32(&mut data)?;
        let length = usize::from(take_u16(&mut data)?);
        if data.len() < length {
            return Err(invalid("truncated datagram"));
        }
        let (datagram, tail) = data.split_at(length);
        data = tail;
        for (event, key) in raceprotocol::race_events(datagram) {
            // Only the machine that runs a car sends its power plays, wrecks
            // and resets (verified 2026-12-07 against both senders); takedowns
            // are left out, as they name two cars.
            if let RaceEvent::PowerPlay { car }
            | RaceEvent::Wreck { car }
            | RaceEvent::Reset { car } = event
            {
                parity.entry(sender).or_default()[usize::from(car % 2)] += 1;
            }
            if event_keys.insert(key) {
                events.push(Event { time_ms, event });
            }
        }
        if !senders.contains(&sender) {
            senders.push(sender);
        }
        for sample in raceprotocol::car_samples(datagram) {
            let objects = order.entry(sender).or_default();
            if objects.len() < 4 && !objects.contains(&sample.object) {
                objects.push(sample.object);
            }
            let key = (
                sender,
                sample.object,
                sample.clock,
                sample.position[0].to_bits(),
                sample.position[1].to_bits(),
                sample.position[2].to_bits(),
            );
            if !seen.insert(key) {
                continue;
            }
            frames.push(Frame {
                time_ms,
                sender,
                object: sample.object,
                position: sample.position,
                velocity: sample.velocity,
                clock: sample.clock & 0x7fff,
                steering: sample.steering,
                place: sample.place,
                extra: sample.extra,
            });
            if frames.len() >= MAX_FRAMES {
                unwrap(&mut frames, cell);
                let cars = cars_of(&even_first(&senders, &parity), &order);
                return Ok(Replay {
                    match_id,
                    players,
                    cell,
                    frames,
                    events,
                    cars,
                });
            }
        }
    }
    unwrap(&mut frames, cell);
    let cars = cars_of(&even_first(&senders, &parity), &order);
    Ok(Replay {
        match_id,
        players,
        cell,
        frames,
        events,
        cars,
    })
}

/// The first two senders, the one whose events name even cars first. The
/// header's order (host first) decides only when the events do not.
fn even_first(senders: &[u32], parity: &HashMap<u32, [u32; 2]>) -> Vec<u32> {
    let mut out = senders.to_vec();
    if out.len() >= 2 {
        let votes = |pid: u32| parity.get(&pid).copied().unwrap_or_default();
        let ([a_even, a_odd], [b_even, b_odd]) = (votes(out[0]), votes(out[1]));
        // How strongly the events say the second sender has the even cars.
        if i64::from(b_even) + i64::from(a_odd) > i64::from(a_even) + i64::from(b_odd) {
            out.swap(0, 1);
        }
    }
    out
}

/// Maps the game's car numbers to object IDs. The host's machine sends the
/// even-numbered cars and the guest's the odd ones, in the order they first
/// appear in the car updates.
fn cars_of(players: &[u32], order: &HashMap<u32, Vec<u32>>) -> Vec<Car> {
    let mut cars = Vec::new();
    // Both machines relay each other's cars, so the same object id arrives from
    // both senders. It is one car: the first sender that reported it owns the
    // entry and the number.
    let mut seen = HashSet::new();
    for (index, &pid) in players.iter().take(2).enumerate() {
        let numbers: [u8; 4] = if index == 0 {
            [0, 2, 4, 6]
        } else {
            [1, 3, 5, 7]
        };
        if let Some(objects) = order.get(&pid) {
            for (slot, &object) in objects.iter().take(4).enumerate() {
                if !seen.insert(object) {
                    continue;
                }
                cars.push(Car {
                    number: numbers[slot],
                    object,
                    sender: pid,
                });
            }
        }
    }
    cars
}

/// Removes the cell wrap from each car's half-float positions: a car that
/// jumps by about one cell is moved to the copy nearest its previous position.
fn unwrap(frames: &mut [Frame], cell: f32) {
    if cell <= 0.0 {
        return;
    }
    let mut previous: std::collections::HashMap<(u32, u32), [f32; 3]> =
        std::collections::HashMap::new();
    for frame in frames {
        let key = (frame.sender, frame.object);
        if let Some(previous) = previous.get(&key).copied() {
            for (axis, previous) in frame.position.iter_mut().zip(previous) {
                let turns = ((previous - *axis) / cell).round();
                *axis += turns * cell;
            }
        }
        previous.insert(key, frame.position);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![
            0x11,
            0x11,
            crate::prudp::TYPE_DATA | (0x8 << 3),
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
        out.push(crate::prudp::checksum_with(0, &out));
        out
    }

    fn car_datagram() -> Vec<u8> {
        car_datagram_of(7)
    }

    fn car_datagram_of(object: u32) -> Vec<u8> {
        let mut car = vec![0; 29];
        car[0] = 0x02;
        car[1..5].copy_from_slice(&object.to_le_bytes());
        car[5] = 0x01;
        car[6..8].copy_from_slice(&0x3c00u16.to_le_bytes()); // 1.0
        car[8..10].copy_from_slice(&0x4000u16.to_le_bytes()); // 2.0
        car[10..12].copy_from_slice(&0x4200u16.to_le_bytes()); // 3.0
        car[24..26].copy_from_slice(&9u16.to_le_bytes());
        car[26] = 127;
        car[27] = 2;
        let mut list = Vec::new();
        list.extend_from_slice(&(car.len() as u32).to_le_bytes());
        list.extend_from_slice(&car);
        list.extend_from_slice(&0u32.to_le_bytes());
        let mut payload = (list.len() as u32 + 1).to_le_bytes().to_vec();
        payload.push(0x0f);
        payload.extend(list);
        payload.push(0);
        packet(&payload)
    }

    #[test]
    fn unwraps_a_cell_jump() {
        let mut frames = [
            Frame {
                time_ms: 0,
                sender: 1,
                object: 7,
                position: [500.0, 0.0, 0.0],
                velocity: [0.0; 3],
                clock: 0,
                steering: 127,
                place: 1,
                extra: 0,
            },
            Frame {
                time_ms: 250,
                sender: 1,
                object: 7,
                position: [-500.0, 0.0, 0.0],
                velocity: [0.0; 3],
                clock: 250,
                steering: 127,
                place: 1,
                extra: 1,
            },
        ];
        unwrap(&mut frames, 1024.0);
        assert_eq!(frames[1].position[0], 524.0);
    }

    #[test]
    fn reads_a_car_frame_without_the_datagram() {
        let datagram = car_datagram();
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&VERSION.to_le_bytes());
        file.extend_from_slice(&7u32.to_le_bytes());
        file.extend_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(&1000u32.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&1000u32.to_le_bytes());
        file.extend_from_slice(&(datagram.len() as u16).to_le_bytes());
        file.extend_from_slice(&datagram);
        let path = std::env::temp_dir().join(format!("ssr-replay-read-{}", std::process::id()));
        fs::write(&path, &file).unwrap();
        let replay = read(&path).unwrap();
        assert_eq!(replay.match_id, 7);
        assert_eq!(replay.players, [1000]);
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.frames[0].object, 7);
        assert_eq!(replay.frames[0].position, [1.0, 2.0, 3.0]);
        assert_eq!(replay.frames[0].place, 2);
        fs::remove_file(&path).ok();
    }

    #[test]
    fn numbers_a_guest_that_joined_after_the_header() {
        let host = car_datagram_of(7);
        let guest = car_datagram_of(9);
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&VERSION.to_le_bytes());
        file.extend_from_slice(&7u32.to_le_bytes());
        // The header only knows the host: the guest joined the lobby afterwards.
        file.extend_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(&1000u32.to_le_bytes());
        for (time, sender, datagram) in [(0u32, 1000u32, &host), (250, 1005, &guest)] {
            file.extend_from_slice(&time.to_le_bytes());
            file.extend_from_slice(&sender.to_le_bytes());
            file.extend_from_slice(&(datagram.len() as u16).to_le_bytes());
            file.extend_from_slice(datagram);
        }
        let path = std::env::temp_dir().join(format!("ssr-replay-guest-{}", std::process::id()));
        fs::write(&path, &file).unwrap();
        let replay = read(&path).unwrap();
        fs::remove_file(&path).ok();
        assert_eq!(
            replay.cars,
            [
                Car {
                    number: 0,
                    object: 7,
                    sender: 1000,
                },
                Car {
                    number: 1,
                    object: 9,
                    sender: 1005,
                },
            ]
        );
    }

    /// One car update and, after it, a power play by `car`.
    fn car_and_power_play(object: u32, car: u32) -> Vec<u8> {
        let mut update = vec![0; 29];
        update[0] = 0x02;
        update[1..5].copy_from_slice(&object.to_le_bytes());
        update[5] = 0x01;
        let mut play = vec![0; 20];
        (play[0], play[17], play[18]) = (0x0a, 0x64, 20);
        for word in [0xcbdebba, 25, 25, car, 1000] {
            play.extend_from_slice(&u32::to_le_bytes(word));
        }
        let mut list = Vec::new();
        for message in [&update, &play] {
            list.extend_from_slice(&(message.len() as u32).to_le_bytes());
            list.extend_from_slice(message);
        }
        list.extend_from_slice(&0u32.to_le_bytes());
        let mut payload = (list.len() as u32 + 1).to_le_bytes().to_vec();
        payload.push(0x0f);
        payload.extend(list);
        payload.push(0);
        packet(&payload)
    }

    #[test]
    fn the_events_say_whose_cars_are_even() {
        // A rematch's header used to list its players in any order: here the
        // guest first. The host's power play for car 0 shows the even cars are
        // the host's.
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&VERSION.to_le_bytes());
        file.extend_from_slice(&7u32.to_le_bytes());
        file.extend_from_slice(&2u32.to_le_bytes());
        file.extend_from_slice(&1005u32.to_le_bytes());
        file.extend_from_slice(&1000u32.to_le_bytes());
        for (time, sender, datagram) in [
            (0u32, 1005u32, car_datagram_of(9)),
            (250, 1000, car_and_power_play(7, 0)),
        ] {
            file.extend_from_slice(&time.to_le_bytes());
            file.extend_from_slice(&sender.to_le_bytes());
            file.extend_from_slice(&(datagram.len() as u16).to_le_bytes());
            file.extend_from_slice(&datagram);
        }
        let path = std::env::temp_dir().join(format!("ssr-replay-owner-{}", std::process::id()));
        fs::write(&path, &file).unwrap();
        let replay = read(&path).unwrap();
        fs::remove_file(&path).ok();
        assert_eq!(replay.events.len(), 1);
        assert_eq!(
            replay.cars,
            [
                Car {
                    number: 0,
                    object: 7,
                    sender: 1000,
                },
                Car {
                    number: 1,
                    object: 9,
                    sender: 1005,
                },
            ]
        );
    }

    #[test]
    fn a_car_relayed_by_both_machines_is_one_car() {
        // The games send updates for each other's cars, so the same objects come
        // from both senders in the tunnel. That is two cars, not four.
        let first = car_datagram_of(7);
        let second = car_datagram_of(9);
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&VERSION.to_le_bytes());
        file.extend_from_slice(&7u32.to_le_bytes());
        file.extend_from_slice(&2u32.to_le_bytes());
        file.extend_from_slice(&1000u32.to_le_bytes());
        file.extend_from_slice(&1005u32.to_le_bytes());
        for (time, sender, datagram) in [
            (0u32, 1000u32, &first),
            (0, 1000, &second),
            (250, 1005, &first),
            (250, 1005, &second),
        ] {
            file.extend_from_slice(&time.to_le_bytes());
            file.extend_from_slice(&sender.to_le_bytes());
            file.extend_from_slice(&(datagram.len() as u16).to_le_bytes());
            file.extend_from_slice(datagram);
        }
        let path = std::env::temp_dir().join(format!("ssr-replay-relay-{}", std::process::id()));
        fs::write(&path, &file).unwrap();
        let replay = read(&path).unwrap();
        fs::remove_file(&path).ok();
        assert_eq!(
            replay.cars,
            [
                Car {
                    number: 0,
                    object: 7,
                    sender: 1000,
                },
                Car {
                    number: 2,
                    object: 9,
                    sender: 1000,
                },
            ]
        );
    }
}
