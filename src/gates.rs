//! Which track links a power play opens and closes, learned from recorded
//! races alone: a link only ever driven after one fired was opened by it, and
//! the other branch at that fork, never driven after it, was closed. The
//! server then follows the power plays the games send to tell which links are
//! drivable now.
//!
//! Not told apart yet: a shortcut, which closes again after a few seconds, and
//! hazards that move the safe line without changing which links are open.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::raceprotocol::RaceEvent;
use crate::replay::Replay;

/// A power play: its ID, the same in every race on a track, and its stage.
pub type Power = (u32, u32);

/// Track links by their end nodes, each both ways round.
pub type Links = HashSet<(u16, u16)>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Gate {
    pub from: u16,
    pub to: u16,
    /// Closed until one of these fires. Empty: open from the start.
    pub opened_by: Vec<Power>,
    /// Closed once one of these fires.
    pub closed_by: Vec<Power>,
}

/// A road takes this long to change after its power play: cars still on the
/// old one then say nothing.
const CHANGE_MS: u32 = 10_000;
/// Fewer drives of a link than this say nothing.
const MIN_DRIVES: usize = 2;

/// One car leaving a fork: in which race, when, and by which branch.
struct Pass {
    race: usize,
    at: u32,
    to: u16,
}

/// The gates among `links` (from, to), learned from races on their track.
/// Only links leaving a fork are judged: elsewhere the road cannot branch.
pub fn learn(links: &[(u16, u16)], replays: &[Replay]) -> Vec<Gate> {
    let mut branches: HashMap<u16, Vec<u16>> = HashMap::new();
    for &(from, to) in links {
        branches.entry(from).or_default().push(to);
    }
    branches.retain(|_, to| to.len() > 1);

    // When each power play first fired in each race, and every pass of a fork.
    let mut fired: Vec<HashMap<Power, u32>> = Vec::new();
    let mut passes: HashMap<u16, Vec<Pass>> = HashMap::new();
    for (race, replay) in replays.iter().enumerate() {
        let mut here: HashMap<Power, u32> = HashMap::new();
        for event in &replay.events {
            if let RaceEvent::PowerPlay { id, stage, .. } = event.event {
                let at = here.entry((id, stage)).or_insert(event.time_ms);
                *at = (*at).min(event.time_ms);
            }
        }
        fired.push(here);
        let mut frames: Vec<_> = replay.frames.iter().collect();
        frames.sort_by_key(|frame| frame.time_ms);
        let mut last = HashMap::new();
        for frame in frames {
            let node = u16::from(frame.place) | u16::from(frame.extra) << 8;
            let Some(from) = last.insert((frame.sender, frame.object), node) else {
                continue;
            };
            if branches.get(&from).is_some_and(|to| to.contains(&node)) {
                passes.entry(from).or_default().push(Pass {
                    race,
                    at: frame.time_ms,
                    to: node,
                });
            }
        }
    }

    let mut gates = Vec::new();
    for (&from, targets) in &branches {
        let Some(passes) = passes.get(&from) else {
            continue;
        };
        // Whether, in a race where `power` fired, cars passed this fork once
        // the road had changed, and whether any of them took `to`.
        let after = |power: &Power, to: u16| -> Vec<bool> {
            fired
                .iter()
                .enumerate()
                .filter_map(|(race, here)| {
                    let settled = here.get(power)? + CHANGE_MS;
                    let mut later = passes
                        .iter()
                        .filter(|p| p.race == race && p.at > settled)
                        .peekable();
                    later.peek()?;
                    Some(later.any(|p| p.to == to))
                })
                .collect()
        };
        let openers: HashMap<u16, Vec<Power>> = targets
            .iter()
            .filter_map(|&to| Some((to, opening(passes, to, &fired, &after)?)))
            .collect();
        for &to in targets {
            let opened_by = openers.get(&to).cloned().unwrap_or_default();
            // What opened another branch here closed this one, if no car
            // took it in any race once the change was done.
            let driven = passes.iter().filter(|p| p.to == to).count() >= MIN_DRIVES;
            let mut closed_by: Vec<Power> = openers
                .iter()
                .filter(|(&other, _)| other != to && driven)
                .flat_map(|(_, powers)| powers)
                .copied()
                .filter(|power| {
                    let after = after(power, to);
                    !opened_by.contains(power) && !after.is_empty() && !after.contains(&true)
                })
                .collect();
            closed_by.sort_unstable();
            closed_by.dedup();
            if !opened_by.is_empty() || !closed_by.is_empty() {
                gates.push(Gate {
                    from,
                    to,
                    opened_by,
                    closed_by,
                });
            }
        }
    }
    gates.sort_by_key(|gate| (gate.from, gate.to));
    gates
}

