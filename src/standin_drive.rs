//! Recorded track profiles and a closed-loop vehicle model for AI stand-ins.
//!
//! This is the intended replacement for copying the room host's car updates:
//! a stand-in drives its own car from our recorded races instead of puppeting
//! the host. The design and the acceptance plan are in
//! `docs/standin-driving.md`.
//!
//! A profile is compiled from a track's road map (`roads.rs`) plus its recent
//! private replays:
//!
//! * sector geometry: road centre, heading, half width and successor nodes;
//! * recorded speed percentiles for each sector, overall and per recorded
//!   player car model.
//!
//! At runtime [`StandinDrive`] follows the successor graph with a simple
//! kinematic model: it steers toward the next sector's centre, changes speed
//! toward the recorded profile (preferring the stand-in's own car model), and
//! integrates position, heading and yaw rate. It packs the resulting state in
//! the game's 23-byte class-29 form, including physically consistent velocity,
//! angular velocity, orientation and pedal levels so receivers can extrapolate
//! it smoothly. No game AI code is copied; the profile comes from our own
//! recordings.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::accounts::Accounts;
use crate::replay::{Frame, Replay};
use crate::roads::RoadMap;

/// Profile schema version (the JSON stored in `road_drive_profiles`).
pub const PROFILE_VERSION: u32 = 1;
/// At most this many recent replays feed one track's profile.
pub const MAX_PROFILE_REPLAYS: i64 = 32;
/// Speed used when a sector has no recorded samples.
pub const DEFAULT_SPEED: f32 = 30.0;
/// The game's steering byte levels: full left (0) through centre (127) to
/// full right (254). No captured car sent another value.
pub const STEERING: [u8; 15] = [
    0, 18, 36, 54, 73, 91, 109, 127, 145, 163, 181, 200, 218, 236, 254,
];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SpeedProfile {
    pub samples: u32,
    pub p25: f32,
    pub p50: f32,
    pub p85: f32,
    pub p95: f32,
}

impl SpeedProfile {
    fn from_samples(mut samples: Vec<f32>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let count = samples.len().min(u32::MAX as usize) as u32;
        samples.sort_by(f32::total_cmp);
        let at = |fraction: f32| {
            let index = ((samples.len() - 1) as f32 * fraction).round() as usize;
            samples[index]
        };
        Self {
            samples: count,
            p25: at(0.25),
            p50: at(0.50),
            p85: at(0.85),
            p95: at(0.95),
        }
    }

