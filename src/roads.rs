//! The road map, rebuilt from every race the server records.
//!
//! A car update carries its position relative to a tile, and the tile is the
//! game's own track node (`place | extra << 8`). After each match, `fold`
//! turns its replay into running totals that never depend on where the nodes
//! are thought to be:
//!
//! * per node, a grid of where cars were, in the node's own coordinates
//!   (`CELL` metre cells: hits and a height sum);
//! * per ordered node pair, its crossings: how many, and the most recent
//!   `RESERVOIR` of them as the two parts of a measurement of
//!   `T[b] - T[a] = (p_a - p_b) + (k_a * v_a + k_b * v_b) / 2 * dt`.
//!
//! The game's velocity packets can use different scales on different
//! machines (`fold` calibrates each sender from updates that stay on one
//! node), so the motion part of every crossing is scaled to metres while
//! folding and the totals no longer depend on a single global calibration.
//!
//! `build` turns the totals into a map the same way `web/scripts` does
//! (`solve_tiles.py`, `derive_roads.py`): one least-squares solve places every
//! node it can, crossings that agree with it are the links (pruned of
//! skipped-node shortcuts, weak cross-links between overlapping routes,
//! reversed edges and dangling spurs), and each node's edges are the outermost
//! cells cars reached, after splitting off strays across a barrier. Totals
//! only grow, so an edge moves out when new runs reach further, and a node or
//! road nobody had driven appears once it is crossed often enough. Positions
//! from a wreck to the car's reset are left out: a tumbling car marks no road.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::accounts::Accounts;
use crate::raceprotocol::RaceEvent;
use crate::replay::{Frame, Replay};
use uuid::Uuid;

/// Metres per cell of a node's position grid.
pub const CELL: f32 = 0.5;
/// Crossings kept per node pair for the solve; older ones are dropped.
pub const RESERVOIR: usize = 256;
/// Bytes of one stored crossing: offset and motion, three `f32` each.
pub const CROSSING_BYTES: usize = 24;

const MAX_CLOCK_GAP: f32 = 1.0; // seconds between two updates of one car
const MAX_HEIGHT: f32 = 20.0; // metres from the tile; beyond is a glitch
const WRECK_HOLD_MS: u32 = 10_000; // a wreck with no reset seen ends after this
const MIN_PAIR: u64 = 1; // crossings a node pair needs to be used at all
const STRONG_PAIR: u64 = 3; // crossings from which a pair joins the least-squares solve
const MAX_STEP: f32 = 150.0; // metres between two node origins; beyond is a respawn or glitch
const MAX_SPREAD: f32 = 1.0; // metres, median distance of a pair's measurements from their median
const MAX_RESIDUAL: f32 = 2.0; // metres a kept pair may miss the solved origins by
const MAX_MISMATCH: f32 = 6.0; // metres a crossing may miss the solved origins by and count as clean
const MIN_CROSSINGS: u32 = 1; // clean crossings for a link
const MIN_SAMPLES: u32 = 40; // positions a node needs for measured edges
const EDGE_HITS: u32 = 3; // positions from the outside in that make an edge
const STRAY_GAP: f32 = 2.5; // metres of empty road that set a few positions apart
const HALF_CAR: f32 = 1.0; // metres from a car's centre to its side
const DEFAULT_HALF: f32 = 7.0; // metres each side when a node has too few positions
const SMOOTH_PASSES: usize = 2;
const PROVISIONAL: f32 = 0.5; // placement factor of a node placed from a single chain of weak pairs

type VelocitySamples = HashMap<u32, Vec<([f32; 3], [f32; 3])>>;
type ThroughLinks = (HashMap<u16, (u16, u32)>, HashMap<u16, (u16, u32)>);
/// Per node: samples, side x/z, world road centre, half width.
type Measured = (u32, [f32; 2], [f32; 3], f32);

/// One crossing from node a to node b: `T[b] - T[a] = offset + motion`.
/// `motion` is already scaled by its sender's calibration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Crossing {
    pub offset: [f32; 3],
    pub motion: [f32; 3],
}

impl Crossing {
    pub fn to_bytes(self) -> [u8; CROSSING_BYTES] {
        let mut out = [0; CROSSING_BYTES];
        for (i, v) in self.offset.iter().chain(&self.motion).enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Vec<Crossing> {
        bytes
            .as_chunks::<CROSSING_BYTES>()
            .0
            .iter()
            .map(|chunk| {
                let f = |i: usize| f32::from_le_bytes(chunk[4 * i..4 * i + 4].try_into().unwrap());
                Crossing {
                    offset: [f(0), f(1), f(2)],
                    motion: [f(3), f(4), f(5)],
                }
            })
            .collect()
    }

    fn gap(&self) -> [f32; 3] {
        [0, 1, 2].map(|i| self.offset[i] + self.motion[i])
    }
}

/// Running totals for one track: one match's (`fold`) or all of them.
#[derive(Debug, Clone, Default)]
pub struct Totals {
    /// (node, cell x, cell z) to (hits, sum of heights).
    pub cells: HashMap<(u16, i16, i16), (u32, f32)>,
    /// (from, to) to (crossings seen, the most recent of them).
    pub crossings: HashMap<(u16, u16), (u64, Vec<Crossing>)>,
    pub matches: u32,
}

impl Totals {
    /// Adds another set of totals (a match folded in memory).
    pub fn add(&mut self, other: &Totals) {
        for (key, (hits, y)) in &other.cells {
            let cell = self.cells.entry(*key).or_default();
            cell.0 += hits;
            cell.1 += y;
        }
        for (key, (total, recent)) in &other.crossings {
            let pair = self.crossings.entry(*key).or_default();
            pair.0 += total;
            pair.1.extend_from_slice(recent);
            let excess = pair.1.len().saturating_sub(RESERVOIR);
            pair.1.drain(..excess);
        }
        self.matches += other.matches;
    }
}

fn node_of(frame: &Frame) -> u16 {
    u16::from(frame.place) | u16::from(frame.extra) << 8
}

fn usable(frame: &Frame) -> bool {
    node_of(frame) != 0xFFFF
        && frame
            .position
            .iter()
            .chain(&frame.velocity)
            .all(|v| v.is_finite())
        && frame.position[1].abs() <= MAX_HEIGHT
}

/// Per car object, the time spans from a wreck (or takedown) to its reset.
fn wrecked_spans(replay: &Replay) -> HashMap<u32, Vec<(u32, u32)>> {
    let object: HashMap<u8, u32> = replay
        .cars
        .iter()
        .map(|car| (car.number, car.object))
        .collect();
    let mut open: HashMap<u32, u32> = HashMap::new();
    let mut spans: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
    let mut events: Vec<_> = replay.events.iter().collect();
    events.sort_by_key(|event| event.time_ms);
    for event in events {
        match event.event {
            RaceEvent::Wreck { car } | RaceEvent::Takedown { car, .. } => {
                if let Some(&o) = object.get(&car) {
                    open.entry(o).or_insert(event.time_ms);
                }
            }
            RaceEvent::Reset { car } => {
                if let Some(o) = object.get(&car) {
                    if let Some(start) = open.remove(o) {
                        spans.entry(*o).or_default().push((start, event.time_ms));
                    }
                }
            }
            RaceEvent::PowerPlay { .. } => {}
        }
    }
    for (o, start) in open {
        spans
            .entry(o)
            .or_default()
            .push((start, start.saturating_add(WRECK_HOLD_MS)));
    }
    spans
}

/// Seconds between two updates of one car, if they are close enough in both
/// the sender's millisecond clock and the replay's wall-clock time.
fn step_dt(a: &Frame, b: &Frame) -> Option<f32> {
    let dt = f32::from(b.clock.wrapping_sub(a.clock) & 0x7FFF) / 1000.0;
    let wall = (b.time_ms.saturating_sub(a.time_ms)) as f32 / 1000.0;
    (dt > 0.0 && dt < MAX_CLOCK_GAP && (wall - dt).abs() < 1.0).then_some(dt)
}

/// Both machines can relay the same car update; keep each state once. The
/// clock alone repeats after its 15-bit wrap, so include the state too.
fn dedupe_frames(frames: &mut Vec<&Frame>) {
    let mut seen = HashSet::new();
    frames.retain(|frame| {
        seen.insert((
            frame.clock,
            frame.place,
            frame.extra,
            frame.position.map(f32::to_bits),
            frame.velocity.map(f32::to_bits),
        ))
    });
}

/// A sender's velocity scale from updates that stayed on one node:
/// `step = k * (v_a + v_b) / 2 * dt`. A median first keeps a bad step from
/// tilting the fit, then the least-squares ratio uses the samples that agree
/// with it. Without enough samples the velocity is taken as already in metres.
fn velocity_scale(samples: &[([f32; 3], [f32; 3])]) -> f32 {
    let mut ratios = Vec::with_capacity(samples.len());
    for &(step, motion) in samples {
        let bottom = dot(motion, motion);
        let ratio = dot(step, motion) / bottom;
        if bottom > 0.0 && ratio.is_finite() && (0.05..20.0).contains(&ratio) {
            ratios.push(ratio);
        }
    }
    if ratios.is_empty() {
        return 1.0;
    }
    let k = median(&mut ratios);
    let (mut top, mut bottom) = (0.0f64, 0.0f64);
    for &(step, motion) in samples {
        let motion2 = f64::from(dot(motion, motion));
        if motion2 <= 0.0 || dot(step, motion) <= 0.0 {
            continue;
        }
        let expected = [k * motion[0], k * motion[1], k * motion[2]];
        if distance(step, expected) <= (0.25 * norm(step)).max(2.0) {
            top += f64::from(dot(step, motion));
            bottom += motion2;
        }
    }
    let fitted = if bottom > 1.0 {
        (top / bottom) as f32
    } else {
        k
    };
    if fitted.is_finite() && (0.05..20.0).contains(&fitted) {
        fitted
    } else {
        k
    }
}

/// One match's totals.
pub fn fold(replay: &Replay) -> Totals {
    let wrecked = wrecked_spans(replay);
    let mut cars: HashMap<u32, Vec<&Frame>> = HashMap::new();
    for frame in &replay.frames {
        if usable(frame) {
            cars.entry(frame.object).or_default().push(frame);
        }
    }
    for frames in cars.values_mut() {
        frames.sort_by_key(|frame| frame.time_ms);
        dedupe_frames(frames);
    }

    // First pass: calibrate each sender's velocity scale from steps within
    // one node, where the position is in the same local frame.
    let mut samples: VelocitySamples = HashMap::new();
    for (&object, frames) in &cars {
        let spans = wrecked.get(&object);
        let is_wrecked = |frame: &Frame| {
            spans.is_some_and(|spans| spans.iter().any(|&(a, b)| (a..=b).contains(&frame.time_ms)))
        };
        for pair in frames.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if is_wrecked(a) || is_wrecked(b) || a.sender != b.sender || node_of(a) != node_of(b) {
                continue;
            }
            let Some(dt) = step_dt(a, b) else {
                continue;
            };
            let motion = [0, 1, 2].map(|i| (a.velocity[i] + b.velocity[i]) / 2.0 * dt);
            let step = [0, 1, 2].map(|i| b.position[i] - a.position[i]);
            if norm(motion) >= 2.0 && norm(step) > 0.0 && norm(step) <= MAX_STEP {
                samples.entry(a.sender).or_default().push((step, motion));
            }
        }
    }
    let scales: HashMap<u32, f32> = samples
        .iter()
        .map(|(&sender, samples)| (sender, velocity_scale(samples)))
        .collect();

