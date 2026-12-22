//! The solved road map, sent to a patched game's overlay over the race
//! tunnel (`SPLITSECPC_MAP_FEED`), so it can be drawn over the game's own
//! track graph. Only answered when asked, so an unmodified game never gets
//! one, and only asked for once `hello.rs` has said this server answers. All integers and floats are little-endian.
//!
//! Request: `SSMP`, version 1, kind 1, then the id (u32) of the map the
//! overlay holds, 0 for none. Nothing is sent back if that is still the map.
//! During a race the map is the one `live.rs` rebuilds from the race so far.
//!
//! Reply: `SSMP`, version 1, kind (2 chunk, 3 no map), track (`0xFF`
//! unknown), chunk index, chunk count, map id (u32, a hash of the whole
//! payload, so chunks of two builds are not mixed), then up to `CHUNK` bytes
//! of the payload: node count u16, link count u16, matches u32, the nodes
//! (index u16, flags u8, confidence u8, origin, edge a, edge b) and the links
//! (from u16, to u16).
//!
//! An overlay whose hello named `SSAI` 1 also asks what the server's own cars
//! are meant to be doing (`SSAI`, version 1, kind 1), at most every 100 ms
//! and only as the game sends to the tunnel; the answer's layout is at `cars`.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

use crate::roads::RoadMap;
use crate::standin_drive::Intent;

const MAGIC: &[u8] = b"SSMP\x01";
const REQUEST: u8 = 1;
const PART: u8 = 2;
const NONE: u8 = 3;
/// Payload bytes a datagram carries.
const CHUNK: usize = 1200;
/// More than any track: 48 chunks hold over 1,000 nodes.
const MAX_CHUNKS: usize = 48;

/// The id of the map the sender holds, if the datagram is a request.
pub fn request(datagram: &[u8]) -> Option<u32> {
    let rest = datagram.strip_prefix(MAGIC)?.strip_prefix(&[REQUEST])?;
    Some(u32::from_le_bytes(rest.try_into().ok()?))
}

fn header(kind: u8, track: u8, index: u8, count: u8, id: u32) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&[kind, track, index, count]);
    out.extend_from_slice(&id.to_le_bytes());
    out
}

/// The map to send during a race: the one rebuilt from the race so far,
/// unless the stored one covers more of the track. A rebuild takes in the
/// earlier races' totals, so it normally covers at least as much; it does not
/// where only the finished map is in the database.
pub fn fuller(live: Option<String>, stored: Option<String>) -> Option<String> {
    let nodes = |map: &str| serde_json::from_str::<RoadMap>(map).map_or(0, |map| map.nodes.len());
    match (live, stored) {
        (Some(live), Some(stored)) if nodes(&stored) > nodes(&live) => Some(stored),
        (live, stored) => live.or(stored),
    }
}

/// Where a player's game has another player's car, as its overlay reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub slot: u8,
    pub name: String,
    /// In the road map's frame.
    pub position: [f32; 3],
}

/// The cars the sender's game shows, if the datagram asks what the server's
/// cars are doing: `SSAI`, version 1, kind 1, then per car its slot (u8),
/// name (16 bytes, zero padded) and position (3 f32).
pub fn cars_request(datagram: &[u8]) -> Option<Vec<Seen>> {
    let rest = datagram.strip_prefix(b"SSAI\x01\x01")?;
    let (entries, remainder) = rest.as_chunks::<29>();
    if !remainder.is_empty() || entries.len() > 8 {
        return None;
    }
    let seen = entries.iter().map(|entry| {
        let name = entry[1..17].split(|&b| b == 0).next().unwrap_or_default();
        let at = |i: usize| f32::from_le_bytes(entry[17 + 4 * i..21 + 4 * i].try_into().unwrap());
        Seen {
            slot: entry[0],
            name: String::from_utf8_lossy(name).into_owned(),
            position: [at(0), at(1), at(2)],
        }
    });
    Some(
        seen.filter(|c| c.position.iter().all(|v| v.is_finite()))
            .collect(),
    )
}