    pub fn target_speed(&self) -> Option<f32> {
        (self.samples > 0 && self.p50.is_finite()).then_some(self.p50)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DriveSector {
    /// The game's track node (`place | extra << 8`).
    pub node: u16,
    /// The node's tile origin, the frame car-state positions are relative to.
    pub origin: [f32; 3],
    /// The measured road centre at this node.
    pub center: [f32; 3],
    /// Unit forward direction in the raw game x/z plane.
    pub heading: [f32; 2],
    /// Half the measured drivable width, metres.
    pub half_width: f32,
    /// Nodes reachable from this one, strongest recorded link first.
    pub successors: Vec<u16>,
    pub overall: SpeedProfile,
    /// Speed percentiles keyed by the player car model the recording carried.
    pub models: BTreeMap<String, SpeedProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DriveProfile {
    pub version: u32,
    pub track: i16,
    pub matches: u32,
    pub sectors: Vec<DriveSector>,
    /// The links power plays open and close (`gates.rs`).
    #[serde(default)]
    pub gates: Vec<crate::gates::Gate>,
}

impl DriveProfile {
    /// The recorded speed for `car_model` in `sector`: the exact model's
    /// recorded median when available, else the overall median scaled gently
    /// by the game's own car rating (if the model is in the rating table).
    pub fn speed_for(&self, sector: &DriveSector, car_model: &str) -> f32 {
        if let Some(speed) = sector
            .models
            .iter()
            .find(|(model, _)| model.eq_ignore_ascii_case(car_model))
            .and_then(|(_, profile)| profile.target_speed())
        {
            return speed;
        }
        let base = sector.overall.target_speed().unwrap_or(DEFAULT_SPEED);
        base * car_speed_scale(car_model)
    }
}

fn car_speed_scale(car_model: &str) -> f32 {
    let rating = crate::aidrivers::rating(car_model)
        .unwrap_or(0.5)
        .clamp(0.0, 1.0);
    0.85 + 0.30 * rating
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
}

fn distance2(a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dz) = (b[0] - a[0], b[1] - a[1]);
    (dx * dx + dz * dz).sqrt()
}

fn normalize2(v: [f32; 2]) -> Option<[f32; 2]> {
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    (len > 1e-4).then(|| [v[0] / len, v[1] / len])
}

/// Safe speed through a turn at `sector` between `previous` and `next`: a
/// conservative share (65%) of the rating's lateral grip limits how fast the
/// turn can be taken, leaving the rest for feedback corrections.
fn corner_speed(
    previous: &DriveSector,
    sector: &DriveSector,
    next: &DriveSector,
    max_lateral: f32,
) -> Option<f32> {
    let into = [
        sector.center[0] - previous.center[0],
        sector.center[2] - previous.center[2],
    ];
    let away = [
        next.center[0] - sector.center[0],
        next.center[2] - sector.center[2],
    ];
    let into_len = (into[0] * into[0] + into[1] * into[1]).sqrt();
    let away_len = (away[0] * away[0] + away[1] * away[1]).sqrt();
    if into_len <= 1e-3 || away_len <= 1e-3 {
        return None;
    }
    let cosine = ((into[0] * away[0] + into[1] * away[1]) / (into_len * away_len)).clamp(-1.0, 1.0);
    let turn = cosine.acos();
    let arc = 0.5 * (into_len + away_len);
    if turn <= 0.02 || arc <= 0.1 {
        return None;
    }
    let radius = (arc / turn).max(1.0);
    Some((max_lateral * 0.65 * radius).sqrt())
}

type MapGeometry = ([f32; 3], [f32; 3], f32, [f32; 2]);

/// Compile a drive profile from a track's road map and recorded races.
/// `matches` counts the replays that actually contributed a sector; the map
/// supplies the geometry and valid nodes.
pub fn build_profile(track: i16, map: &RoadMap, replays: &[Replay]) -> DriveProfile {
    let mut geometry: HashMap<u16, MapGeometry> = HashMap::new();
    for node in &map.nodes {
        let center = [
            (node.a[0] + node.b[0]) * 0.5,
            (node.a[1] + node.b[1]) * 0.5,
            (node.a[2] + node.b[2]) * 0.5,
        ];
        let side = normalize2([node.b[0] - node.a[0], node.b[2] - node.a[2]]);
        let width = distance2([node.a[0], node.a[2]], [node.b[0], node.b[2]]) * 0.5;
        let half = if width.is_finite() && width > 0.5 {
            width
        } else {
            7.0
        };
        let side = side.unwrap_or([1.0, 0.0]);
        geometry.insert(node.node, (node.origin, center, half, side));
    }

    // Links in descending support order per source node.
    let mut outgoing: HashMap<u16, Vec<(u16, u32)>> = HashMap::new();
    let mut incoming: HashMap<u16, Vec<(u16, u32)>> = HashMap::new();
    for &(from, to, weight) in &map.links {
        if from != to && geometry.contains_key(&from) && geometry.contains_key(&to) {
            outgoing.entry(from).or_default().push((to, weight));
            incoming.entry(to).or_default().push((from, weight));
        }
    }
    for links in outgoing.values_mut() {
        links.sort_by_key(|&(to, weight)| (std::cmp::Reverse(weight), to));
    }
    for links in incoming.values_mut() {
        links.sort_by_key(|&(from, weight)| (std::cmp::Reverse(weight), from));
    }

    // Speed samples: per node, overall and per recorded player car model.
    let mut overall: HashMap<u16, Vec<f32>> = HashMap::new();
    let mut per_model: BTreeMap<(u16, String), Vec<f32>> = BTreeMap::new();
    let mut contributing = 0usize;
    for replay in replays {
        let mut replay_contributed = false;
        let mut object_models: HashMap<(u32, u32), String> = HashMap::new();
        for car in &replay.cars {
            if car.driver == Some(car.sender) {
                if let Some(model) = replay.models.get(&car.sender) {
                    object_models.insert((car.sender, car.object), model.clone());
                }
            }
        }
        let mut by_object: HashMap<(u32, u32), Vec<&Frame>> = HashMap::new();
        for frame in &replay.frames {
            if usable(frame) && geometry.contains_key(&node_of(frame)) {
                by_object
                    .entry((frame.sender, frame.object))
                    .or_default()
                    .push(frame);
            }
        }
        for ((sender, object), mut frames) in by_object {
            frames.sort_by_key(|frame| frame.time_ms);
            for pair in frames.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let node = node_of(b);
                if node_of(a) != node {
                    continue;
                }
                let dt = b.time_ms.saturating_sub(a.time_ms) as f32 / 1000.0;
                if !(0.02..=0.75).contains(&dt) {
                    continue;
                }
                let step = [b.position[0] - a.position[0], b.position[2] - a.position[2]];
                let speed = (step[0] * step[0] + step[1] * step[1]).sqrt() / dt;
                if !(1.0..=80.0).contains(&speed) {
                    continue;
                }
                overall.entry(node).or_default().push(speed);
                replay_contributed = true;
                if let Some(model) = object_models.get(&(sender, object)) {
                    per_model
                        .entry((node, model.clone()))
                        .or_default()
                        .push(speed);
                }
            }
        }
        if replay_contributed {
            contributing += 1;
        }
    }

    let mut nodes: Vec<RoadNodeGeometry> = geometry
        .keys()
        .copied()
        .map(|node| RoadNodeGeometry { node })
        .collect();
    nodes.sort_by_key(|n| n.node);

    let mut sectors = Vec::with_capacity(nodes.len());
    for entry in nodes {
        let node = entry.node;
        let (origin, center, half_width, side) = geometry[&node];
        let best_out = outgoing.get(&node).and_then(|links| links.first()).copied();
        let best_in = incoming.get(&node).and_then(|links| links.first()).copied();
        let center2 = [center[0], center[2]];
        let mut sum = [0.0f32, 0.0];
        if let Some((to, _)) = best_out {
            if let Some(dir) = normalize2([
                geometry[&to].1[0] - center[0],
                geometry[&to].1[2] - center[2],
            ]) {
                sum[0] += dir[0];
                sum[1] += dir[1];
            }
        }
        if let Some((from, _)) = best_in {
            if let Some(dir) = normalize2([
                center2[0] - geometry[&from].1[0],
                center2[1] - geometry[&from].1[2],
            ]) {
                sum[0] += dir[0];
                sum[1] += dir[1];
            }
        }
        let heading = normalize2(sum).or_else(|| {
            best_out.and_then(|(to, _)| {
                normalize2([
                    geometry[&to].1[0] - center[0],
                    geometry[&to].1[2] - center[2],
                ])
            })
        });
        let heading = heading.or_else(|| {
            best_in.and_then(|(from, _)| {
                normalize2([
                    center[0] - geometry[&from].1[0],
                    center[2] - geometry[&from].1[2],
                ])
            })
        });
        let heading = heading.unwrap_or([-side[1], side[0]]);

        let successors: Vec<u16> = outgoing
            .get(&node)
            .map(|links| links.iter().map(|&(to, _)| to).collect())
            .unwrap_or_default();
        let mut models = BTreeMap::new();
        for (key, samples) in per_model.iter() {
            if key.0 == node {
                models.insert(key.1.clone(), SpeedProfile::from_samples(samples.clone()));
            }
        }
        let overall = SpeedProfile::from_samples(overall.remove(&node).unwrap_or_default());
        sectors.push(DriveSector {
            node,
            origin,
            center,
            heading,
            half_width,
            successors,
            overall,
            models,
        });
    }

    DriveProfile {
        version: PROFILE_VERSION,
        track,
        matches: contributing.min(u32::MAX as usize) as u32,
        sectors,
        gates: crate::gates::learn(
            &map.links
                .iter()
                .map(|&(a, b, _)| (a, b))
                .collect::<Vec<_>>(),
            replays,
        ),
    }
}

struct RoadNodeGeometry {
    node: u16,
}

/// Rebuild one track's drive profile from its stored road map and latest
/// recorded replays, and save it. Every readable replay contributes the
/// speed samples it has, even a partial lap or a car without a recorded
/// model; the map supplies the route geometry. Returns `Ok(None)` when there
/// is no map or no usable replay to learn from yet.
pub fn rebuild(
    accounts: &dyn Accounts,
    track: i16,
    replay_dir: &Path,
) -> Result<Option<DriveProfile>, String> {
    let Some(map_json) = accounts.road_map(track)? else {
        return Ok(None);
    };
    let map: RoadMap = serde_json::from_str(&map_json)
        .map_err(|error| format!("track {track} road map JSON: {error}"))?;
    let rows = accounts.track_replays(track, MAX_PROFILE_REPLAYS)?;
    let mut replays = Vec::new();
    for (id, file) in rows {
        if file.contains(['/', '\\']) || file.contains("..") {
            log_warn!("Drive profile: track {track} match {id}: unsafe replay file name");
            continue;
        }
        let path = replay_dir.join(&file);
        match crate::replay::read(&path) {
            Ok(replay) => replays.push(replay),
            Err(error) => {
                log_warn!("Drive profile: track {track} match {id}: {error}");
            }
        }
    }
    if replays.is_empty() {
        return Ok(None);
    }
    let profile = build_profile(track, &map, &replays);
    if profile.matches == 0 {
        return Ok(None);
    }
    let json = serde_json::to_string(&profile)
        .map_err(|error| format!("track {track} drive profile JSON: {error}"))?;
    accounts.drive_profile_save(track, &json)?;
    log_info!(
        "Drive profile: track {track} from {} replays: {} sectors, {} with model speed data",
        profile.matches,
        profile.sectors.len(),
        profile
            .sectors
            .iter()
            .filter(|sector| !sector.models.is_empty())
            .count()
    );
    Ok(Some(profile))
}

/// A closed-loop kinematic driver for one stand-in car.
#[derive(Debug, Clone)]
pub struct StandinDrive {
    profile: DriveProfile,
    index: HashMap<u16, usize>,
    sector: usize,
    previous: Option<usize>,
    next: usize,
    world: [f32; 3],
    yaw: f32,
    speed: f32,
    yaw_rate: f32,
    steering_left: f32,
    accel: f32,
    brake: f32,
    lane_fraction: f32,
    car_model: String,
    /// The nodes a player has been on this race, each with when last.
    driven: HashMap<u16, u32>,
    seen: u32,
    /// Where a player last passed nearest each node's mapped centre, by
    /// sector: the map's middle of the road moves there.
    line: HashMap<usize, ([f32; 3], f32)>,
    last_seen: Option<u16>,
    /// Each sector's successors with no road closed.
    all_successors: Vec<Vec<u16>>,
    /// Metres driven since `sector` last changed.
    in_sector: f32,
}

/// A driven car as the server means it, for an overlay to draw
/// (`mapfeed.rs`). Positions are in the road map's frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Intent {
    pub node: u16,
    pub position: [f32; 3],
    /// x and z of the point steered for.
    pub target: [f32; 2],
    pub yaw: f32,
    pub speed: f32,
}