    // Second pass: positions and crossings, with motions in metres.
    let mut totals = Totals {
        matches: 1,
        ..Totals::default()
    };
    for (&object, frames) in &cars {
        let spans = wrecked.get(&object);
        let is_wrecked = |frame: &Frame| {
            spans.is_some_and(|spans| spans.iter().any(|&(a, b)| (a..=b).contains(&frame.time_ms)))
        };
        for frame in frames {
            if is_wrecked(frame) {
                continue;
            }
            let cell = |v: f32| (v / CELL).floor().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            let entry = totals
                .cells
                .entry((
                    node_of(frame),
                    cell(frame.position[0]),
                    cell(frame.position[2]),
                ))
                .or_default();
            entry.0 += 1;
            entry.1 += frame.position[1];
        }
        for pair in frames.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if is_wrecked(a) || is_wrecked(b) || node_of(a) == node_of(b) {
                continue;
            }
            let Some(dt) = step_dt(a, b) else {
                continue;
            };
            let ka = scales.get(&a.sender).copied().unwrap_or(1.0);
            let kb = scales.get(&b.sender).copied().unwrap_or(1.0);
            let motion = [0, 1, 2].map(|i| (a.velocity[i] * ka + b.velocity[i] * kb) / 2.0 * dt);
            let offset = [0, 1, 2].map(|i| a.position[i] - b.position[i]);
            let pair = totals
                .crossings
                .entry((node_of(a), node_of(b)))
                .or_default();
            pair.0 += 1;
            pair.1.push(Crossing { offset, motion });
        }
    }
    for (_, recent) in totals.crossings.values_mut() {
        let excess = recent.len().saturating_sub(RESERVOIR);
        recent.drain(..excess);
    }
    totals
}

/// Distinct nodes a car must pass between repeating a node for the
/// repeat to count as a completed lap. Tracks range from about 70 nodes
/// (track 12) to several hundred (Downtown: 310); 60 keeps partial
/// traversals - notably fixed-timer elimination races that end before
/// any car laps, and a mid-race respawn that loops over part of the
/// track - from qualifying, while tolerating nodes skipped between frames.
const MIN_LAP_NODES: usize = 60;
/// How far back the lap check walks a car's node sequence.
const MAX_LAP_LOOKBACK: usize = 512;

/// Whether any car in this replay completed a full lap: its node
/// sequence revisits a node after passing at least `MIN_LAP_NODES`
/// distinct nodes. Only such races may feed road-map reconstruction
/// (see `update`): a partial traversal adds one-sided cells and
/// crossings that bias the solved node placements.
pub fn has_full_lap(replay: &Replay) -> bool {
    let wrecked = wrecked_spans(replay);
    let mut cars: HashMap<u32, Vec<&Frame>> = HashMap::new();
    for frame in &replay.frames {
        if usable(frame) {
            cars.entry(frame.object).or_default().push(frame);
        }
    }
    for (object, mut frames) in cars {
        frames.sort_by_key(|frame| frame.time_ms);
        dedupe_frames(&mut frames);
        let spans = wrecked.get(&object);
        let is_wrecked = |frame: &Frame| {
            spans.is_some_and(|spans| spans.iter().any(|&(a, b)| (a..=b).contains(&frame.time_ms)))
        };
        let mut seq: Vec<u16> = Vec::new();
        for frame in &frames {
            if is_wrecked(frame) {
                continue;
            }
            let node = node_of(frame);
            if seq.last() != Some(&node) {
                seq.push(node);
            }
        }
        if car_completed_lap(&seq) {
            return true;
        }
    }
    false
}

fn car_completed_lap(seq: &[u16]) -> bool {
    for j in 0..seq.len() {
        let mut seen: HashSet<u16> = HashSet::new();
        let mut k = j;
        while k > 0 {
            k -= 1;
            if seq[k] == seq[j] && seen.len() >= MIN_LAP_NODES {
                return true;
            }
            seen.insert(seq[k]);
            if seen.len() > MAX_LAP_LOOKBACK {
                break;
            }
        }
    }
    false
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    norm([a[0] - b[0], a[1] - b[1], a[2] - b[2]])
}