/// The answer: `SSAI`, version 1, kind 2, count, then per car its station's
/// PID (u32), track node (u16), two zero bytes, position (3 f32), steering
/// target x and z, yaw and speed (f32 each).
pub fn cars(cars: &[(u32, Intent)]) -> Vec<u8> {
    let cars = &cars[..cars.len().min(8)];
    let mut out = b"SSAI\x01\x02".to_vec();
    out.push(cars.len() as u8);
    for (pid, car) in cars {
        out.extend_from_slice(&pid.to_le_bytes());
        out.extend_from_slice(&car.node.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        let values = car.position.iter().chain(&car.target);
        for value in values.chain([&car.yaw, &car.speed]) {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    out
}

/// Track links by their end nodes, each both ways round.
pub type Links = HashSet<(u16, u16)>;

/// The links the sender's game has closed, if the datagram reports them:
/// `SSAI`, version 1, kind 3, then per link its two nodes (u16 each).
pub fn closed_report(datagram: &[u8]) -> Option<Links> {
    let rest = datagram.strip_prefix(b"SSAI\x01\x03")?;
    let (links, remainder) = rest.as_chunks::<4>();
    remainder.is_empty().then(|| {
        links
            .iter()
            .flat_map(|l| {
                let (a, b) = (
                    u16::from_le_bytes([l[0], l[1]]),
                    u16::from_le_bytes([l[2], l[3]]),
                );
                [(a, b), (b, a)]
            })
            .collect()
    })
}

/// The map without the closed links and the nodes that only had those.
pub fn open_only(map: &str, closed: &Links) -> Option<String> {
    let mut map = serde_json::from_str::<RoadMap>(map).ok()?;
    let ends = |links: &[(u16, u16, u32)]| -> std::collections::HashSet<u16> {
        links.iter().flat_map(|&(a, b, _)| [a, b]).collect()
    };
    let linked = ends(&map.links);
    map.links.retain(|&(a, b, _)| !closed.contains(&(a, b)));
    let open = ends(&map.links);
    map.nodes
        .retain(|n| open.contains(&n.node) || !linked.contains(&n.node));
    serde_json::to_string(&map).ok()
}

/// How many of a map's links the sender's game has closed, and of how many:
/// a check of what we hold to be drivable.
pub fn closed_in(map: &str, closed: &Links) -> Option<(usize, usize)> {
    let map = serde_json::from_str::<RoadMap>(map).ok()?;
    let shut = map.links.iter().filter(|l| closed.contains(&(l.0, l.1)));
    Some((shut.count(), map.links.len()))
}

/// The datagrams answering a request from a player racing on `track`, given
/// that track's stored map (JSON).
pub fn replies(track: Option<u8>, map: Option<&str>, have: u32) -> Vec<Vec<u8>> {
    let none = || vec![header(NONE, track.unwrap_or(0xFF), 0, 0, 0)];
    let (Some(track), Some(map)) = (track, map) else {
        return none();
    };
    let Ok(map) = serde_json::from_str::<RoadMap>(map) else {
        return none();
    };
    let mut payload = Vec::new();
    payload.extend_from_slice(&(map.nodes.len() as u16).to_le_bytes());
    payload.extend_from_slice(&(map.links.len() as u16).to_le_bytes());
    payload.extend_from_slice(&map.matches.to_le_bytes());
    for node in &map.nodes {
        payload.extend_from_slice(&node.node.to_le_bytes());
        payload.push(u8::from(node.provisional) | u8::from(node.measured) << 1);
        payload.push((node.confidence.clamp(0.0, 1.0) * 255.0) as u8);
        for value in node.origin.iter().chain(&node.a).chain(&node.b) {
            payload.extend_from_slice(&value.to_le_bytes());
        }
    }
    for (from, to, _) in &map.links {
        payload.extend_from_slice(&from.to_le_bytes());
        payload.extend_from_slice(&to.to_le_bytes());
    }
    let count = payload.len().div_ceil(CHUNK);
    if count > MAX_CHUNKS {
        return none();
    }
    let mut hasher = DefaultHasher::new();
    payload.hash(&mut hasher);
    // Never 0, which a request uses for "no map".
    let id = (hasher.finish() as u32).max(1);
    if id == have {
        return Vec::new();
    }
    payload
        .chunks(CHUNK)
        .enumerate()
        .map(|(index, chunk)| {
            let mut out = header(PART, track, index as u8, count as u8, id);
            out.extend_from_slice(chunk);
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cars_are_listed_in_the_layout_the_overlay_reads() {
        assert_eq!(cars_request(b"SSAI\x01\x01"), Some(Vec::new()));
        assert_eq!(cars_request(b"SSAI\x01\x02\0"), None);
        let mut ask = b"SSAI\x01\x01\x02".to_vec();
        ask.extend_from_slice(b"BANGS\0\0\0\0\0\0\0\0\0\0\0");
        for value in [1.0f32, 2.0, 3.0] {
            ask.extend_from_slice(&value.to_le_bytes());
        }
        let seen = cars_request(&ask).expect("a request");
        assert_eq!((seen[0].slot, seen[0].name.as_str()), (2, "BANGS"));
        assert_eq!(seen[0].position, [1.0, 2.0, 3.0]);
        let car = Intent {
            node: 7,
            position: [1.0, 2.0, 3.0],
            target: [4.0, 5.0],
            yaw: 0.5,
            speed: 30.0,
        };
        let out = cars(&[(1011, car)]);
        assert_eq!(out.len(), 7 + 36);
        assert_eq!(&out[..13], b"SSAI\x01\x02\x01\xf3\x03\0\0\x07\0");
        assert_eq!(&out[39..], &30.0f32.to_le_bytes());
    }

    #[test]
    fn a_map_goes_out_in_chunks_and_an_unknown_one_says_so() {
        assert_eq!(request(b"SSMP\x01\x01\x05\0\0\0"), Some(5));
        assert_eq!(request(b"SSMP\x01\x02\0\0\0\0"), None);
        assert_eq!(request(b"SSMP\x01\x01"), None);
        let node = r#"{"node":7,"samples":1,"origin":[1,2,3],"a":[4,5,6],"b":[7,8,9],
            "confidence":1.0,"provisional":true,"measured":false}"#;
        let nodes = vec![node; 40].join(",");
        let map = format!(
            r#"{{"track":7,"matches":2,"k":1.0,"nodes":[{nodes}],"links":[[7,8,3]],
            "confidence":0.5,"report":{{"pairs_seen":0,"pairs_kept":0,"pairs_dropped":0,
            "residual_max":0.0,"unplaced":0,"provisional":0}}}}"#
        );
        let out = replies(Some(7), Some(&map), 0);
        let id = u32::from_le_bytes(out[0][9..13].try_into().unwrap());
        assert!(replies(Some(7), Some(&map), id).is_empty(), "already held");
        assert_eq!(out.len(), 2);
        assert_eq!(&out[0][..9], b"SSMP\x01\x02\x07\x00\x02");
        assert_eq!(&out[1][9..13], &out[0][9..13], "one map id");
        let payload: Vec<u8> = out.iter().flat_map(|d| d[13..].to_vec()).collect();
        assert_eq!(payload.len(), 8 + 40 * 40 + 4);
        assert_eq!(&payload[..4], &[40, 0, 1, 0]);
        assert_eq!(&payload[8..11], &[7, 0, 1]);
        let closed = closed_report(b"SSAI\x01\x03\x08\0\x07\0").expect("a report");
        assert_eq!(closed_in(&map, &closed), Some((1, 1)));
        assert_eq!(replies(Some(3), None, 0)[0][5], NONE);
        assert_eq!(replies(None, Some(&map), 0)[0][6], 0xFF);
    }
}