/// Metres a second a car reaches on full throttle, roughly.
const TOP_SPEED: f32 = 50.0;

impl StandinDrive {
    /// Start a stand-in on `profile`. `slot` staggers starting positions and
    /// lane offsets. With `grid`, a car's track node and
    /// position in it, it starts at rest beside that car.
    pub fn new(
        profile: &DriveProfile,
        car_model: &str,
        slot: usize,
        grid: Option<(u16, [f32; 3])>,
    ) -> Option<Self> {
        let sectors = &profile.sectors;
        if sectors.is_empty() {
            return None;
        }
        let index: HashMap<u16, usize> = sectors
            .iter()
            .enumerate()
            .map(|(i, sector)| (sector.node, i))
            .collect();
        let beside = grid.and_then(|(node, local)| Some((*index.get(&node)?, local)));
        let start = beside
            .map(|(sector, _)| sector)
            .or_else(|| {
                sectors.iter().position(|sector| {
                    sector
                        .successors
                        .iter()
                        .any(|next| index.contains_key(next) && *next != sector.node)
                })
            })
            .unwrap_or(0);
        let next = choose_next(profile, &index, start, &HashMap::new()).unwrap_or(start);
        let sector = &sectors[start];
        let next_center = [sectors[next].center[0], sectors[next].center[2]];
        let link = distance2([sector.center[0], sector.center[2]], next_center);
        let link_dir = normalize2([
            next_center[0] - sector.center[0],
            next_center[1] - sector.center[2],
        ])
        .unwrap_or(sector.heading);
        let side = [-link_dir[1], link_dir[0]];
        let along = (4.0 + slot as f32 * 10.0).min((link * 0.6).max(0.0));
        let lane_fraction = if slot.is_multiple_of(2) { -0.28 } else { 0.28 };
        let mut world = [
            sector.center[0] + link_dir[0] * along + side[0] * lane_fraction * sector.half_width,
            sector.center[1],
            sector.center[2] + link_dir[1] * along + side[1] * lane_fraction * sector.half_width,
        ];
        let yaw = link_dir[0].atan2(link_dir[1]);
        let target = profile.speed_for(sector, car_model);
        let mut speed = (target * 0.5).clamp(5.0, 25.0);
        if let Some((_, local)) = beside {
            // Left and right of it in turn, then further out.
            let out = 4.0 * (slot / 2 + 1) as f32 * if slot.is_multiple_of(2) { -1.0 } else { 1.0 };
            world = [
                sector.origin[0] + local[0] + side[0] * out,
                sector.origin[1] + local[1],
                sector.origin[2] + local[2] + side[1] * out,
            ];
            speed = 0.0;
        }
        Some(StandinDrive {
            profile: profile.clone(),
            index,
            sector: start,
            previous: None,
            next,
            world,
            yaw,
            speed,
            yaw_rate: 0.0,
            steering_left: 0.0,
            accel: 0.0,
            brake: 0.0,
            lane_fraction,
            car_model: car_model.to_string(),
            driven: HashMap::new(),
            seen: 0,
            line: HashMap::new(),
            last_seen: None,
            all_successors: profile
                .sectors
                .iter()
                .map(|sector| sector.successors.clone())
                .collect(),
            in_sector: 0.0,
        })
    }

    /// Advance the closed-loop model by `dt` seconds (clamped to 0.5 s).
    /// The controller integrates in fixed 50 ms substeps so its steering and
    /// node-crossing checks behave the same at the stand-in update rate
    /// (~230 ms) as at simulation rate.
    pub fn advance(&mut self, dt: f32) {
        let mut remaining = dt.clamp(0.0, 0.5);
        while remaining > 0.0 {
            let step = remaining.min(0.05);
            self.advance_step(step);
            remaining -= step;
        }
    }

