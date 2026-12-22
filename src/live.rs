//! The live feed of matches under way: decoded car updates, race events and
//! the road map built so far, published by the race tunnel (`racetunnel.rs`)
//! as it forwards traffic and read by whoever is watching.
//!
//! The lobby server's API polls this hub (in this process, or over the
//! tunnels control connection, `tunnelcontrol.rs`); the website relays
//! batches to browsers over SSE. Nothing here holds a connection or a lock
//! while waiting: readers block on a condition variable inside a poll, and
//! are released by the next published batch.
//!
//! Only decoded positions and events ever enter the hub, exactly as in a
//! finished replay: no packets, station URLs or addresses.

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::rmc::{Reader, Writer};

pub const PHASE_RACING: u8 = 0;
pub const PHASE_ENDED: u8 = 1;

/// Event kinds, as one byte on the wire and in the API's `kind` words.
pub const EVENT_POWERPLAY: u8 = 0;
pub const EVENT_WRECK: u8 = 1;
pub const EVENT_RESET: u8 = 2;
pub const EVENT_TAKEDOWN: u8 = 3;

/// How many frames of one match the hub retains for a late joiner.
const MAX_FRAMES: usize = 200_000;
/// A snapshot carries this much of the race's tail, in milliseconds. The
/// viewer rides a short delay behind the live edge, so more is not needed.
const SNAPSHOT_MS: u32 = 30_000;
/// An ended match's entry is kept this long, so its terminal batch and a
/// just-arrived viewer's snapshot can still be read, then pruned.
const ENDED_RETAIN: Duration = Duration::from_secs(60);
/// The least time between two live road-map builds of one match.
const ROADS_MIN_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub struct LiveFrame {
    /// Milliseconds since the match's recording started.
    pub t: u32,
    pub sender: u32,
    /// The car's object ID, as in a replay's frames.
    pub car: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub steering: u8,
    pub place: u8,
    pub extra: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveEvent {
    pub t: u32,
    /// One of the `EVENT_*` kinds.
    pub kind: u8,
    /// The game's car number.
    pub car: u8,
    pub by: Option<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveCar {
    pub number: u8,
    pub object: u32,
    /// The game that runs the car.
    pub sender: u32,
    /// Who drives it, only when the games said so.
    pub driver: Option<u32>,
    pub ai: bool,
}

/// A match's surroundings at a moment: what changed alongside a batch.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveMeta {
    pub track: Option<u8>,
    pub mode: Option<u8>,
    pub phase: u8,
    /// The rematch that follows this match in the same lobby, when known.
    pub next: Option<Uuid>,
    /// The road map built so far, as its JSON, when it was rebuilt.
    pub roads: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveBatch {
    pub seq: u64,
    pub frames: Vec<LiveFrame>,
    pub events: Vec<LiveEvent>,
    /// The cars, only when who runs or drives them was (re)answered.
    pub cars: Option<Vec<LiveCar>>,
    pub meta: Option<LiveMeta>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveSnapshot {
    pub seq: u64,
    pub track: Option<u8>,
    pub mode: Option<u8>,
    pub visibility: Option<u8>,
    pub phase: u8,
    pub next: Option<Uuid>,
    /// The retained tail of the race (see `SNAPSHOT_MS`).
    pub frames: Vec<LiveFrame>,
    pub events: Vec<LiveEvent>,
    pub cars: Vec<LiveCar>,
    /// The road map built so far, as its JSON.
    pub roads: Option<String>,
    pub last_t: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveListEntry {
    pub id: Uuid,
    pub track: Option<u8>,
    pub mode: Option<u8>,
    pub visibility: Option<u8>,
}

/// One poll's answer: the next batches after a sequence number, or a fresh
/// snapshot when the caller is new, behind, or from the future.
pub enum LivePoll {
    Unknown,
    Reset(Box<LiveSnapshot>),
    Batches {
        seq: u64,
        ended: bool,
        batches: Vec<LiveBatch>,
    },
}

/// Where live batches come from: the hub in this process, or the tunnels
/// process over its control connection. Implementations block at most the
/// requested wait, and hold no lock while doing so.
pub trait LiveSource: Send + Sync {
    fn live_poll(&self, id: Uuid, since: u64, wait: Duration) -> LivePoll;
    fn live_list(&self) -> Vec<LiveListEntry>;
}

struct Entry {
    seq: u64,
    /// The sequence number of the oldest retained batch.
    base_seq: u64,
    batches: VecDeque<LiveBatch>,
    frames_retained: usize,
    track: Option<u8>,
    mode: Option<u8>,
    visibility: Option<u8>,
    phase: u8,
    next: Option<Uuid>,
    cars: Vec<LiveCar>,
    roads: Option<String>,
    roads_seq: u64,
    roads_building: bool,
    last_roads: Option<Instant>,
    has_frames: bool,
    last_t: u32,
    ended_at: Option<Instant>,
}

impl Entry {
    fn meta(&self) -> LiveMeta {
        LiveMeta {
            track: self.track,
            mode: self.mode,
            phase: self.phase,
            next: self.next,
            roads: None,
        }
    }

    fn snapshot(&self) -> LiveSnapshot {
        let from = self.last_t.saturating_sub(SNAPSHOT_MS);
        let mut frames = Vec::new();
        let mut events = Vec::new();
        for batch in &self.batches {
            frames.extend(batch.frames.iter().filter(|f| f.t >= from).cloned());
            events.extend(batch.events.iter().cloned());
        }
        LiveSnapshot {
            seq: self.seq,
            track: self.track,
            mode: self.mode,
            visibility: self.visibility,
            phase: self.phase,
            next: self.next,
            frames,
            events,
            cars: self.cars.clone(),
            roads: self.roads.clone(),
            last_t: self.last_t,
        }
    }
}

struct HubState {
    matches: HashMap<Uuid, Entry>,
}

/// The hub the race tunnel publishes into. Cheap to clone (an `Arc` inside
/// is the usual pattern; here the hub itself is shared behind one).
pub struct LiveHub {
    state: Mutex<HubState>,
    changed: Condvar,
}

impl Default for LiveHub {
    fn default() -> Self {
        LiveHub {
            state: Mutex::new(HubState {
                matches: HashMap::new(),
            }),
            changed: Condvar::new(),
        }
    }
}

impl LiveHub {
    fn entry(state: &mut HubState, id: Uuid) -> &mut Entry {
        state.matches.entry(id).or_insert_with(|| Entry {
            seq: 0,
            base_seq: 1,
            batches: VecDeque::new(),
            frames_retained: 0,
            track: None,
            mode: None,
            visibility: None,
            phase: PHASE_RACING,
            next: None,
            cars: Vec::new(),
            roads: None,
            roads_seq: 0,
            roads_building: false,
            last_roads: None,
            has_frames: false,
            last_t: 0,
            ended_at: None,
        })
    }

    /// Prunes ended entries kept past their retention.
    fn prune(state: &mut HubState) {
        let now = Instant::now();
        state.matches.retain(|_, entry| {
            entry
                .ended_at
                .is_none_or(|at| now.duration_since(at) < ENDED_RETAIN)
        });
    }

    /// Pushes a batch and wakes the pollers. Returns its sequence number.
    fn push(state: &mut HubState, id: Uuid, mut batch: LiveBatch) -> u64 {
        let entry = Self::entry(state, id);
        entry.seq += 1;
        batch.seq = entry.seq;
        entry.frames_retained += batch.frames.len();
        if !batch.frames.is_empty() {
            entry.has_frames = true;
            if let Some(last) = batch.frames.last() {
                entry.last_t = entry.last_t.max(last.t);
            }
        }
        entry.batches.push_back(batch);
        while entry.frames_retained > MAX_FRAMES && entry.batches.len() > 1 {
            let dropped = entry.batches.pop_front().expect("more than one batch");
            entry.frames_retained -= dropped.frames.len();
            entry.base_seq = dropped.seq + 1;
        }
        entry.seq
    }

    /// A match was launched (or a rematch row opened): its entry exists from
    /// here, even before the first car update.
    pub fn begin(&self, id: Uuid, track: Option<u8>, mode: Option<u8>, visibility: Option<u8>) {
        let mut state = self.state.lock().expect("live hub lock");
        Self::prune(&mut state);
        let entry = Self::entry(&mut state, id);
        entry.track = track.or(entry.track);
        entry.mode = mode.or(entry.mode);
        entry.visibility = visibility.or(entry.visibility);
    }

    /// Car updates (and any events) just decoded. A track or mode learned
    /// here rides along in the batch's meta.
    pub fn append(
        &self,
        id: Uuid,
        frames: Vec<LiveFrame>,
        events: Vec<LiveEvent>,
        track: Option<u8>,
        mode: Option<u8>,
    ) {
        if frames.is_empty() && events.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("live hub lock");
        let changed = {
            let entry = Self::entry(&mut state, id);
            let changed =
                (track.is_some() && entry.track != track) || (mode.is_some() && entry.mode != mode);
            if let Some(track) = track {
                entry.track = Some(track);
            }
            if let Some(mode) = mode {
                entry.mode = Some(mode);
            }
            changed
        };
        let meta = if changed {
            let entry = Self::entry(&mut state, id);
            Some(entry.meta())
        } else {
            None
        };
        Self::push(
            &mut state,
            id,
            LiveBatch {
                seq: 0,
                frames,
                events,
                cars: None,
                meta,
            },
        );
        drop(state);
        self.changed.notify_all();
    }

    /// Who runs or drives the cars was answered (again): publish it when it
    /// changed, since it is cheap and rare after the start.
    pub fn set_cars(&self, id: Uuid, cars: Vec<LiveCar>) {
        let mut state = self.state.lock().expect("live hub lock");
        if Self::entry(&mut state, id).cars == cars {
            return;
        }
        Self::entry(&mut state, id).cars = cars.clone();
        Self::push(
            &mut state,
            id,
            LiveBatch {
                seq: 0,
                frames: Vec::new(),
                events: Vec::new(),
                cars: Some(cars),
                meta: None,
            },
        );
        drop(state);
        self.changed.notify_all();
    }

    /// The race is over: publish the terminal batch. `next` is filled in by
    /// `set_next` when a rematch row opens.
    pub fn finish(&self, id: Uuid) {
        let mut state = self.state.lock().expect("live hub lock");
        {
            let entry = Self::entry(&mut state, id);
            entry.phase = PHASE_ENDED;
            entry.ended_at = Some(Instant::now());
        }
        let meta = Self::entry(&mut state, id).meta();
        Self::push(
            &mut state,
            id,
            LiveBatch {
                seq: 0,
                frames: Vec::new(),
                events: Vec::new(),
                cars: None,
                meta: Some(meta),
            },
        );
        drop(state);
        self.changed.notify_all();
    }

    /// The rematch after this match opened: say which it is.
    pub fn set_next(&self, id: Uuid, next: Uuid) {
        let mut state = self.state.lock().expect("live hub lock");
        let Some(entry) = state.matches.get_mut(&id) else {
            return;
        };
        if entry.next == Some(next) {
            return;
        }
        entry.next = Some(next);
        let meta = entry.meta();
        Self::push(
            &mut state,
            id,
            LiveBatch {
                seq: 0,
                frames: Vec::new(),
                events: Vec::new(),
                cars: None,
                meta: Some(meta),
            },
        );
        drop(state);
        self.changed.notify_all();
    }

    /// Claims the next road-map build of a match, at most one at a time and
    /// at most one per `ROADS_MIN_INTERVAL`. Returns the sequence number the
    /// build is made at, for `set_roads`.
    pub fn take_roads_job(&self, id: Uuid) -> Option<u64> {
        let mut state = self.state.lock().expect("live hub lock");
        let entry = state.matches.get_mut(&id)?;
        if entry.phase == PHASE_ENDED
            || entry.roads_building
            || !entry.has_frames
            || entry.seq <= entry.roads_seq
            || entry
                .last_roads
                .is_some_and(|at| at.elapsed() < ROADS_MIN_INTERVAL)
        {
            return None;
        }
        entry.roads_building = true;
        entry.last_roads = Some(Instant::now());
        Some(entry.seq)
    }

    /// The latest map built while a match is under way, as JSON.
    pub fn roads(&self, id: Uuid) -> Option<String> {
        let state = self.state.lock().expect("live hub lock");
        state.matches.get(&id)?.roads.clone()
    }

    /// Releases a claimed build that never produced a map (spawn failure).
    pub fn clear_roads_building(&self, id: Uuid) {
        let mut state = self.state.lock().expect("live hub lock");
        if let Some(entry) = state.matches.get_mut(&id) {
            entry.roads_building = false;
        }
    }

    /// Stores a rebuilt road map and publishes it as a meta batch.
    pub fn set_roads(&self, id: Uuid, roads: String, at_seq: u64) {
        let mut state = self.state.lock().expect("live hub lock");
        let Some(entry) = state.matches.get_mut(&id) else {
            return;
        };
        entry.roads = Some(roads.clone());
        entry.roads_seq = at_seq;
        entry.roads_building = false;
        let mut meta = entry.meta();
        meta.roads = Some(roads);
        Self::push(
            &mut state,
            id,
            LiveBatch {
                seq: 0,
                frames: Vec::new(),
                events: Vec::new(),
                cars: None,
                meta: Some(meta),
            },
        );
        drop(state);
        self.changed.notify_all();
    }
}

impl LiveSource for LiveHub {
    fn live_poll(&self, id: Uuid, since: u64, wait: Duration) -> LivePoll {
        let deadline = Instant::now() + wait;
        let mut state = self.state.lock().expect("live hub lock");
        loop {
            Self::prune(&mut state);
            let Some(entry) = state.matches.get(&id) else {
                return LivePoll::Unknown;
            };
            if since == 0 || since < entry.base_seq.saturating_sub(1) || since > entry.seq {
                return LivePoll::Reset(Box::new(entry.snapshot()));
            }
            let batches: Vec<LiveBatch> = entry
                .batches
                .iter()
                .filter(|batch| batch.seq > since)
                .cloned()
                .collect();
            if !batches.is_empty() || entry.phase == PHASE_ENDED {
                return LivePoll::Batches {
                    seq: entry.seq,
                    ended: entry.phase == PHASE_ENDED,
                    batches,
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return LivePoll::Batches {
                    seq: entry.seq,
                    ended: false,
                    batches: Vec::new(),
                };
            }
            let (guard, _timed_out) = self
                .changed
                .wait_timeout(state, remaining)
                .expect("live hub lock");
            state = guard;
        }
    }

    fn live_list(&self) -> Vec<LiveListEntry> {
        let mut state = self.state.lock().expect("live hub lock");
        Self::prune(&mut state);
        let mut out: Vec<LiveListEntry> = state
            .matches
            .iter()
            .filter(|(_, entry)| entry.phase != PHASE_ENDED)
            .map(|(&id, entry)| LiveListEntry {
                id,
                track: entry.track,
                mode: entry.mode,
                visibility: entry.visibility,
            })
            .collect();
        out.sort_by_key(|entry| entry.id);
        out
    }
}

// The control connection's framing: batch fields a snapshot and a poll take
// with them, in the order `encode_poll` writes and `decode_poll` reads.

fn u64_bytes(w: Writer, value: u64) -> Writer {
    w.bytes(&value.to_le_bytes())
}

fn read_u64(r: &mut Reader) -> Option<u64> {
    Some(u64::from_le_bytes(r.bytes(8)?.try_into().ok()?))
}

fn read_f32(r: &mut Reader) -> Option<f32> {
    Some(f32::from_le_bytes(r.bytes(4)?.try_into().ok()?))
}

fn opt_byte(value: Option<u8>) -> u8 {
    value.unwrap_or(u8::MAX)
}

fn read_opt_byte(r: &mut Reader) -> Option<Option<u8>> {
    Some(match r.u8()? {
        u8::MAX => None,
        value => Some(value),
    })
}

fn write_frames(w: Writer, frames: &[LiveFrame]) -> Writer {
    let mut w = w.u32(frames.len() as u32);
    for frame in frames {
        w = w
            .u32(frame.t)
            .u32(frame.sender)
            .u32(frame.car)
            .bytes(&frame.x.to_le_bytes())
            .bytes(&frame.y.to_le_bytes())
            .bytes(&frame.z.to_le_bytes())
            .u8(frame.steering)
            .u8(frame.place)
            .u8(frame.extra);
    }
    w
}

fn read_frames(r: &mut Reader) -> Option<Vec<LiveFrame>> {
    let count = r.u32()? as usize;
    if count > MAX_FRAMES {
        return None;
    }
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        frames.push(LiveFrame {
            t: r.u32()?,
            sender: r.u32()?,
            car: r.u32()?,
            x: read_f32(r)?,
            y: read_f32(r)?,
            z: read_f32(r)?,
            steering: r.u8()?,
            place: r.u8()?,
            extra: r.u8()?,
        });
    }
    Some(frames)
}

fn write_events(w: Writer, events: &[LiveEvent]) -> Writer {
    let mut w = w.u32(events.len() as u32);
    for event in events {
        w = w
            .u32(event.t)
            .u8(event.kind)
            .u8(event.car)
            .u8(event.by.unwrap_or(u8::MAX));
    }
    w
}

fn read_events(r: &mut Reader) -> Option<Vec<LiveEvent>> {
    let count = r.u32()? as usize;
    if count > MAX_FRAMES {
        return None;
    }
    let mut events = Vec::with_capacity(count);
    for _ in 0..count {
        let t = r.u32()?;
        let kind = r.u8()?;
        let car = r.u8()?;
        let by = match r.u8()? {
            u8::MAX => None,
            by => Some(by),
        };
        events.push(LiveEvent { t, kind, car, by });
    }
    Some(events)
}

fn write_cars(w: Writer, cars: &[LiveCar]) -> Writer {
    let mut w = w.u32(cars.len() as u32);
    for car in cars {
        w = w
            .u8(car.number)
            .u32(car.object)
            .u32(car.sender)
            .u8(car.driver.map_or(u8::MAX, |_| 1))
            .u32(car.driver.unwrap_or(0))
            .u8(u8::from(car.ai));
    }
    w
}

fn read_cars(r: &mut Reader) -> Option<Vec<LiveCar>> {
    let count = r.u32()? as usize;
    if count > 64 {
        return None;
    }
    let mut cars = Vec::with_capacity(count);
    for _ in 0..count {
        let number = r.u8()?;
        let object = r.u32()?;
        let sender = r.u32()?;
        let has_driver = r.u8()? != u8::MAX;
        let driver = r.u32()?;
        let ai = r.u8()? != 0;
        cars.push(LiveCar {
            number,
            object,
            sender,
            driver: has_driver.then_some(driver),
            ai,
        });
    }
    Some(cars)
}

fn write_meta(w: Writer, meta: &LiveMeta) -> Writer {
    let w = w
        .u8(opt_byte(meta.track))
        .u8(opt_byte(meta.mode))
        .u8(meta.phase)
        .u8(meta.next.map_or(u8::MAX, |_| 1));
    let w = match meta.next {
        Some(next) => w.bytes(next.as_bytes()),
        None => w,
    };
    let w = w.u8(meta.roads.as_ref().map_or(u8::MAX, |_| 1));
    match &meta.roads {
        Some(roads) => w.string(roads),
        None => w,
    }
}

fn read_meta(r: &mut Reader) -> Option<LiveMeta> {
    let track = read_opt_byte(r)?;
    let mode = read_opt_byte(r)?;
    let phase = r.u8()?;
    let next = if r.u8()? == u8::MAX {
        None
    } else {
        Some(Uuid::from_bytes(r.bytes(16)?.try_into().ok()?))
    };
    let roads = if r.u8()? == u8::MAX {
        None
    } else {
        Some(r.string()?)
    };
    Some(LiveMeta {
        track,
        mode,
        phase,
        next,
        roads,
    })
}

fn write_batch(w: Writer, batch: &LiveBatch) -> Writer {
    let w = u64_bytes(w, batch.seq);
    let w = write_frames(w, &batch.frames);
    let w = write_events(w, &batch.events);
    let w = w.u8(batch.cars.as_ref().map_or(u8::MAX, |_| 1));
    let w = match &batch.cars {
        Some(cars) => write_cars(w, cars),
        None => w,
    };
    let w = w.u8(batch.meta.as_ref().map_or(u8::MAX, |_| 1));
    match &batch.meta {
        Some(meta) => write_meta(w, meta),
        None => w,
    }
}

fn read_batch(r: &mut Reader) -> Option<LiveBatch> {
    let seq = read_u64(r)?;
    let frames = read_frames(r)?;
    let events = read_events(r)?;
    let cars = if r.u8()? == u8::MAX {
        None
    } else {
        Some(read_cars(r)?)
    };
    let meta = if r.u8()? == u8::MAX {
        None
    } else {
        Some(read_meta(r)?)
    };
    Some(LiveBatch {
        seq,
        frames,
        events,
        cars,
        meta,
    })
}

/// A poll's answer as one control frame.
pub fn encode_poll(poll: &LivePoll) -> Vec<u8> {
    match poll {
        LivePoll::Unknown => Writer::default().u8(0).0,
        LivePoll::Reset(snapshot) => {
            let w = Writer::default()
                .u8(1)
                .bytes(&snapshot.seq.to_le_bytes())
                .u8(opt_byte(snapshot.track))
                .u8(opt_byte(snapshot.mode))
                .u8(opt_byte(snapshot.visibility))
                .u8(snapshot.phase)
                .u8(snapshot.next.map_or(u8::MAX, |_| 1));
            let w = match snapshot.next {
                Some(next) => w.bytes(next.as_bytes()),
                None => w,
            };
            let w = w.u32(snapshot.last_t);
            let w = write_frames(w, &snapshot.frames);
            let w = write_events(w, &snapshot.events);
            let w = write_cars(w, &snapshot.cars);
            let w = w.u8(snapshot.roads.as_ref().map_or(u8::MAX, |_| 1));
            match &snapshot.roads {
                Some(roads) => w.string(roads).0,
                None => w.0,
            }
        }
        LivePoll::Batches {
            seq,
            ended,
            batches,
        } => {
            let w = Writer::default()
                .u8(2)
                .bytes(&seq.to_le_bytes())
                .u8(u8::from(*ended))
                .u32(batches.len() as u32);
            batches.iter().fold(w, write_batch).0
        }
    }
}

pub fn decode_poll(data: &[u8]) -> Option<LivePoll> {
    let mut r = Reader(data);
    match r.u8()? {
        0 => Some(LivePoll::Unknown),
        1 => {
            let seq = read_u64(&mut r)?;
            let track = read_opt_byte(&mut r)?;
            let mode = read_opt_byte(&mut r)?;
            let visibility = read_opt_byte(&mut r)?;
            let phase = r.u8()?;
            let next = if r.u8()? == u8::MAX {
                None
            } else {
                Some(Uuid::from_bytes(r.bytes(16)?.try_into().ok()?))
            };
            let last_t = r.u32()?;
            let frames = read_frames(&mut r)?;
            let events = read_events(&mut r)?;
            let cars = read_cars(&mut r)?;
            let roads = if r.u8()? == u8::MAX {
                None
            } else {
                Some(r.string()?)
            };
            Some(LivePoll::Reset(Box::new(LiveSnapshot {
                seq,
                track,
                mode,
                visibility,
                phase,
                next,
                frames,
                events,
                cars,
                roads,
                last_t,
            })))
        }
        2 => {
            let seq = read_u64(&mut r)?;
            let ended = r.u8()? != 0;
            let count = r.u32()? as usize;
            if count > MAX_FRAMES {
                return None;
            }
            let mut batches = Vec::with_capacity(count);
            for _ in 0..count {
                batches.push(read_batch(&mut r)?);
            }
            Some(LivePoll::Batches {
                seq,
                ended,
                batches,
            })
        }
        _ => None,
    }
}

/// The live list as one control frame.
pub fn encode_list(entries: &[LiveListEntry]) -> Vec<u8> {
    let mut w = Writer::default().u32(entries.len() as u32);
    for entry in entries {
        w = w
            .bytes(entry.id.as_bytes())
            .u8(opt_byte(entry.track))
            .u8(opt_byte(entry.mode))
            .u8(opt_byte(entry.visibility));
    }
    w.0
}

pub fn decode_list(data: &[u8]) -> Option<Vec<LiveListEntry>> {
    let mut r = Reader(data);
    let count = r.u32()? as usize;
    if count > 10_000 {
        return None;
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        entries.push(LiveListEntry {
            id: Uuid::from_bytes(r.bytes(16)?.try_into().ok()?),
            track: read_opt_byte(&mut r)?,
            mode: read_opt_byte(&mut r)?,
            visibility: read_opt_byte(&mut r)?,
        });
    }
    Some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(t: u32, car: u32) -> LiveFrame {
        LiveFrame {
            t,
            sender: 1000,
            car,
            x: t as f32,
            y: 1.0,
            z: -2.0,
            steering: 127,
            place: 3,
            extra: 4,
        }
    }

    #[test]
    fn a_poll_waits_for_the_next_batch() {
        let hub = std::sync::Arc::new(LiveHub::default());
        let id = Uuid::from_u128(1);
        hub.begin(id, Some(4), Some(0), Some(1));
        hub.append(id, vec![frame(0, 7)], Vec::new(), Some(4), Some(0));
        // Already there: no wait.
        match hub.live_poll(id, 0, Duration::ZERO) {
            LivePoll::Reset(snapshot) => {
                assert_eq!(snapshot.frames.len(), 1);
                assert_eq!(snapshot.track, Some(4));
            }
            _ => panic!("expected a snapshot"),
        }
        match hub.live_poll(id, 1, Duration::ZERO) {
            LivePoll::Batches { batches, .. } => assert!(batches.is_empty()),
            _ => panic!("expected no batches"),
        }
        // Published while waiting: released with the batch.
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = hub.clone();
        let seen = std::thread::spawn(move || {
            let _ = tx.send(waiting.live_poll(id, 1, Duration::from_secs(5)));
        });
        std::thread::sleep(Duration::from_millis(50));
        hub.append(id, vec![frame(250, 7)], Vec::new(), None, None);
        let LivePoll::Batches { batches, .. } = rx.recv().unwrap() else {
            panic!("expected the published batch");
        };
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].frames[0].t, 250);
        seen.join().unwrap();
    }

    #[test]
    fn an_ended_match_answers_at_once_and_lists_nothing() {
        let hub = LiveHub::default();
        let id = Uuid::from_u128(2);
        hub.begin(id, None, None, None);
        // Listed from its start, even before a frame: a race against
        // stand-ins has none to show for a while, or at all.
        assert_eq!(hub.live_list().len(), 1);
        hub.append(id, vec![frame(0, 7)], Vec::new(), None, None);
        assert_eq!(hub.live_list().len(), 1);
        hub.finish(id);
        assert!(hub.live_list().is_empty());
        match hub.live_poll(id, 1, Duration::ZERO) {
            LivePoll::Batches { ended, batches, .. } => {
                assert!(ended);
                assert_eq!(batches.len(), 1);
                assert_eq!(batches[0].meta.as_ref().unwrap().phase, PHASE_ENDED);
            }
            _ => panic!("expected the terminal batch"),
        }
        match hub.live_poll(id, 99, Duration::ZERO) {
            LivePoll::Reset(_) => {}
            _ => panic!("expected a reset for a caller from the future"),
        }
        assert!(matches!(
            hub.live_poll(Uuid::from_u128(3), 0, Duration::ZERO),
            LivePoll::Unknown
        ));
    }

    #[test]
    fn polls_and_lists_round_trip_through_the_framing() {
        let id = Uuid::from_u128(9);
        let snapshot = LiveSnapshot {
            seq: 3,
            track: Some(4),
            mode: Some(0),
            visibility: Some(1),
            phase: PHASE_RACING,
            next: Some(Uuid::from_u128(10)),
            frames: vec![frame(0, 7)],
            events: vec![LiveEvent {
                t: 5,
                kind: EVENT_WRECK,
                car: 2,
                by: Some(1),
            }],
            cars: vec![LiveCar {
                number: 0,
                object: 7,
                sender: 1000,
                driver: Some(1000),
                ai: false,
            }],
            roads: Some("{\"nodes\":[]}".into()),
            last_t: 0,
        };
        let decoded = decode_poll(&encode_poll(&LivePoll::Reset(Box::new(snapshot.clone()))))
            .expect("snapshot decodes");
        match decoded {
            LivePoll::Reset(got) => assert_eq!(*got, snapshot),
            _ => panic!("expected a reset"),
        }
        let batch = LiveBatch {
            seq: 4,
            frames: vec![frame(250, 8)],
            events: Vec::new(),
            cars: None,
            meta: Some(LiveMeta {
                track: Some(4),
                mode: None,
                phase: PHASE_RACING,
                next: None,
                roads: Some("{}".into()),
            }),
        };
        let decoded = decode_poll(&encode_poll(&LivePoll::Batches {
            seq: 4,
            ended: false,
            batches: vec![batch.clone()],
        }))
        .expect("batch decodes");
        match decoded {
            LivePoll::Batches { batches, .. } => assert_eq!(batches, [batch]),
            _ => panic!("expected batches"),
        }
        let entries = vec![LiveListEntry {
            id,
            track: Some(4),
            mode: None,
            visibility: Some(2),
        }];
        assert_eq!(decode_list(&encode_list(&entries)), Some(entries));
    }
}