/// The power plays that account for every drive of the branch to `to`, if
/// some do: each drive followed one of them, and in no race did one fire and
/// cars then pass the fork without any taking the branch.
fn opening(
    passes: &[Pass],
    to: u16,
    fired: &[HashMap<Power, u32>],
    after: &dyn Fn(&Power, u16) -> Vec<bool>,
) -> Option<Vec<Power>> {
    let mut left: Vec<&Pass> = passes.iter().filter(|p| p.to == to).collect();
    if left.len() < MIN_DRIVES {
        return None;
    }
    let mut chosen = Vec::new();
    while !left.is_empty() {
        // For each candidate: the drives it explains and how soon after it
        // they came, on the whole.
        let mut explains: HashMap<Power, (usize, u64)> = HashMap::new();
        for pass in &left {
            for (&power, &at) in &fired[pass.race] {
                if at < pass.at {
                    let entry = explains.entry(power).or_default();
                    entry.0 += 1;
                    entry.1 += u64::from(pass.at - at);
                }
            }
        }
        let best = explains
            .into_iter()
            .filter(|(power, _)| !after(power, to).contains(&false))
            .min_by_key(|&(power, (drives, gaps))| {
                (usize::MAX - drives, gaps / drives as u64, power)
            })?
            .0;
        left.retain(|p| fired[p.race].get(&best).is_none_or(|&at| at >= p.at));
        chosen.push(best);
    }
    chosen.sort_unstable();
    Some(chosen)
}

/// The links closed once `fired` have been.
pub fn closed(gates: &[Gate], fired: &HashSet<Power>) -> Links {
    gates
        .iter()
        .filter(|gate| {
            let has = |power: &Power| fired.contains(power);
            (!gate.opened_by.is_empty() && !gate.opened_by.iter().any(has))
                || gate.closed_by.iter().any(has)
        })
        .flat_map(|gate| [(gate.from, gate.to), (gate.to, gate.from)])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{Event, Frame};
    use uuid::Uuid;

    /// One car going through `nodes`, a second apart, with a power play at
    /// `fired_at` seconds.
    fn race(nodes: &[u16], fired_at: Option<u32>) -> Replay {
        let frames = nodes
            .iter()
            .enumerate()
            .map(|(i, &node)| Frame {
                time_ms: i as u32 * 20_000,
                sender: 1,
                object: 1,
                position: [0.0; 3],
                velocity: [0.0; 3],
                steering: 0,
                place: node as u8,
                extra: (node >> 8) as u8,
                clock: 0,
            })
            .collect();
        let events = fired_at
            .map(|seconds| Event {
                time_ms: seconds * 1000,
                event: RaceEvent::PowerPlay {
                    car: 0,
                    id: 7,
                    stage: 1,
                },
            })
            .into_iter()
            .collect();
        Replay {
            match_id: Uuid::nil(),
            players: vec![1],
            cell: 0.0,
            frames,
            events,
            cars: Vec::new(),
            models: Default::default(),
        }
    }

    #[test]
    fn a_route_change_opens_one_branch_and_closes_the_other() {
        // A fork at 1: the usual way through 2, the other through 3.
        let links = [(1, 2), (1, 3), (2, 4), (3, 4), (4, 1)];
        let usual = race(&[1, 2, 4, 1, 2, 4], None);
        let changed = race(&[1, 3, 4, 1, 3, 4], Some(0));
        // Fired at once, so the first drive of each lap is after it.
        let mut changed = changed;
        changed.events[0].time_ms = 1;
        let gates = learn(&links, &[usual, changed]);
        let fired: HashSet<Power> = [(7, 1)].into();
        let before = closed(&gates, &HashSet::new());
        let after = closed(&gates, &fired);
        assert!(before.contains(&(1, 3)) && !before.contains(&(1, 2)));
        assert!(after.contains(&(1, 2)) && !after.contains(&(1, 3)));
    }
}