    fn advance_step(&mut self, dt: f32) {
        let dt = dt.clamp(0.0, 0.05);
        if dt <= 0.0 {
            return;
        }
        // Cross the sector boundary when the car is near the next node's
        // centre (within the road corridor). Requiring proximity rather than
        // just passing its plane on an extension stops a car that ran wide
        // from advancing to the next sector far off the road.
        for _ in 0..4 {
            let current = &self.profile.sectors[self.sector];
            let next = &self.profile.sectors[self.next];
            if self.next == self.sector {
                break;
            }
            let segment = [
                next.center[0] - current.center[0],
                next.center[2] - current.center[2],
            ];
            let segment_len = (segment[0] * segment[0] + segment[1] * segment[1]).sqrt();
            let dir = normalize2(segment).unwrap_or(current.heading);
            let rel = [
                self.world[0] - current.center[0],
                self.world[2] - current.center[2],
            ];
            let along = rel[0] * dir[0] + rel[1] * dir[1];
            let side = [-dir[1], dir[0]];
            let lateral = (rel[0] * side[0] + rel[1] * side[1]).abs();
            let corridor = (current.half_width.max(next.half_width) * 1.15 + 1.0).max(4.5);
            // Cross the node plane only near the node (not on its extended
            // ray far off-road), so the corner speed at the node stays in
            // force until the car has actually reached it.
            let passed = along >= segment_len - 0.5
                && along <= segment_len + corridor
                && lateral <= corridor;
            let reached = passed;
            if reached {
                self.previous = Some(self.sector);
                self.sector = self.next;
                self.next = choose_next(&self.profile, &self.index, self.sector, &self.driven)
                    .unwrap_or(self.sector);
                self.in_sector = 0.0;
            } else {
                break;
            }
        }

        let current = &self.profile.sectors[self.sector];
        let target = self.lookahead_target();

        let dx = target[0] - self.world[0];
        let dz = target[1] - self.world[2];
        let desired_yaw = dx.atan2(dz);
        let yaw_error = wrap_angle(desired_yaw - self.yaw);

        let rating = crate::aidrivers::rating(&self.car_model)
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let accel_max = 6.0 + 5.0 * rating;
        let brake_max = 10.0 + 6.0 * rating;
        let max_lateral = 7.0 + 6.0 * rating;
        let max_yaw_rate = (max_lateral / self.speed.max(5.0)).min(2.4);
        let desired_yaw_rate = (yaw_error * 3.0).clamp(-max_yaw_rate, max_yaw_rate);
        let blend = 1.0 - (-5.0 * dt).exp();
        self.yaw_rate += (desired_yaw_rate - self.yaw_rate) * blend;
        self.steering_left = (yaw_error * 1.8).clamp(-1.0, 1.0);

        let target_speed = self.planned_speed(max_lateral, brake_max, yaw_error);
        if self.speed < target_speed {
            let need = ((target_speed - self.speed) / 0.5).clamp(0.0, 1.0);
            self.accel = need;
            self.brake = 0.0;
            self.speed = (self.speed + accel_max * self.accel * dt).min(target_speed);
        } else {
            let need = ((self.speed - target_speed) / 0.5).clamp(0.0, 1.0);
            self.brake = need;
            self.accel = 0.0;
            self.speed = (self.speed - brake_max * self.brake * dt).max(target_speed);
        }

        self.yaw = wrap_angle(self.yaw + self.yaw_rate * dt);
        let forward = [self.yaw.sin(), self.yaw.cos()];
        self.world[0] += forward[0] * self.speed * dt;
        self.world[2] += forward[1] * self.speed * dt;
        self.world[1] = current.center[1];
        self.in_sector += self.speed * dt;
        self.unstick();
    }

    /// Where the car is, which way it is going and what it steers for.
    pub fn intent(&self) -> Intent {
        Intent {
            node: self.profile.sectors[self.sector].node,
            position: self.world,
            target: self.lookahead_target(),
            yaw: self.yaw,
            speed: self.speed,
        }
    }

    /// Puts the car at rest on the route nearest `at`, facing along it.
    /// Where players have been is preferred: the map holds closed branches.
    pub fn place_near(&mut self, at: [f32; 3]) {
        let mut best: Option<(bool, f32, usize, usize, [f32; 2])> = None;
        for (from, sector) in self.profile.sectors.iter().enumerate() {
            let a = [sector.center[0], sector.center[2]];
            for to in sector.successors.iter().filter_map(|n| self.index.get(n)) {
                let b = &self.profile.sectors[*to].center;
                let along = [b[0] - a[0], b[2] - a[1]];
                let length = along[0] * along[0] + along[1] * along[1];
                if length <= 0.0 {
                    continue;
                }
                let t = (((at[0] - a[0]) * along[0] + (at[2] - a[1]) * along[1]) / length)
                    .clamp(0.0, 1.0);
                let point = [a[0] + along[0] * t, a[1] + along[1] * t];
                let apart = (point[0] - at[0]).hypot(point[1] - at[2]);
                let unused = !self.driven.is_empty() && !self.driven.contains_key(&sector.node);
                if best.is_none_or(|(u, d, ..)| (unused, apart) < (u, d)) {
                    best = Some((unused, apart, from, *to, point));
                }
            }
        }
        let Some((_, _, from, to, point)) = best else {
            return;
        };
        let (a, b) = (
            self.profile.sectors[from].center,
            self.profile.sectors[to].center,
        );
        self.previous = None;
        self.sector = from;
        self.next = to;
        self.world = [point[0], a[1], point[1]];
        self.yaw = (b[0] - a[0]).atan2(b[2] - a[2]);
        self.yaw_rate = 0.0;
        self.speed = 0.0;
        self.in_sector = 0.0;
    }

    /// The link being driven, as its two nodes.
    pub fn link(&self) -> (u16, u16) {
        (
            self.profile.sectors[self.sector].node,
            self.profile.sectors[self.next].node,
        )
    }

    /// Keeps the route to the links open once `fired` have been.
    pub fn set_fired(&mut self, fired: &HashSet<crate::gates::Power>) {
        let closed = crate::gates::closed(&self.profile.gates, fired);
        for (sector, all) in self.profile.sectors.iter_mut().zip(&self.all_successors) {
            let node = sector.node;
            sector.successors = all
                .iter()
                .copied()
                .filter(|&next| !closed.contains(&(node, next)))
                .collect();
        }
        if closed.contains(&self.link()) {
            self.next = choose_next(&self.profile, &self.index, self.sector, &self.driven)
                .unwrap_or(self.sector);
        }
    }

    /// A player is on `node`. Where the road forks, the car follows them:
    /// the map holds branches that are closed until a route change.
    pub fn saw_player(&mut self, node: u16, local: [f32; 3]) {
        self.seen += 1;
        self.driven.insert(node, self.seen);
        // The car steers where the player drove: round whatever a power
        // play has since put on the road.
        let Some(&at) = self.index.get(&node) else {
            return;
        };
        if self.last_seen.replace(node) != Some(node) {
            // A new pass replaces the last lap's: the road may have changed.
            if let Some((_, apart)) = self.line.get_mut(&at) {
                *apart = f32::INFINITY;
            }
        }
        let sector = &mut self.profile.sectors[at];
        let mapped = self
            .line
            .get(&at)
            .map_or(sector.center, |(mapped, _)| *mapped);
        let player = [sector.origin[0] + local[0], sector.origin[2] + local[2]];
        let apart = (player[0] - mapped[0]).hypot(player[1] - mapped[2]);
        if self.line.get(&at).is_none_or(|(_, best)| apart < *best) {
            self.line.insert(at, (mapped, apart));
            sector.center = [player[0], mapped[1], player[1]];
            // No lane beside it: that is the line.
            sector.half_width = sector.half_width.min(1.0);
        }
    }