fn median(values: &mut [f32]) -> f32 {
    values.sort_by(f32::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// Where a track's frame is pinned: a node and its position. Downtown
/// Central (track 4) keeps the frame of `web/resources/js/lib/tracks`
/// (its first tile, node 53), so the website and the overlay line up.
pub fn anchor(track: i16) -> Option<(u16, [f32; 3])> {
    match track {
        4 => Some((53, [-8.76, 0.0, -6.04])),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoadNode {
    pub node: u16,
    /// Positions recorded on this node.
    pub samples: u32,
    pub origin: [f32; 3],
    /// The two edges, world positions (`origin` + the node's local offset).
    pub a: [f32; 3],
    pub b: [f32; 3],
    /// 0..1: how much the drawing of this node can be trusted. Grows with
    /// positions on the node, crossings into and out of it, and a placement
    /// backed by repeated crossings rather than a single chain of them.
    pub confidence: f32,
    /// Placed from weak pairs alone (fewer than STRONG_PAIR crossings), not by
    /// the least-squares solve, so its origin may still move.
    pub provisional: bool,
    /// The edges are measured from cars; otherwise a default width is drawn.
    pub measured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoadMap {
    pub track: i16,
    pub matches: u32,
    /// Always 1: fold scales each sender's velocity to metres already.
    pub k: f32,
    pub nodes: Vec<RoadNode>,
    /// [from, to, clean crossings].
    pub links: Vec<(u16, u16, u32)>,
    /// Mean node confidence, 0 for an empty map.
    pub confidence: f32,
    pub report: Report,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub pairs_seen: usize,
    pub pairs_kept: usize,
    pub pairs_dropped: usize,
    pub residual_max: f32,
    /// Nodes cars were on that could not be placed yet.
    pub unplaced: usize,
    /// Nodes placed from weak pairs only.
    pub provisional: usize,
}

/// Each pair's median measurement and count, both directions pooled as a < b.
fn pairs(totals: &Totals) -> Vec<(u16, u16, [f32; 3], u64)> {
    type Measurements = (u64, Vec<[f32; 3]>); // crossings seen, their gaps
    let mut pooled: HashMap<(u16, u16), Measurements> = HashMap::new();
    for (&(a, b), (total, recent)) in &totals.crossings {
        let (key, sign) = if a < b { ((a, b), 1.0) } else { ((b, a), -1.0) };
        let entry = pooled.entry(key).or_default();
        entry.0 += total;
        entry
            .1
            .extend(recent.iter().map(|c| c.gap().map(|v| v * sign)));
    }
    let mut out = Vec::new();
    for ((a, b), (total, gaps)) in pooled {
        if total < MIN_PAIR || gaps.len() < MIN_PAIR as usize {
            continue;
        }
        let centre = [0, 1, 2].map(|i| median(&mut gaps.iter().map(|g| g[i]).collect::<Vec<_>>()));
        let spread = median(
            &mut gaps
                .iter()
                .map(|g| distance(*g, centre))
                .collect::<Vec<_>>(),
        );
        // A pair seen once or twice has no spread to judge; it only has to be
        // a plausible step (a respawn jumps further than a node is long).
        let consistent = gaps.len() < STRONG_PAIR as usize || spread <= MAX_SPREAD;
        if consistent && norm(centre) <= MAX_STEP {
            out.push((a, b, centre, total));
        }
    }
    out.sort_by_key(|p| (p.0, p.1));
    out
}

/// Solves `A x = b` for a symmetric positive definite `A` (n × n, row
/// major) and three right-hand sides; None if it is not.
fn cholesky_solve(mut a: Vec<f64>, mut rhs: Vec<[f64; 3]>, n: usize) -> Option<Vec<[f64; 3]>> {
    for j in 0..n {
        let mut d = a[j * n + j];
        for k in 0..j {
            d -= a[j * n + k] * a[j * n + k];
        }
        if d <= 0.0 {
            return None;
        }
        let d = d.sqrt();
        a[j * n + j] = d;
        for i in j + 1..n {
            let mut s = a[i * n + j];
            for k in 0..j {
                s -= a[i * n + k] * a[j * n + k];
            }
            a[i * n + j] = s / d;
        }
    }
    for c in 0..3 {
        for i in 0..n {
            let mut s = rhs[i][c];
            for k in 0..i {
                s -= a[i * n + k] * rhs[k][c];
            }
            rhs[i][c] = s / a[i * n + i];
        }
        for i in (0..n).rev() {
            let mut s = rhs[i][c];
            for k in i + 1..n {
                s -= a[k * n + i] * rhs[k][c];
            }
            rhs[i][c] = s / a[i * n + i];
        }
    }
    Some(rhs)
}

/// Every node joined to the anchor, placed by one weighted least-squares
/// solve; pairs missing it by more than MAX_RESIDUAL are dropped one at a
/// time (the worst first) and the solve repeated.
fn solve(
    mut pairs: Vec<(u16, u16, [f32; 3], u64)>,
    anchor: (u16, [f32; 3]),
    report: &mut Report,
) -> HashMap<u16, [f32; 3]> {
    loop {
        let mut neighbours: HashMap<u16, Vec<u16>> = HashMap::new();
        for &(a, b, _, _) in &pairs {
            neighbours.entry(a).or_default().push(b);
            neighbours.entry(b).or_default().push(a);
        }
        let mut joined = HashSet::from([anchor.0]);
        let mut todo = VecDeque::from([anchor.0]);
        while let Some(node) = todo.pop_front() {
            for &other in neighbours.get(&node).into_iter().flatten() {
                if joined.insert(other) {
                    todo.push_back(other);
                }
            }
        }
        pairs.retain(|p| joined.contains(&p.0));
        let mut nodes: Vec<u16> = joined.into_iter().collect();
        nodes.sort_unstable();
        let index: HashMap<u16, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let n = nodes.len();
        let mut matrix = vec![0.0f64; n * n];
        let mut rhs = vec![[0.0f64; 3]; n];
        for &(a, b, gap, count) in &pairs {
            let (i, j) = (index[&a], index[&b]);
            let w = count.min(50) as f64; // the squared row weight
            matrix[i * n + i] += w;
            matrix[j * n + j] += w;
            matrix[i * n + j] -= w;
            matrix[j * n + i] -= w;
            for c in 0..3 {
                rhs[j][c] += w * f64::from(gap[c]);
                rhs[i][c] -= w * f64::from(gap[c]);
            }
        }
        let pin = index[&anchor.0];
        matrix[pin * n + pin] += 1e6;
        for c in 0..3 {
            rhs[pin][c] += 1e6 * f64::from(anchor.1[c]);
        }
        let Some(origins) = cholesky_solve(matrix, rhs, n) else {
            return HashMap::new();
        };
        let at = |node: u16| origins[index[&node]].map(|v| v as f32);
        let residuals: Vec<f32> = pairs
            .iter()
            .map(|&(a, b, gap, _)| {
                let (ta, tb) = (at(a), at(b));
                distance([tb[0] - ta[0], tb[1] - ta[1], tb[2] - ta[2]], gap)
            })
            .collect();
        let worst = residuals
            .iter()
            .enumerate()
            .max_by(|x, y| x.1.total_cmp(y.1));
        match worst {
            Some((i, &r)) if r > MAX_RESIDUAL => {
                pairs.remove(i);
                report.pairs_dropped += 1;
            }
            _ => {
                report.pairs_kept = pairs.len();
                report.residual_max = residuals.iter().copied().fold(0.0, f32::max);
                return nodes.iter().map(|&node| (node, at(node))).collect();
            }
        }
    }
}

/// Places the nodes the solve could not reach (a single match drives few
/// pairs three times) by walking out from the placed ones over the remaining
/// pairs, the most crossed first. Each node is placed once, from one pair, so
/// these origins are provisional: once the pair is crossed often enough the
/// solve takes the node over.
fn extend(origin: &mut HashMap<u16, [f32; 3]>, pairs: &[(u16, u16, [f32; 3], u64)]) {
    let mut order: Vec<&(u16, u16, [f32; 3], u64)> = pairs.iter().collect();
    order.sort_by_key(|p| (std::cmp::Reverse(p.3), p.0, p.1));
    loop {
        let mut changed = false;
        for &&(a, b, gap, _) in &order {
            match (origin.get(&a).copied(), origin.get(&b).copied()) {
                (Some(ta), None) => {
                    origin.insert(b, [0, 1, 2].map(|i| ta[i] + gap[i]));
                    changed = true;
                }
                (None, Some(tb)) => {
                    origin.insert(a, [0, 1, 2].map(|i| tb[i] - gap[i]));
                    changed = true;
                }
                _ => {}
            }
        }
        if !changed {
            return;
        }
    }
}

/// The map from a track's totals.
pub fn build(track: i16, totals: &Totals) -> RoadMap {
    build_with_anchor(track, totals, None)
}

/// As `build`, with the frame's anchor node chosen by the caller when the
/// track has none of its own: the live build of a match on a track nobody
/// has raced before pins the first node its cars crossed, so the growing
/// map does not jump around as the most-crossed fallback would.
pub fn build_with_anchor(
    track: i16,
    totals: &Totals,
    override_anchor: Option<(u16, [f32; 3])>,
) -> RoadMap {
    let k = 1.0;
    let mut report = Report::default();
    let pairs = pairs(totals);
    report.pairs_seen = pairs.len();
    let anchor = anchor(track)
        .filter(|(node, _)| pairs.iter().any(|p| p.0 == *node || p.1 == *node))
        .or_else(|| {
            override_anchor.filter(|(node, _)| pairs.iter().any(|p| p.0 == *node || p.1 == *node))
        })
        .or_else(|| {
            // Otherwise the most crossed node, at the frame's origin.
            let mut count: HashMap<u16, u64> = HashMap::new();
            for &(a, b, _, n) in &pairs {
                *count.entry(a).or_default() += n;
                *count.entry(b).or_default() += n;
            }
            count
                .into_iter()
                .max_by_key(|&(node, n)| (n, std::cmp::Reverse(node)))
                .map(|(node, _)| (node, [0.0; 3]))
        });
    let mut origin = match anchor {
        Some(anchor) => {
            let strong: Vec<_> = pairs
                .iter()
                .filter(|p| p.3 >= STRONG_PAIR)
                .copied()
                .collect();
            solve(strong, anchor, &mut report)
        }
        None => HashMap::new(),
    };
    let solved: HashSet<u16> = origin.keys().copied().collect();
    extend(&mut origin, &pairs);
    report.provisional = origin.len() - solved.len();

    // Links: crossings that agree with the solved origins.
    let mut links: Vec<(u16, u16, u32)> = Vec::new();
    for (&(a, b), (total, recent)) in &totals.crossings {
        let (Some(ta), Some(tb)) = (origin.get(&a), origin.get(&b)) else {
            continue;
        };
        if recent.is_empty() {
            continue;
        }
        let expected = [tb[0] - ta[0], tb[1] - ta[1], tb[2] - ta[2]];
        let clean = recent
            .iter()
            .filter(|c| distance(c.gap(), expected) <= MAX_MISMATCH)
            .count();
        let clean = (*total as f64 * clean as f64 / recent.len() as f64).round() as u32;
        if clean >= MIN_CROSSINGS {
            links.push((a, b, clean));
        }
    }
    links.sort_unstable();

    let mut by_node: HashMap<u16, Vec<(i16, i16, u32, f32)>> = HashMap::new();
    for (&(node, cx, cz), &(hits, y)) in &totals.cells {
        by_node.entry(node).or_default().push((cx, cz, hits, y));
    }
    report.unplaced = by_node
        .keys()
        .filter(|node| !origin.contains_key(node))
        .count();

    // A tile origin can be well off the road (its local offsets are then far
    // from zero), so headings between nodes use the measured road positions
    // (the weighted mean of each node's cells), not the origins themselves.
    let mut cell_centre: HashMap<u16, [f32; 2]> = by_node
        .iter()
        .filter_map(|(&node, cells)| {
            let o = origin.get(&node)?;
            let hits: u32 = cells.iter().map(|c| c.2).sum();
            if hits == 0 {
                return Some((node, [o[0], o[2]]));
            }
            let (mut x, mut z) = (0.0f32, 0.0f32);
            for &(cx, cz, count, _) in cells {
                x += ((f32::from(cx) + 0.5) * CELL) * count as f32;
                z += ((f32::from(cz) + 0.5) * CELL) * count as f32;
            }
            Some((node, [o[0] + x / hits as f32, o[2] + z / hits as f32]))
        })
        .collect();
    for (&node, o) in &origin {
        cell_centre.entry(node).or_insert([o[0], o[2]]);
    }
    prune_links(&mut links, &cell_centre);

    // Direction at each node from the busiest link in and out of it: at a
    // split or rejoin the branch must not turn the main road's cross-section.
    let (before, after) = through_links(&links);
    let mut heading_nodes: HashSet<u16> = before.keys().copied().collect();
    heading_nodes.extend(after.keys().copied());
    let at = |node: u16| cell_centre[&node];
    let mut heading: HashMap<u16, [f32; 2]> = HashMap::new();
    for node in heading_nodes {
        let tn = at(node);
        let mut h = [0.0f32; 2];
        let mut add = |other: u16, incoming: bool| {
            let to = at(other);
            let sign = if incoming { -1.0 } else { 1.0 };
            let d = [(to[0] - tn[0]) * sign, (to[1] - tn[1]) * sign];
            let l = (d[0] * d[0] + d[1] * d[1]).sqrt();
            if l > 0.5 {
                h[0] += d[0] / l;
                h[1] += d[1] / l;
            }
        };
        if let Some(&(prev, _)) = before.get(&node) {
            add(prev, true);
        }
        if let Some(&(next, _)) = after.get(&node) {
            add(next, false);
        }
        if h[0] * h[0] + h[1] * h[1] > 1e-6 {
            heading.insert(node, h);
        }
    }

    // Per node: samples, side x/z, world road centre, half width. The centre
    // comes from the measured cells, not the tile origin: a node origin can
    // be several metres off the road (and its local offsets are then far
    // from zero).
    let mut measured: HashMap<u16, Measured> = HashMap::new();
    let mut has_edges: HashSet<u16> = HashSet::new();
    for (&node, h) in &heading {
        let l = (h[0] * h[0] + h[1] * h[1]).sqrt();
        if l < 1e-3 {
            continue;
        }
        let heading = [h[0] / l, h[1] / l];
        let side = [-heading[1], heading[0]]; // 90 degrees from the heading, in x/z
        let o = origin[&node];
        let cells = by_node.get(&node).map(Vec::as_slice).unwrap_or_default();
        let samples: u32 = cells.iter().map(|c| c.2).sum();
        // Few positions: the measured width is trusted in proportion, from
        // the default width, and never drawn narrower than the cars were.
        let (centre, half) = match edges(cells, heading, side) {
            Some((lo, hi, along, y)) => {
                let mid = (lo + hi) / 2.0;
                let centre = [
                    o[0] + heading[0] * along + side[0] * mid,
                    o[1] + y,
                    o[2] + heading[1] * along + side[1] * mid,
                ];
                let measured_half = (hi - lo) / 2.0;
                if samples >= EDGE_HITS {
                    has_edges.insert(node);
                    let w = (samples as f32 / MIN_SAMPLES as f32).min(1.0);
                    let half = measured_half.max(w * measured_half + (1.0 - w) * DEFAULT_HALF);
                    (centre, half)
                } else {
                    (centre, DEFAULT_HALF)
                }
            }
            None => ([o[0], o[1], o[2]], DEFAULT_HALF),
        };
        measured.insert(node, (samples, side, centre, half));
    }
    links.retain(|(a, b, _)| measured.contains_key(a) && measured.contains_key(b));
    smooth(&mut measured, &links);

    let mut support: HashMap<u16, u32> = HashMap::new();
    for &(a, b, n) in &links {
        *support.entry(a).or_default() += n;
        *support.entry(b).or_default() += n;
    }
    let mut nodes: Vec<RoadNode> = measured
        .iter()
        .map(|(&node, &(samples, side, centre, half))| {
            let o = origin[&node];
            let at = |t: f32| [centre[0] + side[0] * t, centre[1], centre[2] + side[1] * t];
            let provisional = !solved.contains(&node);
            let seen = (samples as f32 / MIN_SAMPLES as f32).min(1.0);
            let linked = (support.get(&node).copied().unwrap_or(0) as f32
                / (2 * STRONG_PAIR) as f32)
                .min(1.0);
            let placement = if provisional { PROVISIONAL } else { 1.0 };
            RoadNode {
                node,
                samples,
                origin: o,
                a: at(-half),
                b: at(half),
                confidence: placement * (0.5 * seen + 0.5 * linked),
                provisional,
                measured: has_edges.contains(&node),
            }
        })
        .collect();
    nodes.sort_by_key(|n| n.node);
    let confidence = if nodes.is_empty() {
        0.0
    } else {
        nodes.iter().map(|n| n.confidence).sum::<f32>() / nodes.len() as f32
    };
    RoadMap {
        track,
        matches: totals.matches,
        k,
        nodes,
        links,
        confidence,
        report,
    }
}

/// Longest alternate route considered when finding shortcuts, in links. A
/// frame can skip a few short nodes, but not go around the loop: without the
/// limit every edge of a strongly connected loop has a long way round.
const MAX_SHORTCUT_LINKS: usize = 6;

/// Removes links that do not belong to a road route: skipped-node shortcuts,
/// weak cross transitions between overlapping roads, reversed edges and
/// dangling paths that never rejoin the road.
fn prune_links(links: &mut Vec<(u16, u16, u32)>, centres: &HashMap<u16, [f32; 2]>) {
    // Both directions between the same nodes: a one-way track cannot use
    // both. A clearly stronger direction keeps its link; otherwise both are
    // cross-talk between overlapping routes.
    let weights: HashMap<(u16, u16), u32> = links.iter().map(|&(a, b, w)| ((a, b), w)).collect();
    let mut both = HashSet::new();
    for &(a, b, w) in links.iter() {
        if a >= b {
            continue;
        }
        let Some(&reverse) = weights.get(&(b, a)) else {
            continue;
        };
        let (high, low) = (w.max(reverse), w.min(reverse));
        if high > low.saturating_mul(2) {
            if w > reverse {
                both.insert((b, a));
            } else if reverse > w {
                both.insert((a, b));
            }
        } else {
            both.insert((a, b));
            both.insert((b, a));
        }
    }
    links.retain(|(a, b, _)| !both.contains(&(*a, *b)));

    loop {
        let adjacency = adjacency(links);
        // A shortcut skipped over one or more short nodes: either the
        // alternate route is a smooth continuation of the same road, or the
        // shortcut has much less support than the road it cuts across.
        let mut remove = None;
        for i in 0..links.len() {
            let (a, b, w) = links[i];
            let Some(alt) = shortest_alt(links, &adjacency, a, b, i) else {
                continue;
            };
            let metrics = shortcut_metrics(links, &alt, centres, a, b);
            let max_support = alt.iter().map(|&j| links[j].2).max().unwrap_or(0);
            let smooth = metrics.ratio <= 1.05 && metrics.turn <= 45.0 && metrics.dev <= 4.0;
            let weaker = u64::from(w) * 2 <= u64::from(max_support);
            if smooth || weaker {
                remove = Some(i);
                break;
            }
        }
        if let Some(i) = remove {
            links.remove(i);
            continue;
        }

        // A detour's path edge with far less support than the direct road
        // edge is a cross transition between two overlapping routes.
        let mut changed = false;
        for i in 0..links.len() {
            let (a, b, w) = links[i];
            let Some(alt) = shortest_alt(links, &adjacency, a, b, i) else {
                continue;
            };
            let Some((weakest, weak_edge)) = alt
                .iter()
                .map(|&j| (links[j].2, j))
                .min_by_key(|&(support, _)| support)
            else {
                continue;
            };
            if u64::from(weakest) * 2 < u64::from(w) {
                links.remove(weak_edge);
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }

        // A weak cross link with stronger routes continuing both before and
        // after it is a transition between overlapping routes, not a fork.
        let mut remove = None;
        for i in 0..links.len() {
            let (a, b, w) = links[i];
            let before = links
                .iter()
                .enumerate()
                .filter(|&(j, &(x, _, _))| j != i && x == a)
                .map(|(_, &(_, _, n))| n)
                .max()
                .unwrap_or(0);
            let after = links
                .iter()
                .enumerate()
                .filter(|&(j, &(_, y, _))| j != i && y == b)
                .map(|(_, &(_, _, n))| n)
                .max()
                .unwrap_or(0);
            if before >= w.saturating_mul(2) && after >= w.saturating_mul(2) {
                remove = Some(i);
                break;
            }
        }
        if let Some(i) = remove {
            links.remove(i);
            continue;
        }
        break;
    }

    // Only keep the largest closed network: a spur that leaves the road and
    // never rejoins is not a route-change branch.
    let main = largest_scc(links);
    if main.len() > 1 {
        links.retain(|(a, b, _)| main.contains(a) && main.contains(b));
    }
}

fn adjacency(links: &[(u16, u16, u32)]) -> HashMap<u16, Vec<usize>> {
    let mut from: HashMap<u16, Vec<usize>> = HashMap::new();
    for (i, &(a, _, _)) in links.iter().enumerate() {
        from.entry(a).or_default().push(i);
    }
    from
}

/// The shortest alternate path from `a` to `b`, excluding link `skip`, up to
/// `MAX_SHORTCUT_LINKS` edges, as edge indices.
fn shortest_alt(
    links: &[(u16, u16, u32)],
    from: &HashMap<u16, Vec<usize>>,
    a: u16,
    b: u16,
    skip: usize,
) -> Option<Vec<usize>> {
    let mut seen = HashSet::from([a]);
    let mut queue = VecDeque::from([(a, Vec::new())]);
    while let Some((node, path)) = queue.pop_front() {
        if path.len() >= MAX_SHORTCUT_LINKS {
            continue;
        }
        for &edge in from.get(&node).into_iter().flatten() {
            if edge == skip {
                continue;
            }
            let next = links[edge].1;
            let mut next_path = path.clone();
            next_path.push(edge);
            if next == b {
                return Some(next_path);
            }
            if seen.insert(next) {
                queue.push_back((next, next_path));
            }
        }
    }
    None
}

struct ShortcutMetrics {
    ratio: f32,
    turn: f32,
    dev: f32,
}

fn shortcut_metrics(
    links: &[(u16, u16, u32)],
    alt: &[usize],
    centres: &HashMap<u16, [f32; 2]>,
    a: u16,
    b: u16,
) -> ShortcutMetrics {
    let ca = centres[&a];
    let cb = centres[&b];
    let direct = [cb[0] - ca[0], cb[1] - ca[1]];
    let direct_len = (direct[0] * direct[0] + direct[1] * direct[1]).sqrt();
    let mut total = 0.0f32;
    let mut max_turn = 0.0f32;
    let mut dev = 0.0f32;
    let mut previous: Option<([f32; 2], f32)> = None;
    for (i, &edge) in alt.iter().enumerate() {
        let start = centres[&links[edge].0];
        let end = centres[&links[edge].1];
        let segment = [end[0] - start[0], end[1] - start[1]];
        let length = (segment[0] * segment[0] + segment[1] * segment[1]).sqrt();
        total += length;
        if let Some((prev, prev_len)) = previous {
            if length > 1e-3 && prev_len > 1e-3 {
                let cos = ((prev[0] * segment[0] + prev[1] * segment[1]) / (prev_len * length))
                    .clamp(-1.0, 1.0);
                max_turn = max_turn.max(cos.acos().to_degrees());
            }
        }
        previous = Some((segment, length));
        if i + 1 < alt.len() && direct_len > 0.0 {
            let rx = end[0] - ca[0];
            let rz = end[1] - ca[1];
            dev = dev.max((rx * direct[1] - rz * direct[0]).abs() / direct_len);
        }
    }
    ShortcutMetrics {
        ratio: if direct_len > 0.0 {
            total / direct_len
        } else {
            0.0
        },
        turn: max_turn,
        dev,
    }
}

fn visit_order(
    node: u16,
    adj: &HashMap<u16, Vec<u16>>,
    seen: &mut HashSet<u16>,
    order: &mut Vec<u16>,
) {
    seen.insert(node);
    for &next in adj.get(&node).into_iter().flatten() {
        if !seen.contains(&next) {
            visit_order(next, adj, seen, order);
        }
    }
    order.push(node);
}

fn collect_component(
    node: u16,
    adj: &HashMap<u16, Vec<u16>>,
    seen: &mut HashSet<u16>,
    component: &mut Vec<u16>,
) {
    seen.insert(node);
    component.push(node);
    for &next in adj.get(&node).into_iter().flatten() {
        if !seen.contains(&next) {
            collect_component(next, adj, seen, component);
        }
    }
}

/// The nodes of the largest strongly connected component of the link graph.
fn largest_scc(links: &[(u16, u16, u32)]) -> HashSet<u16> {
    let mut adj: HashMap<u16, Vec<u16>> = HashMap::new();
    let mut rev: HashMap<u16, Vec<u16>> = HashMap::new();
    let mut nodes = HashSet::new();
    for &(a, b, _) in links {
        adj.entry(a).or_default().push(b);
        rev.entry(b).or_default().push(a);
        nodes.insert(a);
        nodes.insert(b);
    }
    let mut seen = HashSet::new();
    let mut order = Vec::new();
    for &node in &nodes {
        if !seen.contains(&node) {
            visit_order(node, &adj, &mut seen, &mut order);
        }
    }
    let mut seen = HashSet::new();
    let mut best = HashSet::new();
    for &node in order.iter().rev() {
        if seen.contains(&node) {
            continue;
        }
        let mut component = Vec::new();
        collect_component(node, &rev, &mut seen, &mut component);
        if component.len() > best.len() {
            best = component.into_iter().collect();
        }
    }
    best
}

/// The most crossed link into each node and out of each node.
fn through_links(links: &[(u16, u16, u32)]) -> ThroughLinks {
    let mut before: HashMap<u16, (u16, u32)> = HashMap::new();
    let mut after: HashMap<u16, (u16, u32)> = HashMap::new();
    for &(a, b, n) in links {
        if before.get(&b).is_none_or(|&(_, m)| n > m) {
            before.insert(b, (a, n));
        }
        if after.get(&a).is_none_or(|&(_, m)| n > m) {
            after.insert(a, (b, n));
        }
    }
    (before, after)
}

/// A node's lateral edges (relative to its tile origin), mean longitudinal
/// offset and mean height above it, from its position cells: within the
/// busiest group of cells with no empty gap of STRAY_GAP across the road (a
/// barrier splits the roads), the outermost lateral offsets EDGE_HITS
/// positions reach from each side, widened by HALF_CAR (the positions are car
/// centres).
fn edges(
    cells: &[(i16, i16, u32, f32)],
    heading: [f32; 2],
    side: [f32; 2],
) -> Option<(f32, f32, f32, f32)> {
    // (lateral offset, hits, height sum, weighted longitudinal offset)
    let mut lateral: Vec<(f32, u32, f32, f32)> = cells
        .iter()
        .map(|&(cx, cz, hits, y_sum)| {
            let x = (f32::from(cx) + 0.5) * CELL;
            let z = (f32::from(cz) + 0.5) * CELL;
            let lat = x * side[0] + z * side[1];
            let along = x * heading[0] + z * heading[1];
            (lat, hits, y_sum, along * hits as f32)
        })
        .collect();
    lateral.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut best: &[(f32, u32, f32, f32)] = &[];
    let mut best_hits = 0;
    let mut start = 0;
    for i in 1..=lateral.len() {
        if i == lateral.len() || lateral[i].0 - lateral[i - 1].0 >= STRAY_GAP {
            let group = &lateral[start..i];
            let hits: u32 = group.iter().map(|c| c.1).sum();
            if hits > best_hits {
                best = group;
                best_hits = hits;
            }
            start = i;
        }
    }
    if best.is_empty() {
        return None;
    }
    let edge_hits = EDGE_HITS.min((best_hits / 2).max(1));
    let reach = |cells: &mut dyn Iterator<Item = &(f32, u32, f32, f32)>| {
        let mut seen = 0;
        let mut last = None;
        for c in cells {
            seen += c.1;
            last = Some(c.0);
            if seen >= edge_hits {
                break;
            }
        }
        last
    };
    let lo = reach(&mut best.iter())? - HALF_CAR;
    let hi = reach(&mut best.iter().rev())? + HALF_CAR;
    let y = best.iter().map(|c| c.2).sum::<f32>() / best_hits as f32;
    let along = best.iter().map(|c| c.3).sum::<f32>() / best_hits as f32;
    Some((lo, hi, along, y))
}

/// Evens out each node's half width and height with its through neighbours
/// (the most crossed link in and out), a 1-2-1 blend done SMOOTH_PASSES
/// times: the width no longer jumps from node to node, and at a split the
/// other road is never blended in. The centre in the ground plane stays where
/// the cars were measured: blending positions across a turn would cut the
/// corner and pull an off-road tile origin back toward the chord.
fn smooth(measured: &mut HashMap<u16, Measured>, links: &[(u16, u16, u32)]) {
    let (before, after) = through_links(links);
    for _ in 0..SMOOTH_PASSES {
        let mut new = Vec::new();
        for (&node, &(_, _, centre, half)) in measured.iter() {
            let near: Vec<_> = [before.get(&node), after.get(&node)]
                .into_iter()
                .flatten()
                .filter_map(|(n, _)| measured.get(n))
                .collect();
            if near.is_empty() {
                continue;
            }
            let w = 2.0 + near.len() as f32;
            let y = (2.0 * centre[1] + near.iter().map(|n| n.2[1]).sum::<f32>()) / w;
            let centre = [centre[0], y, centre[2]];
            let half = (2.0 * half + near.iter().map(|n| n.3).sum::<f32>()) / w;
            new.push((node, centre, half));
        }
        for (node, centre, half) in new {
            let m = measured.get_mut(&node).unwrap();
            (m.2, m.3) = (centre, half);
        }
    }
}

/// One job at a time: two matches ending together would otherwise build the
/// same track's map twice at once.
static JOB: Mutex<()> = Mutex::new(());

/// After a match is stored: folds every replay not folded yet (this match's,
/// and any a restart or failure left behind) and rebuilds those tracks'
/// maps, on its own thread so the race tunnel never waits for it.
pub fn after_match(accounts: Arc<dyn Accounts>, replay_dir: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("roads".into())
        .spawn(move || {
            if let Err(error) = update(accounts.as_ref(), &replay_dir) {
                log_warn!("Road map: {error}");
            }
        });
    if let Err(error) = spawned {
        log_warn!("Road map: could not start the job: {error}");
    }
}

/// Folds every unfolded replay and rebuilds the tracks they were on; the
/// tracks rebuilt.
pub fn update(accounts: &dyn Accounts, replay_dir: &Path) -> Result<Vec<i16>, String> {
    let _job = JOB.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut tracks = Vec::new();
    for (id, track) in accounts.road_unfolded()? {
        let Some(row) = accounts.match_replay(id)? else {
            continue;
        };
        if row.file.contains(['/', '\\']) || row.file.contains("..") {
            continue;
        }
        let replay = match crate::replay::read(&replay_dir.join(&row.file)) {
            Ok(replay) => replay,
            Err(error) => {
                log_warn!("Road map: match {id}: {error}");
                continue;
            }
        };
        // Only races with a full lap feed the map (see
        // `has_full_lap`). Mark a skipped match counted with empty
        // totals so later updates do not retry it.
        if !has_full_lap(&replay) {
            accounts.road_fold(id, track, &Totals::default())?;
            log_info!(
                "Road map: match {id} (track {track}) not folded: no car completed a full lap"
            );
            continue;
        }
        let totals = fold(&replay);
        if accounts.road_fold(id, track, &totals)? {
            log_info!(
                "Road map: folded match {id} (track {track}): {} cells, {} node pairs",
                totals.cells.len(),
                totals.crossings.len()
            );
            if !tracks.contains(&track) {
                tracks.push(track);
            }
        }
    }
    for &track in &tracks {
        rebuild(accounts, track)?;
        // A road map is useful for drawing even without a drive profile; the
        // profile is best-effort until recorded speed data exists.
        if let Err(error) = crate::standin_drive::rebuild(accounts, track, replay_dir) {
            log_warn!("Drive profile: track {track}: {error}");
        }
    }
    Ok(tracks)
}

/// Builds a track's map from its totals and stores it.
pub fn rebuild(accounts: &dyn Accounts, track: i16) -> Result<RoadMap, String> {
    let map = build(track, &accounts.road_totals(track)?);
    let json = serde_json::to_string(&map).map_err(|e| e.to_string())?;
    accounts.road_map_save(track, &json)?;
    log_info!(
        "Road map: track {track} from {} matches: {} nodes, {} links, {} pairs dropped, {} nodes unplaced",
        map.matches,
        map.nodes.len(),
        map.links.len(),
        map.report.pairs_dropped,
        map.report.unplaced
    );
    Ok(map)
}

/// Where a live build pins its frame: the track's own anchor when it has one
/// (`None` here, `build_with_anchor` uses it), else the most-crossed node of
/// the already-folded totals, else the first node this race crossed. The
/// middle case is stable because the folded totals only change when a match
/// ends, never during this one.
pub fn live_anchor(
    track: i16,
    persisted: &Totals,
    race_anchor: Option<u16>,
) -> Option<(u16, [f32; 3])> {
    if anchor(track).is_some() {
        return None;
    }
    if !persisted.crossings.is_empty() {
        let mut count: HashMap<u16, u64> = HashMap::new();
        for (&(a, b), (total, _)) in &persisted.crossings {
            *count.entry(a).or_default() += total;
            *count.entry(b).or_default() += total;
        }
        if let Some((node, _)) = count
            .into_iter()
            .max_by_key(|&(node, n)| (n, std::cmp::Reverse(node)))
        {
            return Some((node, [0.0; 3]));
        }
    }
    race_anchor.map(|node| (node, [0.0; 3]))
}

/// Builds the road map of a match still under way, from the folded totals
/// plus this race so far, on its own thread, and publishes it to the live
/// hub. The race's own totals are never folded into the database: when the
/// match ends, the usual `after_match` fold takes over. Partial maps are
/// provisional in exactly the way a one-match map is (`extend`, per-node
/// confidence), so an unknown track grows its first map during its first
/// race.
pub fn live_after_frames(
    accounts: Arc<dyn Accounts>,
    hub: Arc<crate::live::LiveHub>,
    match_id: Uuid,
    track: i16,
    partial: Replay,
    race_anchor: Option<u16>,
    at_seq: u64,
) {
    let hub_thread = Arc::clone(&hub);
    let spawned = std::thread::Builder::new()
        .name("live-roads".into())
        .spawn(move || {
            let hub = hub_thread;
            let built = (|| -> Result<(), String> {
                let persisted = accounts.road_totals(track)?;
                let anchor = live_anchor(track, &persisted, race_anchor);
                let mut totals = persisted;
                totals.add(&fold(&partial));
                let map = build_with_anchor(track, &totals, anchor);
                let json = serde_json::to_string(&map).map_err(|e| e.to_string())?;
                hub.set_roads(match_id, json, at_seq);
                Ok(())
            })();
            if let Err(error) = built {
                log_warn!("Live road map: match {match_id}: {error}");
                hub.clear_roads_building(match_id);
            }
        });
    if let Err(error) = spawned {
        log_warn!("Live road map: could not start the job: {error}");
        hub.clear_roads_building(match_id);
    }
}

/// Car updates from a race CSV (`splitsecpclive replay`, or the overlay's
/// telemetry log through `log_to_csv.py`), for building a map from files.
pub fn read_csv(text: &str) -> Result<Replay, String> {
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next().ok_or("empty CSV")?.split(',').collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or(format!("no {name} column"))
    };
    let [t, sender, car, x, y, z, place, extra, clock, vx, vy, vz] = [
        "time_ms", "sender", "car", "x", "y", "z", "place", "extra", "clock", "vx", "vy", "vz",
    ]
    .map(column);
    let (t, sender, car, x, y, z, place, extra, clock, vx, vy, vz) = (
        t?, sender?, car?, x?, y?, z?, place?, extra?, clock?, vx?, vy?, vz?,
    );
    let mut frames = Vec::new();
    for line in lines {
        let f: Vec<&str> = line.split(',').collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok());
        let (Some(time), Some(px), Some(py), Some(pz), Some(pl), Some(ex), Some(cl)) = (
            num(t),
            num(x),
            num(y),
            num(z),
            num(place),
            num(extra),
            num(clock),
        ) else {
            continue;
        };
        frames.push(Frame {
            time_ms: time as u32,
            // A telemetry log names its car by name, not a number: hash it.
            sender: f
                .get(sender)
                .map(|s| s.parse().unwrap_or_else(|_| hash(s)))
                .unwrap_or(0),
            object: f
                .get(car)
                .map(|s| s.parse().unwrap_or_else(|_| hash(s)))
                .unwrap_or(0),
            position: [px as f32, py as f32, pz as f32],
            velocity: [num(vx), num(vy), num(vz)].map(|v| v.unwrap_or(f64::NAN) as f32),
            clock: cl as u16,
            steering: 0,
            place: pl as u8,
            extra: ex as u8,
        });
    }
    Ok(Replay {
        match_id: Uuid::nil(),
        players: Vec::new(),
        cell: 0.0,
        frames,
        events: Vec::new(),
        cars: Vec::new(),
        models: HashMap::new(),
    })
}

fn hash(s: &str) -> u32 {
    s.bytes().fold(2_166_136_261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16_777_619)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(
        object: u32,
        time_ms: u32,
        node: u16,
        position: [f32; 3],
        velocity: [f32; 3],
    ) -> Frame {
        Frame {
            time_ms,
            sender: 1,
            object,
            position,
            velocity,
            clock: (time_ms & 0x7FFF) as u16,
            steering: 0,
            place: (node & 0xFF) as u8,
            extra: (node >> 8) as u8,
        }
    }

    /// Cars driving along +x through nodes 100 m apart, at 20 m/s, each in
    /// its own lane; positions are local to the node they are on.
    fn straight(lanes: &[f32], nodes: u16) -> Replay {
        let mut frames = Vec::new();
        for (car, &lane) in lanes.iter().enumerate() {
            for step in 0..(nodes as u32 * 20) {
                let t = step * 250;
                let world_x = step as f32 * 5.0;
                let node = (world_x / 100.0) as u16;
                if node >= nodes {
                    break;
                }
                let local = [world_x - f32::from(node) * 100.0, 0.0, lane];
                frames.push(frame(
                    car as u32 + 1,
                    t + 1000,
                    53 + node,
                    local,
                    [20.0, 0.0, 0.0],
                ));
            }
        }
        Replay {
            match_id: Uuid::from_u128(1),
            players: Vec::new(),
            cell: 0.0,
            frames,
            events: Vec::new(),
            cars: Vec::new(),
            models: HashMap::new(),
        }
    }

    /// One car per node list, one frame per node, 100 ms apart.
    fn node_runs(runs: &[Vec<u16>]) -> Replay {
        let mut frames = Vec::new();
        for (car, run) in runs.iter().enumerate() {
            for (step, &node) in run.iter().enumerate() {
                let t = (step as u32) * 100 + 1000;
                frames.push(frame(
                    car as u32 + 1,
                    t,
                    node,
                    [0.0, 0.0, 0.0],
                    [20.0, 0.0, 0.0],
                ));
            }
        }
        Replay {
            match_id: Uuid::from_u128(1),
            players: Vec::new(),
            cell: 0.0,
            frames,
            events: Vec::new(),
            cars: Vec::new(),
            models: HashMap::new(),
        }
    }

    #[test]
    fn a_repeated_node_after_a_long_loop_is_a_full_lap() {
        let mut run: Vec<u16> = (200..330).collect();
        run.push(200);
        assert!(has_full_lap(&node_runs(&[run])));
    }

    #[test]
    fn a_partial_traversal_is_not_a_full_lap() {
        // Fixed-timer races can end mid-lap: no repeated node.
        let run: Vec<u16> = (200..260).collect();
        assert!(!has_full_lap(&node_runs(&[run])));
        // Repeating a node after only a few nodes (backing up,
        // respawning) is not a lap either.
        let mut run: Vec<u16> = (200..212).collect();
        run.push(200);
        assert!(!has_full_lap(&node_runs(&[run])));
    }

    #[test]
    fn any_car_completing_a_lap_counts() {
        let partial: Vec<u16> = (200..260).collect();
        let mut lap: Vec<u16> = (300..430).collect();
        lap.push(300);
        assert!(has_full_lap(&node_runs(&[partial, lap])));
    }

    #[test]
    fn places_nodes_and_finds_edges() {
        let lanes: Vec<f32> = (0..9).map(|i| -4.0 + i as f32).collect();
        let totals = fold(&straight(&lanes, 5));
        let map = build(4, &totals);
        assert_eq!(map.nodes.len(), 5);
        let second = map.nodes.iter().find(|n| n.node == 54).unwrap();
        // node 54 sits 100 m along +x from the anchor (node 53)
        assert!(
            (second.origin[0] - (-8.76 + 100.0)).abs() < 0.01,
            "{:?}",
            second.origin
        );
        assert!((second.origin[2] - -6.04).abs() < 0.01);
        // lanes -4..4 plus half a car, cell centres within half a cell
        let width = distance(second.a, second.b);
        assert!((width - 10.0).abs() < 1.0, "width {width}");
        assert_eq!(map.links.iter().filter(|l| l.0 + 1 == l.1).count(), 4);
    }

    #[test]
    fn one_car_one_pass_draws_a_provisional_road() {
        let totals = fold(&straight(&[0.0], 5));
        let map = build(4, &totals);
        assert_eq!(map.nodes.len(), 5);
        assert_eq!(map.links.len(), 4);
        let third = map.nodes.iter().find(|n| n.node == 55).unwrap();
        assert!(
            (third.origin[0] - (-8.76 + 200.0)).abs() < 0.5,
            "{:?}",
            third.origin
        );
        assert!(third.provisional && map.report.provisional >= 3);
        assert!(
            map.confidence > 0.0 && map.confidence < 0.6,
            "{}",
            map.confidence
        );
    }

    #[test]
    fn confidence_grows_with_more_races() {
        let mut totals = fold(&straight(&[0.0], 5));
        let first = build(4, &totals);
        for lane in [-3.0, 3.0, -1.0, 1.0] {
            totals.add(&fold(&straight(&[lane], 5)));
        }
        let later = build(4, &totals);
        assert!(later.confidence > first.confidence + 0.3);
        assert_eq!(later.report.provisional, 0);
        assert!(later.nodes.iter().all(|n| n.measured && !n.provisional));
    }

    #[test]
    fn more_races_only_widen() {
        let mut totals = fold(&straight(&[-2.0, 0.0, 2.0], 4));
        let narrow = build(4, &totals).nodes[1].clone();
        // an edge run 2 m further out, next to the driven road
        totals.add(&fold(&straight(&[0.0, 4.0], 4)));
        let wide = build(4, &totals).nodes[1].clone();
        assert!(distance(wide.a, wide.b) > distance(narrow.a, narrow.b) + 1.5);
        // and racing down the middle again never narrows it
        totals.add(&fold(&straight(&[0.0, 0.0, 0.0], 4)));
        let again = build(4, &totals).nodes[1].clone();
        assert!(distance(again.a, again.b) >= distance(wide.a, wide.b) - 0.01);
    }

    #[test]
    fn strays_across_a_barrier_are_ignored() {
        let mut replay = straight(&[-2.0, 0.0, 2.0, -2.0, 0.0, 2.0], 4);
        // one car keyed to this road's nodes while 10 m over, beyond a barrier
        replay
            .frames
            .extend(straight(&[12.0], 4).frames.into_iter().map(|mut f| {
                f.object = 99;
                f
            }));
        let map = build(4, &fold(&replay));
        let node = &map.nodes[1];
        assert!(distance(node.a, node.b) < 8.0, "{node:?}");
    }

    #[test]
    fn wrecked_cars_are_left_out() {
        let mut replay = straight(&[0.0], 2);
        replay.cars.push(crate::replay::Car {
            number: 0,
            object: 1,
            sender: 1,
            driver: None,
            ai: false,
        });
        replay.events.push(crate::replay::Event {
            time_ms: 0,
            event: RaceEvent::Wreck { car: 0 },
        });
        replay.events.push(crate::replay::Event {
            time_ms: 100_000,
            event: RaceEvent::Reset { car: 0 },
        });
        let totals = fold(&replay);
        assert!(totals.cells.is_empty() && totals.crossings.is_empty());
    }

    #[test]
    fn crossings_round_trip_as_bytes() {
        let c = Crossing {
            offset: [1.0, -2.5, 3.25],
            motion: [0.5, 0.0, -7.0],
        };
        assert_eq!(Crossing::from_bytes(&c.to_bytes()), vec![c]);
    }

    #[test]
    fn calibrates_each_sender_separately() {
        // Two machines report the same true 5 m steps with different velocity
        // scales: sender 1 says 20 m/s, sender 2 says 10 m/s.
        let mut replay = straight(&[0.0, 0.0], 5);
        for frame in &mut replay.frames {
            if frame.object == 2 {
                frame.sender = 2;
                frame.velocity = [10.0, 0.0, 0.0];
            }
        }
        let map = build(4, &fold(&replay));
        assert_eq!(map.nodes.len(), 5);
        assert_eq!(map.links.len(), 4);
        let second = map.nodes.iter().find(|n| n.node == 54).unwrap();
        assert!(
            (second.origin[0] - (-8.76 + 100.0)).abs() < 0.01,
            "{:?}",
            second.origin
        );
        assert!((second.origin[2] - -6.04).abs() < 0.01);
    }

    #[test]
    fn a_short_track_counts_a_lap() {
        let mut lap: Vec<u16> = (300..370).collect();
        lap.push(300);
        assert!(has_full_lap(&node_runs(&[lap])));
        let mut partial: Vec<u16> = (300..355).collect();
        partial.push(300);
        assert!(!has_full_lap(&node_runs(&[partial])));
    }

    #[test]
    fn pruning_drops_bidirectional_pairs_and_weak_reverses() {
        let centres = HashMap::from([
            (0, [0.0, 0.0]),
            (1, [10.0, 0.0]),
            (2, [10.0, 10.0]),
            (3, [0.0, 10.0]),
            (4, [20.0, 10.0]),
            (5, [20.0, 0.0]),
        ]);
        let mut links = vec![
            (0, 1, 10),
            (1, 2, 10),
            (2, 3, 10),
            (3, 0, 10),
            (2, 4, 10),
            (4, 3, 10),
            (4, 2, 2), // clearly weaker reverse: dropped
            (2, 5, 3),
            (5, 2, 3), // balanced reverse pair: both dropped
        ];
        prune_links(&mut links, &centres);
        links.sort_unstable();
        assert_eq!(
            links,
            vec![
                (0, 1, 10),
                (1, 2, 10),
                (2, 3, 10),
                (2, 4, 10),
                (3, 0, 10),
                (4, 3, 10),
            ]
        );
    }

    #[test]
    fn pruning_drops_weak_cross_links_between_overlapping_routes() {
        // A ring of ten nodes with one weak chord that is not a shortcut within
        // MAX_SHORTCUT_LINKS, but has stronger routes continuing before and after.
        let centres: HashMap<u16, [f32; 2]> = (0..10)
            .map(|i| {
                let angle = i as f32 * std::f32::consts::TAU / 10.0;
                (i, [40.0 * angle.cos(), 40.0 * angle.sin()])
            })
            .collect();
        let mut links: Vec<(u16, u16, u32)> = (0..10).map(|i| (i, (i + 1) % 10, 20)).collect();
        links.push((1, 8, 2)); // weak cross transition between both sides of the ring
        prune_links(&mut links, &centres);
        links.sort_unstable();
        let expected: Vec<(u16, u16, u32)> = (0..10).map(|i| (i, (i + 1) % 10, 20)).collect();
        let mut expected = expected;
        expected.sort_unstable();
        assert_eq!(links, expected);
    }

    #[test]
    fn pruning_keeps_routes_and_drops_shortcuts_and_spurs() {
        let centres = HashMap::from([
            (0, [0.0, 0.0]),
            (1, [10.0, 0.0]),
            (2, [20.0, 0.0]),
            (3, [20.0, 10.0]),
            (4, [0.0, 10.0]),
            (5, [10.0, 8.0]),
            (7, [30.0, 0.0]),
            (8, [40.0, 0.0]),
        ]);
        let mut links = vec![
            (0, 1, 10),
            (0, 2, 2), // shortcut over 1
            (1, 2, 10),
            (1, 5, 2), // route-change branch 1 -> 5 -> 3
            (2, 1, 1), // reversed noise
            (2, 3, 10),
            (2, 7, 1), // spur that never rejoins
            (3, 4, 10),
            (4, 0, 10),
            (5, 3, 2),
            (7, 8, 1),
        ];
        prune_links(&mut links, &centres);
        links.sort_unstable();
        assert_eq!(
            links,
            vec![
                (0, 1, 10),
                (1, 2, 10),
                (1, 5, 2),
                (2, 3, 10),
                (3, 4, 10),
                (4, 0, 10),
                (5, 3, 2),
            ]
        );
    }
}