    /// Moves the car `metres` on along its route.
    pub fn skip(&mut self, metres: f32) {
        let mut left = metres;
        for _ in 0..16 {
            let next = self.profile.sectors[self.next].center;
            let ahead = [next[0] - self.world[0], next[2] - self.world[2]];
            let length = ahead[0].hypot(ahead[1]);
            if length > left {
                self.world[0] += ahead[0] * left / length;
                self.world[2] += ahead[1] * left / length;
                self.yaw = ahead[0].atan2(ahead[1]);
                break;
            }
            if self.next == self.sector {
                break;
            }
            left -= length;
            self.world = next;
            self.previous = Some(self.sector);
            self.sector = self.next;
            self.next = choose_next(&self.profile, &self.index, self.sector, &self.driven)
                .unwrap_or(self.sector);
        }
        self.in_sector = 0.0;
    }

    /// A car that overshot a node can circle it for good, never satisfying
    /// the crossing test. Once it has driven far more than the link is long,
    /// put it on the next node.
    fn unstick(&mut self) {
        let current = &self.profile.sectors[self.sector];
        let next = &self.profile.sectors[self.next];
        let segment = [
            next.center[0] - current.center[0],
            next.center[2] - current.center[2],
        ];
        let length = segment[0].hypot(segment[1]);
        if self.next == self.sector || self.in_sector <= length * 2.0 + 60.0 {
            return;
        }
        self.world = next.center;
        self.yaw = segment[0].atan2(segment[1]);
        self.yaw_rate = 0.0;
        self.previous = Some(self.sector);
        self.sector = self.next;
        self.next = choose_next(&self.profile, &self.index, self.sector, &self.driven)
            .unwrap_or(self.sector);
        self.in_sector = 0.0;
    }

    /// Up to eight sectors ahead along the deterministic route, starting with
    /// the current one.
    fn path_ahead(&self) -> Vec<usize> {
        let mut path = vec![self.sector];
        if self.next == self.sector {
            return path;
        }
        path.push(self.next);
        for _ in 0..6 {
            let last = *path.last().expect("path");
            let next = choose_next(&self.profile, &self.index, last, &self.driven).unwrap_or(last);
            if next == last || path.contains(&next) {
                break;
            }
            path.push(next);
        }
        path
    }

    /// Target speed for the current position: the recorded speed for the
    /// current sector, capped by a geometric corner speed at each upcoming
    /// node and by what the brakes can still shed before reaching it. This
    /// makes the car brake for a corner before it crosses the previous node
    /// rather than after.
    fn planned_speed(&self, max_lateral: f32, brake_max: f32, yaw_error: f32) -> f32 {
        let path = self.path_ahead();
        let current = &self.profile.sectors[self.sector];
        let mut target = self.profile.speed_for(current, &self.car_model);
        // After crossing into a sector the car may still be turning through
        // that node; keep the node's corner speed until it has aligned with
        // the next link instead of accelerating into the turn.
        if yaw_error.abs() > 0.1 && self.next != self.sector {
            if let Some(previous) = self.previous {
                if let Some(corner) = corner_speed(
                    &self.profile.sectors[previous],
                    current,
                    &self.profile.sectors[self.next],
                    max_lateral,
                ) {
                    target = target.min(corner);
                }
            }
        }
        let effective_brake = (brake_max * 0.85).max(1.0);
        let mut distance = if path.len() > 1 {
            let next = &self.profile.sectors[path[1]];
            distance2(
                [self.world[0], self.world[2]],
                [next.center[0], next.center[2]],
            )
        } else {
            0.0
        };
        for index in 1..path.len() {
            let sector = &self.profile.sectors[path[index]];
            let mut speed = self.profile.speed_for(sector, &self.car_model);
            if index + 1 < path.len() {
                let previous = &self.profile.sectors[path[index - 1]];
                let next = &self.profile.sectors[path[index + 1]];
                if let Some(corner) = corner_speed(previous, sector, next, max_lateral) {
                    speed = speed.min(corner);
                }
            }
            let allowed = (speed * speed + 2.0 * effective_brake * distance.max(0.0)).sqrt();
            target = target.min(allowed);
            if index + 1 < path.len() {
                let next = &self.profile.sectors[path[index + 1]];
                distance += distance2(
                    [sector.center[0], sector.center[2]],
                    [next.center[0], next.center[2]],
                );
            }
        }
        target *= 1.0 - (yaw_error.abs() / std::f32::consts::FRAC_PI_2).min(1.0) * 0.4;
        target.clamp(4.0, 75.0)
    }

    /// A point a short distance ahead along the successor polyline, projected
    /// from the car's current position. This starts the turn toward the next
    /// link before the node centre is reached, so corners are rounded rather
    /// than overshot (pure-pursuit style).
    fn lookahead_target(&self) -> [f32; 2] {
        let lookahead = (self.speed * 0.6).clamp(8.0, 32.0);
        let mut remaining = lookahead;
        let mut from = self.sector;
        let mut to = self.next;
        for leg in 0..6 {
            let a = &self.profile.sectors[from];
            let b = &self.profile.sectors[to];
            if from == to {
                let side = [-a.heading[1], a.heading[0]];
                let lane = self.lane_fraction * a.half_width;
                return [
                    a.center[0] + a.heading[0] * (remaining + 10.0) + side[0] * lane,
                    a.center[2] + a.heading[1] * (remaining + 10.0) + side[1] * lane,
                ];
            }
            let segment = [b.center[0] - a.center[0], b.center[2] - a.center[2]];
            let segment_len = (segment[0] * segment[0] + segment[1] * segment[1]).sqrt();
            let dir = normalize2(segment).unwrap_or(a.heading);
            let side = [-dir[1], dir[0]];
            let progress = if leg == 0 {
                let rel = [self.world[0] - a.center[0], self.world[2] - a.center[2]];
                (rel[0] * dir[0] + rel[1] * dir[1]).clamp(0.0, segment_len)
            } else {
                0.0
            };
            let available = (segment_len - progress).max(0.0);
            if remaining <= available || leg == 5 {
                let at = progress + remaining.min(available);
                let lane = self.lane_fraction * a.half_width.min(b.half_width);
                return [
                    a.center[0] + dir[0] * at + side[0] * lane,
                    a.center[2] + dir[1] * at + side[1] * lane,
                ];
            }
            remaining -= available;
            from = to;
            to = choose_next(&self.profile, &self.index, from, &self.driven).unwrap_or(from);
        }
        let b = &self.profile.sectors[to];
        [b.center[0], b.center[2]]
    }

    /// The current 23-byte class-29 dataset-1 car state, with `clock` in the
    /// game's 15-bit millisecond field.
    pub fn state(&self, clock: u16) -> [u8; 23] {
        let sector = &self.profile.sectors[self.sector];
        let local = [
            self.world[0] - sector.origin[0],
            self.world[1] - sector.origin[1],
            self.world[2] - sector.origin[2],
        ];
        let forward = [self.yaw.sin(), self.yaw.cos()];
        let velocity = [forward[0] * self.speed, 0.0, forward[1] * self.speed];
        let angular = [0.0, self.yaw_rate, 0.0];
        let mut motion = 0u64;
        for (index, value) in velocity.into_iter().chain(angular).enumerate() {
            motion |= u64::from(tiny_bits(value)) << (10 * index);
        }
        // A game runs our car on from these pedals between updates. Sent
        // only while the model gains speed, a held speed coasted and the car
        // was left behind; full at every speed, it ran past the bends. So a
        // held speed asks for throttle in proportion to it.
        let braking = self.brake >= 1.0;
        let held = (self.speed / TOP_SPEED * 3.0).round().clamp(1.0, 3.0) as u64;
        let accelerate: u64 = if braking {
            0
        } else if self.accel >= 1.0 {
            3
        } else {
            held
        };
        let brake: u64 = if braking { 3 } else { 0 };
        motion |= (accelerate & 3) << 60;
        motion |= (brake & 3) << 62;

        let mut state = [0u8; 23];
        for (index, value) in local.into_iter().enumerate() {
            state[index * 2..index * 2 + 2].copy_from_slice(&half_bits(value).to_le_bytes());
        }
        state[6..14].copy_from_slice(&motion.to_le_bytes());
        let half = self.yaw * 0.5;
        let orientation = quaternion_bits([0.0, half.sin(), 0.0, half.cos()]);
        state[14..18].copy_from_slice(&orientation.to_le_bytes());
        state[18..20].copy_from_slice(&(clock & 0x7FFF).to_le_bytes());
        state[20] = steering_byte(self.steering_left);
        state[21..23].copy_from_slice(&sector.node.to_le_bytes());
        state
    }

    #[cfg(test)]
    pub fn sector_node(&self) -> u16 {
        self.profile.sectors[self.sector].node
    }

    #[cfg(test)]
    pub fn speed(&self) -> f32 {
        self.speed
    }

    #[cfg(test)]
    pub fn world(&self) -> [f32; 3] {
        self.world
    }

    #[cfg(test)]
    pub fn yaw(&self) -> f32 {
        self.yaw
    }
}

fn choose_next(
    profile: &DriveProfile,
    index: &HashMap<u16, usize>,
    sector: usize,
    driven: &HashMap<u16, u32>,
) -> Option<usize> {
    let current = profile.sectors.get(sector)?;
    let valid: Vec<usize> = current
        .successors
        .iter()
        .filter_map(|node| index.get(node).copied())
        .filter(|&next| next != sector)
        .collect();
    if valid.is_empty() {
        // A one-replay road map can carry a reachable node whose outgoing
        // link was never recorded (a dangling end). Continue to the nearest
        // node ahead of the current heading instead of holding the car there.
        let current = profile.sectors.get(sector)?;
        let mut best: Option<(f32, usize)> = None;
        for (index, candidate) in profile.sectors.iter().enumerate() {
            if index == sector {
                continue;
            }
            let dx = candidate.center[0] - current.center[0];
            let dz = candidate.center[2] - current.center[2];
            let distance = (dx * dx + dz * dz).sqrt();
            if !(1.0..=120.0).contains(&distance) {
                continue;
            }
            let dot = (dx / distance) * current.heading[0] + (dz / distance) * current.heading[1];
            if dot < 0.6 {
                continue;
            }
            if best.is_none_or(|(best_distance, _)| distance < best_distance) {
                best = Some((distance, index));
            }
        }
        if let Some((_, index)) = best {
            return Some(index);
        }
        return Some(sector);
    }
    // The branch a player took last; else the most recorded, listed first.
    valid
        .iter()
        .filter_map(|&next| Some((driven.get(&profile.sectors[next].node)?, next)))
        .max()
        .map(|(_, next)| next)
        .or_else(|| valid.first().copied())
}

fn wrap_angle(angle: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let wrapped = (angle + std::f32::consts::PI) % tau;
    let wrapped = if wrapped < 0.0 {
        wrapped + tau
    } else {
        wrapped
    };
    wrapped - std::f32::consts::PI
}

fn steering_byte(left: f32) -> u8 {
    let index = (((1.0 - left.clamp(-1.0, 1.0)) * 0.5) * 14.0).round() as usize;
    STEERING[index.min(STEERING.len() - 1)]
}

/// Half-precision float bits, matching the game's car-state position format.
pub(crate) fn half_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xFF) as i32 - 112;
    if exponent >= 31 {
        return sign | 0x7C00;
    }
    if exponent <= 0 {
        return sign;
    }
    sign | ((exponent as u16) << 10) | (((bits & 0x7F_FFFF) >> 13) as u16)
}

/// The value of a half float, as `half_bits` writes it (subnormals are zero).
pub(crate) fn half_value(half: u16) -> f32 {
    let sign = u32::from(half & 0x8000) << 16;
    let exponent = u32::from(half >> 10) & 31;
    let mantissa = u32::from(half & 0x3FF) << 13;
    let bits = match exponent {
        0 => 0,
        31 => 0x7F80_0000 | mantissa,
        _ => ((exponent + 112) << 23) | mantissa,
    };
    f32::from_bits(sign | bits)
}

/// The game's 10-bit car motion float (sign, 4-bit exponent bias 7, 5-bit
/// mantissa). The encoder truncates/rounds within about 3%, like the game's.
pub(crate) fn tiny_bits(value: f32) -> u16 {
    if value == 0.0 || !value.is_finite() {
        return 0;
    }
    let sign = if value < 0.0 { 0x200 } else { 0 };
    let magnitude = value.abs();
    let mut exponent = magnitude.log2().floor() as i32 + 7;
    if exponent <= 0 {
        return sign;
    }
    if exponent >= 15 {
        return sign | 14 << 5 | 31;
    }
    let scaled = magnitude / 2f32.powi(exponent - 7);
    let mut mantissa = ((scaled - 1.0) * 32.0).round() as i32;
    if mantissa >= 32 {
        exponent += 1;
        mantissa = 0;
        if exponent >= 15 {
            return sign | 14 << 5 | 31;
        }
    }
    sign | ((exponent as u16) << 5) | (mantissa.clamp(0, 31) as u16)
}

/// The game's "smallest three" quaternion packing: bits 0-1 give the largest
/// component, the other three follow as 10-bit values in [-1/sqrt2, +1/sqrt2].
pub(crate) fn quaternion_bits(quaternion: [f32; 4]) -> u32 {
    let mut q = quaternion;
    let mut largest = 0usize;
    for index in 1..4 {
        if q[index].abs() > q[largest].abs() {
            largest = index;
        }
    }
    if q[largest] < 0.0 {
        for value in &mut q {
            *value = -*value;
        }
    }
    let half_sqrt_two = std::f32::consts::FRAC_1_SQRT_2;
    let range = 2.0 * half_sqrt_two;
    let mut out = largest as u32;
    let mut shift = 2u32;
    for (index, value) in q.into_iter().enumerate() {
        if index == largest {
            continue;
        }
        let encoded = (((value + half_sqrt_two) / range).clamp(0.0, 1.0) * 1023.0).round() as u32;
        out |= (encoded & 0x3FF) << shift;
        shift += 10;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raceprotocol;
    use crate::replay::{Car, Replay};
    use crate::roads::{Report, RoadNode};
    use uuid::Uuid;

    fn loop_map_at(size: f32) -> RoadMap {
        let points = [
            (1u16, 0.0f32, 0.0f32),
            (2, size, 0.0),
            (3, size, size),
            (4, 0.0, size),
        ];
        let nodes = points
            .iter()
            .map(|&(node, x, z)| RoadNode {
                node,
                samples: 100,
                origin: [x, 0.0, z],
                a: [x, 0.0, z - 8.0],
                b: [x, 0.0, z + 8.0],
                confidence: 1.0,
                provisional: false,
                measured: true,
            })
            .collect();
        RoadMap {
            track: 4,
            matches: 10,
            k: 1.0,
            nodes,
            links: vec![(1, 2, 10), (2, 3, 10), (3, 4, 10), (4, 1, 10)],
            confidence: 1.0,
            report: Report::default(),
        }
    }

    fn loop_map() -> RoadMap {
        loop_map_at(200.0)
    }

    fn frame(time_ms: u32, sender: u32, object: u32, node: u16, x: f32, z: f32) -> Frame {
        Frame {
            time_ms,
            sender,
            object,
            position: [x, 0.0, z],
            velocity: [0.0, 0.0, 0.0],
            clock: time_ms as u16,
            steering: 127,
            place: node as u8,
            extra: (node >> 8) as u8,
        }
    }

    fn replay_with_speed(model: &str, speed: f32) -> Replay {
        let dt = 0.25f32;
        let step = speed * dt;
        let frames = vec![
            frame(0, 1000, 7, 1, 0.0, 0.0),
            frame(250, 1000, 7, 1, step, 0.0),
            frame(500, 1000, 7, 1, step * 2.0, 0.0),
        ];
        Replay {
            match_id: Uuid::from_u128(1),
            players: vec![1000],
            cell: 0.0,
            frames,
            events: vec![],
            cars: vec![Car {
                number: 0,
                object: 7,
                sender: 1000,
                driver: Some(1000),
                ai: false,
            }],
            models: HashMap::from([(1000, model.to_string())]),
        }
    }

    #[test]
    fn a_profile_records_geometry_sixteen_metre_width_and_per_model_speed() {
        let map = loop_map();
        let replays = [
            replay_with_speed("Supercar_01", 40.0),
            replay_with_speed("Musclecar_01", 25.0),
        ];
        let profile = build_profile(4, &map, &replays);
        assert_eq!(profile.version, PROFILE_VERSION);
        assert_eq!(profile.matches, 2);
        assert_eq!(profile.sectors.len(), 4);
        let first = profile.sectors.iter().find(|s| s.node == 1).unwrap();
        assert!((first.half_width - 8.0).abs() < 0.01);
        assert_eq!(first.successors, vec![2]);
        // Node 1's incoming link is 4 -> 1 and outgoing 1 -> 2, so the
        // averaged heading points roughly diagonal; it must be a unit vector.
        let len =
            (first.heading[0] * first.heading[0] + first.heading[1] * first.heading[1]).sqrt();
        assert!((len - 1.0).abs() < 1e-4);
        let model = first.models.get("Supercar_01").unwrap();
        assert_eq!(model.samples, 2);
        assert!((model.p50 - 40.0).abs() < 1e-3);
        let slower = first.models.get("Musclecar_01").unwrap();
        assert!((slower.p50 - 25.0).abs() < 1e-3);
        assert!(profile.speed_for(first, "Supercar_01") > profile.speed_for(first, "Musclecar_01"));
    }

    #[test]
    fn closed_loop_drive_stays_on_the_road_and_sends_plausible_states() {
        let map = loop_map();
        let replays = [
            replay_with_speed("Supercar_01", 30.0),
            replay_with_speed("Musclecar_01", 22.0),
        ];
        let profile = build_profile(4, &map, &replays);
        let mut drive = StandinDrive::new(&profile, "Supercar_01", 0, None).unwrap();
        let mut nodes = std::collections::HashSet::new();
        nodes.insert(drive.sector_node());
        let mut previous = drive.state(0);
        let mut previous_world = drive.world();
        let mut previous_yaw = drive.yaw();
        let dt = 0.05;
        for step in 0..2400 {
            drive.advance(dt);
            nodes.insert(drive.sector_node());
            let state = drive.state((step * 50) as u16);
            let sector = profile
                .sectors
                .iter()
                .find(|s| s.node == drive.sector_node())
                .unwrap();
            let local_x = raceprotocol::half_to_f32(u16::from_le_bytes([state[0], state[1]]));
            let local_z = raceprotocol::half_to_f32(u16::from_le_bytes([state[4], state[5]]));
            let world = [
                sector.origin[0] + local_x,
                sector.origin[1],
                sector.origin[2] + local_z,
            ];
            assert!(world[0].is_finite() && world[2].is_finite());
            assert!(STEERING.contains(&state[20]), "steering {}", state[20]);
            let node = u16::from_le_bytes([state[21], state[22]]);
            assert_eq!(node, sector.node);
            let motion = u64::from_le_bytes(state[6..14].try_into().unwrap());
            let speed_x = raceprotocol::tiny_float((motion & 0x3FF) as u16);
            let speed_z = raceprotocol::tiny_float(((motion >> 20) & 0x3FF) as u16);
            let packet_speed = (speed_x * speed_x + speed_z * speed_z).sqrt();
            assert!(
                (packet_speed - drive.speed()).abs() < 2.5,
                "packet {packet_speed} drive {}",
                drive.speed()
            );
            // Receivers extrapolate position from velocity and orientation
            // from angular velocity; both must agree with the next state.
            let moved = ((world[0] - previous_world[0]).powi(2)
                + (world[2] - previous_world[2]).powi(2))
            .sqrt();
            assert!(moved < 5.0, "unexpected teleport {moved}");
            let yaw_rate = raceprotocol::tiny_float(((motion >> 40) & 0x3FF) as u16);
            let expected_rate = wrap_angle(drive.yaw() - previous_yaw) / dt;
            if drive.speed() > 5.0 {
                assert!(
                    (yaw_rate - expected_rate).abs() < 0.8 || yaw_rate.abs() < 0.2,
                    "yaw rate packet {yaw_rate} expected {expected_rate}"
                );
            }
            previous = state;
            previous_world = world;
            previous_yaw = drive.yaw();
        }
        assert_eq!(nodes.len(), 4, "the stand-in completed the whole loop");
        assert!(previous.iter().any(|&byte| byte != 0));
    }

    #[test]
    fn large_update_steps_still_cross_nodes() {
        // The live stand-in is updated about every 233 ms (the station's
        // CARS_EVERY), i.e. ~10.5 m per update at 45 m/s. That is wider than
        // the node-crossing corridor (half width 4 m * 1.15 + 1 m = 5.6 m),
        // so the crossing check must run in fixed substeps or the car steps
        // over the allowed window and misses the node.
        let speed = SpeedProfile::from_samples(vec![45.0; 5]);
        let sector = |node: u16, z: f32, successors: Vec<u16>| DriveSector {
            node,
            origin: [0.0, 0.0, z],
            center: [0.0, 0.0, z],
            heading: [0.0, 1.0],
            half_width: 4.0,
            successors,
            overall: speed.clone(),
            models: BTreeMap::new(),
        };
        let profile = DriveProfile {
            gates: Vec::new(),
            version: PROFILE_VERSION,
            track: 3,
            matches: 1,
            sectors: vec![
                sector(1, 0.0, vec![2]),
                sector(2, 50.0, vec![3]),
                sector(3, 100.0, vec![]),
            ],
        };
        let mut drive = StandinDrive::new(&profile, "Musclecar_01", 0, None).unwrap();
        drive.speed = 45.0;
        let mut nodes = std::collections::HashSet::new();
        nodes.insert(drive.sector_node());
        for _ in 0..60 {
            drive.advance(0.233);
            nodes.insert(drive.sector_node());
        }
        assert_eq!(nodes.len(), 3, "the stand-in crossed both nodes");
        assert_eq!(drive.sector_node(), 3);
    }

    #[test]
    fn a_dead_end_node_continues_to_the_nearest_node_ahead() {
        let profile = DriveProfile {
            gates: Vec::new(),
            version: PROFILE_VERSION,
            track: 9,
            matches: 1,
            sectors: vec![
                DriveSector {
                    node: 1,
                    origin: [0.0, 0.0, 0.0],
                    center: [0.0, 0.0, 0.0],
                    heading: [0.0, 1.0],
                    half_width: 7.0,
                    successors: vec![2],
                    overall: SpeedProfile::default(),
                    models: BTreeMap::new(),
                },
                DriveSector {
                    node: 2,
                    origin: [0.0, 0.0, 50.0],
                    center: [0.0, 0.0, 50.0],
                    heading: [0.0, 1.0],
                    half_width: 7.0,
                    successors: vec![],
                    overall: SpeedProfile::default(),
                    models: BTreeMap::new(),
                },
                DriveSector {
                    node: 3,
                    origin: [0.0, 0.0, 90.0],
                    center: [2.0, 0.0, 90.0],
                    heading: [0.0, 1.0],
                    half_width: 7.0,
                    successors: vec![1],
                    overall: SpeedProfile::default(),
                    models: BTreeMap::new(),
                },
            ],
        };
        let index: HashMap<u16, usize> = profile
            .sectors
            .iter()
            .enumerate()
            .map(|(i, sector)| (sector.node, i))
            .collect();
        let nobody = HashMap::new();
        assert_eq!(choose_next(&profile, &index, 1, &nobody), Some(2));
        assert_ne!(choose_next(&profile, &index, 0, &nobody), Some(0));
    }

    #[test]
    fn the_model_speed_changes_the_car_speed() {
        // A large loop's corners do not cap speed in this short run, so the
        // recorded per-model target is what separates the two cars.
        let map = loop_map_at(4000.0);
        let replays = [
            replay_with_speed("Supercar_01", 40.0),
            replay_with_speed("Musclecar_01", 20.0),
        ];
        let profile = build_profile(4, &map, &replays);
        let mut fast = StandinDrive::new(&profile, "Supercar_01", 0, None).unwrap();
        let mut slow = StandinDrive::new(&profile, "Musclecar_01", 0, None).unwrap();
        for _ in 0..300 {
            fast.advance(0.05);
            slow.advance(0.05);
        }
        assert!(
            fast.speed() > slow.speed() * 1.5,
            "{} vs {}",
            fast.speed(),
            slow.speed()
        );
    }

    #[test]
    fn motion_and_orientation_helpers_match_the_wire_decoders() {
        for value in [-3.5f32, -0.75, 0.0, 0.75, 3.5, 12.5, 40.0] {
            let decoded = raceprotocol::tiny_float(tiny_bits(value));
            assert!(
                (decoded - value).abs() <= value.abs() * 0.06 + 0.06,
                "{value} -> {}",
                decoded
            );
        }
        for value in [-300.0f32, -3.25, 0.0, 1.5, 42.25] {
            let decoded = raceprotocol::half_to_f32(half_bits(value));
            assert!((decoded - value).abs() <= value.abs() * 0.001 + 0.001);
        }
        // A yaw-only quaternion packs the largest component (w or y) and
        // preserves all components when decoded in the same order.
        let yaw = 0.6f32;
        let q = [0.0, (yaw * 0.5).sin(), 0.0, (yaw * 0.5).cos()];
        let bits = quaternion_bits(q);
        let largest = (bits & 3) as usize;
        assert_eq!(largest, 3);
        let mut decoded = [0.0f32; 4];
        decoded[3] = (1.0 - (q[0].powi(2) + q[1].powi(2) + q[2].powi(2)))
            .sqrt()
            .max(0.0);
        let mut shift = 2;
        for (index, value) in decoded.iter_mut().enumerate() {
            if index == largest {
                continue;
            }
            let n = ((bits >> shift) & 0x3FF) as f32;
            *value = n / 1023.0 * std::f32::consts::SQRT_2 - std::f32::consts::FRAC_1_SQRT_2;
            shift += 10;
        }
        for index in 0..4 {
            assert!(
                (decoded[index] - q[index]).abs() < 0.005,
                "{decoded:?} vs {q:?}"
            );
        }
    }
}
