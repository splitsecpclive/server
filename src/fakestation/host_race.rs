//! Experiment (`SPLITSECPC_SEAT_WARMER_HOST=1`, off by default): the seat
//! warmer stays the host after the guest has synced and takes it, with a
//! stand-in as the third station, from the lobby through a race to its
//! results (`docs/server-host.md`). Messages and their order follow recorded
//! two-player races. With `SPLITSECPC_SEAT_WARMER_AI=<cars>` we also create
//! AI cars and hand them all to the real guest, whose game drives them. A
//! whole race has run this way with one game and two AI cars. After the
//! results the lobby counts down again. The state is not kept across a
//! restart.

use super::*;

/// The countdown, from the room state naming its end to the lock: the games
/// show the seconds left plus the lock's 5, so 35 down to 6.
const COUNTDOWN: Duration = Duration::from_secs(30);
/// The last 5 s, when car and map are locked, up to race setup.
const LOCK: Duration = Duration::from_secs(5);
/// Between the three parts of race setup; a recorded host took about 30 ms.
const SETUP_GAP: Duration = Duration::from_millis(100);
const CAR_INTERVAL: Duration = Duration::from_millis(233);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
/// A game pings every second: one silent this long has crashed or lost its
/// network, and no stage waits for it.
const SILENT: Duration = Duration::from_secs(10);
/// A real guest silent this long is taken out of the lobby.
const GONE: Duration = Duration::from_secs(30);
/// Say so (once) when the guest holds a stage up this long.
const STUCK: Duration = Duration::from_secs(20);
/// Into the results, when every car's last record is in.
const RECORD_AFTER: Duration = Duration::from_secs(5);
/// The results screen, as long as a recorded host stayed on it.
const RESULTS: Duration = Duration::from_secs(34);
const TRUCKS: u32 = 8;
/// Cars on a full grid.
const GRID: usize = 8;
/// AI cars to a bundle: a retail guest ignored a lobby bundle of 1042 bytes.
const AI_PER_BUNDLE: usize = 3;
/// First index of the class-0 handles we hand objects over with (1 is our
/// station's registration).
const HANDOVER_CLASS0: u32 = 0x10;
/// Each race of a lobby takes new handle indices, as a game's rematch does;
/// after this many they start over.
const GENERATIONS: u32 = 15;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Stage {
    /// Room state 1, naming when the countdown ends.
    Countdown,
    /// Room state 2, the last 5 s; setup is due.
    Locked,
    /// Our player data and peer state 3 sent; the race's shared objects and
    /// the room state naming the cars are due.
    Announced,
    /// Peer state 4 sent; our updaters and the slot naming them are due.
    Created,
    /// Waiting for the guest's 6.
    Setup,
    /// Peer state 6 sent; the room state and peer state 7 follow.
    Gathered,
    /// Peer state 7 sent, waiting for the guest's 7.
    Ready,
    /// Peer state 8 sent, waiting for the guest's 8.
    Loading,
    Racing,
    /// The guest's race is over (its 10): room state 8 and our 10 sent.
    Finishing,
    /// Room state 9 and our 11 sent: the guest shows the results.
    Results,
}

pub(super) struct Race {
    pub(super) stage: Stage,
    since: Instant,
    stuck_logged: bool,
    /// The room state's event start time (our station clock): when the
    /// countdown ends and the lock begins; 0 once the race is set up.
    event_start: u32,
    last_car: Instant,
    last_progress: Instant,
    /// Per car's game mode updater, the race clock in seconds each time it
    /// changed: at the start and at each lap, the finish included (not the
    /// record a car without a finish gets when the race ends).
    marks: HashMap<u32, Vec<f32>>,
    recorded: bool,
    /// Which race of this lobby, from 0: it picks the handle indices.
    generation: u32,
    /// The stations in this race, fixed at setup; empty before that.
    members: Vec<u32>,
    /// The AI cars it is run with, fixed with the members.
    ai: Option<u32>,
    /// Guests who joined under way and were sent the room state.
    greeted: Vec<u32>,
}

impl Race {
    fn countdown(generation: u32, event_start: u32, now: Instant) -> Race {
        Race {
            stage: Stage::Countdown,
            since: now,
            stuck_logged: false,
            event_start,
            last_car: now,
            last_progress: now,
            marks: HashMap::new(),
            recorded: false,
            generation,
            members: Vec::new(),
            ai: None,
            greeted: Vec::new(),
        }
    }
}

/// The track after `track` among its mode's: 11-14 are survival's (mode 7),
/// 0-10 the others'.
fn next_track(mode: u8, track: u8) -> u8 {
    let (first, last) = if mode == 7 { (11, 14) } else { (0, 10) };
    if (first..last).contains(&track) {
        track + 1
    } else {
        first
    }
}

/// The race clock in a car's game mode data: a float starting at bit 4
/// (verified against a results screen, to the hundredth).
fn race_clock(data: &[u8]) -> f32 {
    let mut word = [0u8; 8];
    word[..5].copy_from_slice(&data[..5]);
    f32::from_bits((u64::from_le_bytes(word) >> 4) as u32)
}

const fn own(class: u32, index: u32) -> u32 {
    (class << 22) | index
}

/// Our handle for a class made at race setup (29, 30, 31, 33): object `index`
/// of ID block 8. Joining stations are granted blocks from 0 up, one each
/// (`CLS5_OBJECTS`), so block 8 is beyond a full lobby's. With block 2 our car
/// had the handle of the third joiner's: the second real guest's car did not
/// move on the first one's screen, and its laps came out in the hundreds. A
/// handle of ours in a joiner's block made a game drop back to the lobby.
const fn race_own(class: u32, index: u32) -> u32 {
    own(class, 0x800 | index)
}

impl FakeStation {
    /// Whether no race is under way: at most a countdown.
    pub fn host_in_lobby(&self) -> bool {
        self.host_races
            .values()
            .all(|race| race.stage == Stage::Countdown)
    }

    /// Every station in the race `lead` (the real guest) is waiting for, in
    /// station-number order.
    fn host_guests(&self, lead: u32) -> Vec<u32> {
        let members = self.host_races.get(&lead).map(|race| &race.members);
        let mut guests: Vec<(u32, u32)> = self
            .peers
            .iter()
            .filter(|(&pid, peer)| pid == lead || peer.established_sent)
            .filter(|(pid, _)| members.is_none_or(|m| m.is_empty() || m.contains(pid)))
            .map(|(&pid, peer)| (peer.peer_station, pid))
            .collect();
        guests.sort_unstable();
        guests.into_iter().map(|(_, pid)| pid).collect()
    }

    /// The stations with a car: the real players. Neither we nor a stand-in,
    /// which is only there so the lobby has the three the game wants, has one.
    fn host_players(&self, lead: u32) -> Vec<u32> {
        let mut players = self.host_guests(lead);
        players.retain(|pid| !self.host_others.iter().any(|(other, _)| other == pid));
        players
    }

    /// AI cars in the race `lead` is in: as asked for with one real player,
    /// one fewer for each further one, and as far as the grid has room. Fixed
    /// once the race has its members.
    fn host_ai_cars(&self, lead: u32) -> u32 {
        if let Some(ai) = self.host_races.get(&lead).and_then(|race| race.ai) {
            return ai;
        }
        let players = self.host_players(lead).len();
        let further = players.saturating_sub(1) as u32;
        let free = GRID.saturating_sub(players) as u32;
        self.host_ai.saturating_sub(further).min(free)
    }

    fn host_generation(&self, lead: u32) -> u32 {
        self.host_races
            .get(&lead)
            .map_or(0, |race| race.generation % GENERATIONS)
    }

    /// Our handle for race setup object `index` (from 1) of `class` in race
    /// `generation`.
    const fn host_object(class: u32, generation: u32, index: u32) -> u32 {
        race_own(class, generation * 16 + index)
    }

    /// AI car `ai` (from 1): its slot, car and game mode handles. Slot 1 is
    /// our own player's. Blocks are per class: slots are in our block 0, as a
    /// recorded host's AI slots are, since the joiners are granted blocks 1
    /// and 2 for slots. An AI slot in block 2 was the guest's own slot, and
    /// its AI car was never placed.
    const fn ai_handles(generation: u32, ai: u32) -> (u32, u32, u32) {
        (
            own(CLASS_PLAYER_DO_HANDLES, generation * 8 + 1 + ai),
            Self::host_object(CLASS_PLAYER_UPDATER, generation, 1 + ai),
            Self::host_object(CLASS_GAME_MODE_UPDATER, generation, 1 + ai),
        )
    }

    /// An AI car's slot as recorded: no name, peer state or player setup.
    fn ai_slot_stream(&self, generation: u32, ai: u32) -> Vec<u8> {
        let (_, car, mode) = Self::ai_handles(generation, ai);
        self.slot_stream(mode, 0, 0, 0, car, false, "")
    }

    /// Creates the AI cars' game modes, cars and slots for `pid`.
    fn host_race_create_ai(&mut self, lead: u32, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let ai: Vec<u32> = (1..=self.host_ai_cars(lead)).collect();
        let generation = self.host_generation(lead);
        for cars in ai.chunks(AI_PER_BUNDLE) {
            let mut messages = Vec::new();
            for &ai in cars {
                let (slot, car, mode) = Self::ai_handles(generation, ai);
                let stream = self.ai_slot_stream(generation, ai);
                messages.push(self.create_message(pid, mode, &[0; 16]));
                messages.push(self.empty_blob_create(pid, car));
                messages.push(self.create_message(pid, slot, &stream));
            }
            self.send_bundle(pid, &messages, now, out);
        }
    }

    /// A class-0 create making `object` the recipient's to drive, as a
    /// recorded host sent it.
    fn handover_message(counter: u32, index: u32, object: u32, station: u32) -> Vec<u8> {
        let mut m = vec![0x10];
        m.extend_from_slice(&counter.to_le_bytes());
        m.extend_from_slice(&1u32.to_le_bytes());
        // Class 0, made by us: station 1.
        m.extend_from_slice(&((1 << 16) | index).to_le_bytes());
        m.extend_from_slice(&[0xC0, 0x00]);
        m.extend_from_slice(&object.to_le_bytes());
        m.extend_from_slice(&station.to_le_bytes());
        m.push(3);
        m.extend_from_slice(&1u32.to_le_bytes());
        m.push(0);
        m.extend_from_slice(&station.to_le_bytes());
        m
    }

    /// Hands every AI car, and the trucks with them, to the real guest: the
    /// slot naming the car, then a registration per object.
    fn host_race_hand_over(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let cars = self.host_ai_cars(pid);
        let Some(station) = self.peers.get(&pid).map(|peer| peer.peer_station) else {
            return;
        };
        if cars == 0 {
            return;
        }
        let ai: Vec<u32> = (1..=cars).collect();
        let generation = self.host_generation(pid);
        let mut index = HANDOVER_CLASS0 + generation * 0x20;
        let mut hand = |fake: &mut Self, object: u32| {
            let peer = fake.peers.get_mut(&pid).expect("peer");
            let counter = peer.create_counter;
            peer.create_counter = counter.wrapping_add(1);
            index += 1;
            Self::handover_message(counter, index, object, station)
        };
        for cars in ai.chunks(AI_PER_BUNDLE) {
            let mut messages = Vec::new();
            for &ai in cars {
                let (slot, car, mode) = Self::ai_handles(generation, ai);
                let stream = self.ai_slot_stream(generation, ai);
                messages.push(self.update_message(slot, 1, &stream));
                for object in [slot, car, mode] {
                    messages.push(hand(self, object));
                }
            }
            self.send_bundle(pid, &messages, now, out);
        }
        let trucks: Vec<Vec<u8>> = (1..=TRUCKS)
            .map(|truck| {
                let truck = Self::host_object(CLASS_NEMESIS_TRUCK_UPDATER, generation, truck);
                hand(self, truck)
            })
            .collect();
        self.send_bundle(pid, &trucks, now, out);
        log_info!(
            "Stand-in: seat warmer {} handed {cars} AI cars to PID {pid}",
            self.pid
        );
    }

    fn host_state(&self, state: u8) -> Vec<u8> {
        self.update_message(own(CLASS_PEER_GAME_STATE, 1), 1, &[state])
    }

    /// Starts the race with `pid`, once it has stayed the grace period.
    pub(super) fn host_race_start(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        if !self.host_races.is_empty() {
            self.host_race_greet(pid, now, out);
            return;
        }
        if let Some(peer) = self.peers.get_mut(&pid) {
            // The guest may ask for object IDs again for the race.
            peer.kind0_answered_mask = 0;
        }
        let event_start = self
            .station_clock(now)
            .wrapping_add(COUNTDOWN.as_millis() as u32);
        self.host_races
            .insert(pid, Race::countdown(0, event_start, now));
        log_info!(
            "Stand-in: seat warmer {} hosting a race for PID {pid}: countdown",
            self.pid
        );
        let stamp = self.host_stamps.get(&pid).copied().unwrap_or(0);
        let room = self.host_room_state(pid, stamp, 1, false, now);
        self.send_to_guests(pid, &[room], now, out);
    }

    /// A guest who arrived with a race already running for another: the room
    /// state as it is, once.
    fn host_race_greet(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let Some((&lead, race)) = self.host_races.iter().next() else {
            return;
        };
        if lead == pid || race.members.contains(&pid) || race.greeted.contains(&pid) {
            return;
        }
        let state = match race.stage {
            Stage::Countdown => 1,
            Stage::Locked => 2,
            _ => 7,
        };
        let stamp = self.host_stamps.get(&lead).copied().unwrap_or(0);
        let room = self.host_room_state(lead, stamp, state, false, now);
        self.send_bundle(pid, &[room], now, out);
        let race = self.host_races.get_mut(&lead).expect("race");
        race.greeted.push(pid);
    }

    /// Back to the lobby after a race, as a recorded host did: its race
    /// objects deleted, its slot emptied, the event set up again, peer state
    /// 2 and the room counting down anew.
    fn host_race_return(&mut self, lead: u32, now: Instant, out: &mut Vec<Out>) {
        let Some(mut config) = self.seat_warmer else {
            return;
        };
        // The next race is on the next track, unless one was asked for.
        if std::env::var_os("SPLITSECPC_SEAT_WARMER_TRACK").is_none() {
            config.track = next_track(config.mode, config.track);
            self.seat_warmer = Some(config);
            self.rotation = Some((self.host_guests(lead), config.track));
        }
        let generation = self.host_generation(lead);
        let next = self.host_races[&lead].generation + 1;
        let guests = self.host_guests(lead);
        let mut objects = vec![
            Self::host_object(CLASS_PLAYER_UPDATER, generation, 1),
            Self::host_object(CLASS_GAME_MODE_UPDATER, generation, 1),
            Self::host_object(CLASS_PHYSICS_OBJECT_UPDATER, generation, 1),
        ];
        objects.extend(
            (1..=TRUCKS)
                .map(|truck| Self::host_object(CLASS_NEMESIS_TRUCK_UPDATER, generation, truck)),
        );
        for ai in 1..=self.host_ai_cars(lead) {
            let (slot, car, mode) = Self::ai_handles(generation, ai);
            objects.extend([slot, car, mode]);
        }
        let name = self.name.clone();
        let slot = self.slot_stream(
            0,
            1,
            own(CLASS_PEER_GAME_STATE, 1),
            own(CLASS_PLAYER_SETUP, 1),
            0,
            true,
            &name,
        );
        let mut messages = vec![self.update_message(own(CLASS_PLAYER_DO_HANDLES, 1), 1, &slot)];
        messages.extend(objects.iter().map(|object| {
            let mut delete = vec![0x04];
            delete.extend_from_slice(&object.to_le_bytes());
            delete
        }));
        messages.push(self.update_message(
            own(CLASS_GAME_SETUP, 5),
            1,
            &[config.setup_byte(), config.mode, config.track],
        ));
        messages.push(self.host_state(2));
        let stamp = self.station_clock(now).max(1);
        self.host_stamps.insert(lead, stamp);
        self.host_races.insert(lead, Race::countdown(next, 0, now));
        for &to in &guests {
            if let Some(peer) = self.peers.get_mut(&to) {
                peer.kind0_answered_mask = 0;
                peer.guest_state = 2;
                peer.objects.retain(|_, (class, _)| {
                    !matches!(*class, CLASS_PLAYER_UPDATER | CLASS_GAME_MODE_UPDATER)
                });
            }
        }
        messages.push(self.host_room_state(lead, stamp, 1, false, now));
        self.send_to_guests(lead, &messages, now, out);
        let event_start = self
            .station_clock(now)
            .wrapping_add(COUNTDOWN.as_millis() as u32);
        self.host_races.get_mut(&lead).expect("race").event_start = event_start;
        let room = self.host_room_state(lead, stamp, 1, false, now);
        self.send_to_guests(lead, &[room], now, out);
        log_info!(
            "Stand-in: seat warmer {} back in the lobby with PID {lead}: countdown",
            self.pid
        );
    }

    fn send_to_guests(
        &mut self,
        lead: u32,
        messages: &[Vec<u8>],
        now: Instant,
        out: &mut Vec<Out>,
    ) {
        for to in self.host_guests(lead) {
            self.send_bundle(to, messages, now, out);
        }
    }

    // The three parts of race setup, in the order a recorded public host
    // sent them.

    /// Our player data and peer state 3.
    fn host_race_announce(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let setup = own(CLASS_PLAYER_SETUP, 1);
        let data = self.host_player_data_stream();
        let mut messages = vec![
            self.update_message(setup, 1, &data),
            self.update_message(setup, 2, &Self::host_vehicle_segment()),
        ];
        messages.push(self.host_state(3));
        self.send_bundle(pid, &messages, now, out);
    }

    /// The objects the whole race shares, the room state naming every car,
    /// and peer state 4.
    fn host_race_shared(&mut self, lead: u32, pid: u32, now: Instant, out: &mut Vec<Out>) {
        self.host_race_create_ai(lead, pid, now, out);
        let generation = self.host_generation(lead);
        let stamp = self.host_stamps.get(&pid).copied().unwrap_or(0);
        let physics = Self::host_object(CLASS_PHYSICS_OBJECT_UPDATER, generation, 1);
        let mut messages = vec![self.empty_blob_create(pid, physics)];
        for index in 1..=TRUCKS {
            let truck = Self::host_object(CLASS_NEMESIS_TRUCK_UPDATER, generation, index);
            messages.push(self.empty_blob_create(pid, truck));
        }
        messages.push(self.host_room_state(lead, stamp, 5, true, now));
        messages.push(self.host_state(4));
        self.send_bundle(pid, &messages, now, out);
    }

    /// Our car's updaters and the slot naming them. It is not on the grid,
    /// but it is car 0: with no car object there the guest waits at
    /// "exchanging player data" for good.
    fn host_race_cars(&mut self, lead: u32, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let generation = self.host_generation(lead);
        let mode = Self::host_object(CLASS_GAME_MODE_UPDATER, generation, 1);
        let car = Self::host_object(CLASS_PLAYER_UPDATER, generation, 1);
        let name = self.name.clone();
        let stream = self.slot_stream(
            mode,
            1,
            own(CLASS_PEER_GAME_STATE, 1),
            own(CLASS_PLAYER_SETUP, 1),
            car,
            true,
            &name,
        );
        let messages = vec![
            self.create_message(pid, mode, &[0; 16]),
            self.empty_blob_create(pid, car),
            self.update_message(own(CLASS_PLAYER_DO_HANDLES, 1), 1, &stream),
        ];
        self.send_bundle(pid, &messages, now, out);
    }

    /// A create whose blob is one zero byte, as the host's updaters are made.
    fn empty_blob_create(&mut self, pid: u32, handle: u32) -> Vec<u8> {
        let mut message = self.create_message(pid, handle, &[]);
        message.truncate(message.len() - 8);
        message.extend_from_slice(&5u32.to_le_bytes());
        message.extend_from_slice(&1u32.to_le_bytes());
        message.push(0);
        message
    }

    /// The room state: in the lobby form (no cars yet), or
    /// naming every car's slot (ours, the real players', then the AI
    /// cars') and the trucks. A car's number is its place here.
    /// `state` is the room's: 1 counting down, 2 locked, 3 setup, 5 cars
    /// named, 6 loading, 7 racing, as a game hosting sends them.
    fn host_room_state(
        &mut self,
        lead: u32,
        stamp: u32,
        state: u8,
        cars: bool,
        now: Instant,
    ) -> Vec<u8> {
        // Ours too: the game ends an online race with one human left in it, so
        // ours has to be the second (`docs/server-host.md`).
        // Then the players, then the AI cars, as a game numbers them.
        log_debug!(
            "Stand-in {}: room state {state} stamp {stamp}, our clock {} (lead PID {lead})",
            self.pid,
            self.station_clock(now)
        );
        let mut slots = vec![own(CLASS_PLAYER_DO_HANDLES, 1)];
        for player in self.host_players(lead) {
            let slot = self.peers.get(&player).and_then(|peer| {
                peer.objects
                    .iter()
                    .filter(|(_, (class, _))| *class == CLASS_PLAYER_DO_HANDLES)
                    .map(|(&handle, _)| handle)
                    .max()
            });
            slots.extend(slot);
        }
        let generation = self.host_generation(lead);
        slots.extend((1..=self.host_ai_cars(lead)).map(|ai| Self::ai_handles(generation, ai).0));
        let event_start = self.host_races[&lead].event_start;
        let clock = self.station_clock(now);
        let mut stream = vec![0u8; 97];
        stream[..4].copy_from_slice(&stamp.to_le_bytes());
        if cars {
            for (index, slot) in slots.iter().take(GRID).enumerate() {
                stream[8 + 4 * index..12 + 4 * index].copy_from_slice(&slot.to_le_bytes());
            }
            for index in 0..TRUCKS as usize {
                let truck =
                    Self::host_object(CLASS_NEMESIS_TRUCK_UPDATER, generation, index as u32 + 1);
                stream[40 + 4 * index..44 + 4 * index].copy_from_slice(&truck.to_le_bytes());
            }
            stream[72..76].copy_from_slice(&(slots.len() as u32).to_le_bytes());
            stream[76..80].copy_from_slice(&[1, 2, 0x80, 7]);
        } else {
            stream[72..76].copy_from_slice(&0xDEAD_BEEF_u32.to_le_bytes());
        }
        stream[80..84].copy_from_slice(&event_start.to_le_bytes());
        stream[88] = state;
        stream[89..93].copy_from_slice(&clock.to_le_bytes());
        self.update_message(own(CLASS_ROOM_STATE, 7), 1, &stream)
    }

    /// Notes a lap from a car's game mode data (22 bytes: the message type,
    /// handle, dataset and 16 bytes starting with the car's clock).
    pub(super) fn host_race_mark(&mut self, message: &[u8]) {
        if message.len() != 22 || message[0] != 0x02 || message[5] != 1 {
            return;
        }
        let word = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().expect("4"));
        let handle = word(1);
        if handle >> 22 != CLASS_GAME_MODE_UPDATER {
            return;
        }
        if let Some(race) = self.host_races.values_mut().next() {
            let marks = race.marks.entry(handle).or_default();
            let clock = race_clock(&message[6..]);
            // Bit 4 of byte 8: the race ended before this car finished, and
            // the clock is the end's (seen on the two DNFs of one race).
            let unfinished = message[14] & 0x10 != 0;
            if !unfinished && marks.last() != Some(&clock) {
                marks.push(clock);
            }
        }
    }

    /// The race `pid` drove, best first: by laps, then by when the last one
    /// ended. A car on fewer laps than the leader has no time.
    fn host_standings(&self, pid: u32) -> serde_json::Value {
        let marks = &self.host_races[&pid].marks;
        let players = self.host_players(pid);
        let ai = self.host_ai_cars(pid);
        let generation = self.host_generation(pid);
        let ai_modes: Vec<u32> = (1..=ai)
            .map(|car| Self::ai_handles(generation, car).2)
            .collect();
        // Car numbers are the room state's order: ours (0, not racing), the
        // players, the AI cars.
        let mut cars: Vec<(usize, Option<u32>, Option<u32>)> = Vec::new();
        for (index, &player) in players.iter().enumerate() {
            // The game mode updater the player's game created.
            let mode = self.peers.get(&player).and_then(|peer| {
                peer.objects
                    .keys()
                    .copied()
                    .filter(|mode| marks.contains_key(mode) && !ai_modes.contains(mode))
                    .max()
            });
            cars.push((1 + index, Some(player), mode));
        }
        for (index, mode) in ai_modes.iter().enumerate() {
            cars.push((1 + players.len() + index, None, Some(*mode)));
        }
        let of = |mode: Option<u32>| mode.and_then(|mode| marks.get(&mode));
        let laps = |mode| of(mode).map_or(0, |marks| marks.len().saturating_sub(1));
        let last = |mode| of(mode).and_then(|marks| marks.last()).copied();
        cars.sort_by(|a, b| {
            let clock = |mode| last(mode).unwrap_or(f32::MAX);
            laps(b.2)
                .cmp(&laps(a.2))
                .then(clock(a.2).total_cmp(&clock(b.2)))
                .then(a.0.cmp(&b.0))
        });
        let leader = cars.first().map_or(0, |car| laps(car.2));
        let finished = |mode| leader > 0 && laps(mode) == leader;
        let rows = cars
            .iter()
            .enumerate()
            .map(|(place, &(number, player, mode))| {
                let time = last(mode)
                    .filter(|_| finished(mode))
                    .map(|seconds| (f64::from(seconds) * 1000.0).round() as u64);
                serde_json::json!({
                    "place": place + 1,
                    "car": number,
                    "pid": player,
                    "ai": player.is_none(),
                    "laps": laps(mode),
                    "time_ms": time,
                })
            })
            .collect();
        serde_json::Value::Array(rows)
    }

    /// Gives up on guests that have stopped talking (a crashed game). The
    /// lobby removes them, and the tunnel closes their connections to the
    /// other games, which is all a game that leaves does. Deleting their
    /// objects for them crashed the other game (null read at
    /// `game+0x19af4b`, 2026-12-22).
    fn host_drop_silent(&mut self, now: Instant) {
        let Some(&lead) = self.host_races.keys().next() else {
            return;
        };
        let silent: Vec<u32> = self
            .host_players(lead)
            .into_iter()
            .filter(|pid| {
                self.peers.get(pid).is_some_and(|peer| {
                    peer.established_sent && now.saturating_duration_since(peer.last_seen) >= GONE
                })
            })
            .collect();
        for pid in silent {
            log_info!(
                "Stand-in: seat warmer {} drops guest PID {pid}, silent for {} s",
                self.pid,
                GONE.as_secs()
            );
            let peer = &self.peers[&pid];
            let mut owned: Vec<u32> = peer
                .objects
                .iter()
                .filter(|(_, (class, _))| {
                    matches!(
                        *class,
                        CLASS_LIVE_DO_STATION
                            | CLASS_NET_CHAT_PARTICIPANT
                            | CLASS_PLAYER_SETUP
                            | CLASS_PEER_GAME_STATE
                    )
                })
                .map(|(&handle, _)| handle)
                .collect();
            owned.sort_unstable();
            let station = peer.peer_station;
            // The slot and the station stay until the lobby: deleting them
            // during a race crashed the other game.
            self.departed.extend(
                peer.objects
                    .iter()
                    .filter(|(_, (class, _))| *class == CLASS_PLAYER_DO_HANDLES)
                    .map(|(&handle, _)| handle),
            );
            self.departed.push(station);
            self.forget_peer(pid);
            self.gone.push(Gone {
                pid,
                station,
                owned,
            });
        }
    }

    /// Ends `pid`'s part in the race. The race is kept under one of its
    /// players, so it goes to another one if this was it.
    pub(super) fn host_race_leave(&mut self, pid: u32) {
        let Some(mut race) = self.host_races.remove(&pid) else {
            for race in self.host_races.values_mut() {
                race.members.retain(|&member| member != pid);
            }
            return;
        };
        let stamp = self.host_stamps.remove(&pid);
        race.members.retain(|&member| member != pid);
        let next = self.peers.iter().find(|(&other, peer)| {
            other != pid
                && peer.established_sent
                && !self
                    .host_others
                    .iter()
                    .any(|(standin, _)| *standin == other)
        });
        if let Some((&next, _)) = next {
            self.host_races.insert(next, race);
            if let Some(stamp) = stamp {
                self.host_stamps.insert(next, stamp);
            }
        }
    }

    /// Once in the lobby, deletes what a dropped guest left there: without it
    /// the other games keep its row, "syncing".
    fn host_delete_departed(&mut self, now: Instant, out: &mut Vec<Out>) {
        let lobby = self
            .host_races
            .iter()
            .find(|(_, race)| race.stage == Stage::Countdown)
            .map(|(&lead, _)| lead);
        let Some(lead) = lobby else {
            if self.host_races.is_empty() {
                self.departed.clear();
            }
            return;
        };
        if self.departed.is_empty() {
            return;
        }
        let deletes: Vec<Vec<u8>> = std::mem::take(&mut self.departed)
            .into_iter()
            .map(|handle| {
                let mut delete = vec![0x04];
                delete.extend_from_slice(&handle.to_le_bytes());
                delete
            })
            .collect();
        self.send_to_guests(lead, &deletes, now, out);
    }

    /// Moves the race on as far as the guest's state allows, and keeps the
    /// load progress coming. Called after the guest's datagrams
    /// and on the station tick.
    pub(super) fn host_race_step(&mut self, now: Instant, out: &mut Vec<Out>) {
        self.host_drop_silent(now);
        self.host_delete_departed(now, out);
        // One race at a time, led by the first guest.
        let Some((&pid, race)) = self.host_races.iter().next() else {
            return;
        };
        let (stage, since) = (race.stage, race.since);
        let Some(lead_state) = self.peers.get(&pid).map(|peer| peer.guest_state) else {
            return;
        };
        let heard = |peer: &&Peer| now.saturating_duration_since(peer.last_seen) < SILENT;
        let players: Vec<u8> = self
            .host_players(pid)
            .iter()
            .filter_map(|player| self.peers.get(player).filter(heard))
            .map(|peer| peer.guest_state)
            .collect();
        // A stage is passed when every station has reached it.
        let guests = self.host_guests(pid);
        let guest = guests
            .iter()
            .filter_map(|to| self.peers.get(to).filter(heard))
            .map(|peer| peer.guest_state)
            .min()
            .unwrap_or(lead_state);
        let stamp = self.host_stamps.get(&pid).copied().unwrap_or(0);
        let next = match stage {
            Stage::Countdown if now.duration_since(since) >= COUNTDOWN => {
                let room = self.host_room_state(pid, stamp, 2, false, now);
                self.send_to_guests(pid, &[room], now, out);
                Some(Stage::Locked)
            }
            Stage::Locked if now.duration_since(since) >= LOCK => {
                let room = self.host_room_state(pid, stamp, 3, false, now);
                self.send_to_guests(pid, &[room], now, out);
                self.host_races.get_mut(&pid).expect("race").members = guests.clone();
                let ai = self.host_ai_cars(pid);
                self.host_races.get_mut(&pid).expect("race").ai = Some(ai);
                for &to in &guests {
                    self.host_race_announce(to, now, out);
                }
                Some(Stage::Announced)
            }
            Stage::Announced if now.duration_since(since) >= SETUP_GAP => {
                for &to in &guests {
                    self.host_race_shared(pid, to, now, out);
                }
                Some(Stage::Created)
            }
            Stage::Created if now.duration_since(since) >= SETUP_GAP => {
                for &to in &guests {
                    self.host_race_cars(pid, to, now, out);
                }
                Some(Stage::Setup)
            }
            Stage::Setup if guest >= 6 => {
                self.host_races.get_mut(&pid).expect("race").event_start = 0;
                for &to in &guests {
                    let states = [self.host_state(6)];
                    self.send_bundle(to, &states, now, out);
                }
                Some(Stage::Gathered)
            }
            Stage::Gathered if now.duration_since(since) >= SETUP_GAP => {
                self.host_race_hand_over(pid, now, out);
                let room = self.host_room_state(pid, stamp, 6, true, now);
                let messages = [room, self.host_state(7)];
                self.send_to_guests(pid, &messages, now, out);
                Some(Stage::Ready)
            }
            Stage::Ready if guest >= 7 => {
                for &to in &guests {
                    let states = [self.host_state(8)];
                    self.send_bundle(to, &states, now, out);
                }
                Some(Stage::Loading)
            }
            Stage::Loading if guest >= 8 => {
                let start = self.station_clock(now);
                for &to in &guests {
                    self.send_race_progress_event(to, now, out);
                    let room = self.host_room_state(pid, start, 7, true, now);
                    let messages = [room, self.host_state(9)];
                    self.send_bundle(to, &messages, now, out);
                }
                self.host_stamps.insert(pid, start);
                Some(Stage::Racing)
            }
            // A recorded host, from its own game finishing: room state 8,
            // then 9, and peer state 11.
            Stage::Racing if players.iter().any(|state| matches!(state, 10 | 11)) => {
                let room = self.host_room_state(pid, stamp, 8, true, now);
                let messages = [room, self.host_state(10)];
                self.send_to_guests(pid, &messages, now, out);
                Some(Stage::Finishing)
            }
            // Nobody still racing: results. The guest sends no 11 before it.
            Stage::Finishing if !players.contains(&9) && now.duration_since(since) >= SETUP_GAP => {
                let room = self.host_room_state(pid, stamp, 9, true, now);
                let messages = [room, self.host_state(11)];
                self.send_to_guests(pid, &messages, now, out);
                Some(Stage::Results)
            }
            _ => None,
        };
        // 2 is the lobby and 12 an aborted load: after setup either means
        // the players are out of the race.
        let left = !matches!(
            stage,
            Stage::Countdown | Stage::Locked | Stage::Announced | Stage::Created | Stage::Setup
        ) && !players.is_empty()
            && players.iter().all(|state| matches!(state, 2 | 12));
        if left || (stage == Stage::Results && now.duration_since(since) >= RESULTS) {
            if !self.host_races[&pid].recorded {
                let standings = self.host_standings(pid);
                self.standings = Some((pid, standings.to_string()));
            }
            self.host_race_return(pid, now, out);
            return;
        }
        let race = self.host_races.get_mut(&pid).expect("race");
        if let Some(next) = next {
            race.stage = next;
            race.since = now;
            race.stuck_logged = false;
            log_info!(
                "Stand-in: seat warmer {} race for PID {pid}: {next:?} (guest peer state {guest})",
                self.pid
            );
        } else if !race.stuck_logged
            && !matches!(stage, Stage::Countdown | Stage::Racing)
            && now.duration_since(since) >= STUCK
        {
            race.stuck_logged = true;
            log_warn!(
                "Stand-in: seat warmer {} race for PID {pid} stuck at {stage:?} (guest peer state {guest})",
                self.pid
            );
        }
        // Standings once the last records are in, or else on the way to the
        // lobby. Not sooner: a game says it has finished before it sends
        // that lap's clock.
        if !race.recorded
            && race.stage == Stage::Results
            && now.duration_since(race.since) >= RECORD_AFTER
        {
            race.recorded = true;
            let standings = self.host_standings(pid);
            self.standings = Some((pid, standings.to_string()));
        }
        let race = self.host_races.get_mut(&pid).expect("race");
        if race.stage != Stage::Racing {
            return;
        }
        let progress_due = now.duration_since(race.last_progress) >= PROGRESS_INTERVAL;
        let car_due = now.duration_since(race.last_car) >= CAR_INTERVAL;
        if progress_due {
            race.last_progress = now;
        }
        if car_due {
            race.last_car = now;
        }
        let car = Self::host_object(CLASS_PLAYER_UPDATER, self.host_generation(pid), 1);
        for to in guests {
            if progress_due {
                self.send_race_progress_event(to, now, out);
            }
            if car_due {
                // Our own car is not in the race: parked under the track.
                let clock = self.clock_for(to, now);
                let state = Self::parked_state(&self.peers[&to], clock);
                let message = self.update_message(car, 1, &state);
                self.send_unreliable(to, &bundle(&[message]), out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosted_race_follows_the_guests_states_to_racing() {
        let start = Instant::now();
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        fake.host_ai = 8;
        fake.want_peer(1000, None, String::new());
        {
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.my_id = 1;
            peer.my_station = (CLASS_STATION << 22) | 1;
            peer.objects
                .insert(own(CLASS_PLAYER_DO_HANDLES, 0x101), (26, 0x00C0_0002));
        }
        // A stand-in that joined first, ahead of the guest in every stage.
        fake.want_guest(1025, None, String::new());
        {
            let peer = fake.peers.get_mut(&1025).expect("peer");
            peer.my_id = 1;
            peer.established_sent = true;
            peer.peer_station = (CLASS_STATION << 22) | 2;
            peer.guest_state = 9;
            peer.objects
                .insert(own(CLASS_PLAYER_DO_HANDLES, 0x101), (26, 0x00C0_0002));
            let guest = fake.peers.get_mut(&1000).expect("peer");
            guest.peer_station = (CLASS_STATION << 22) | 3;
            guest.objects.clear();
            guest
                .objects
                .insert(own(CLASS_PLAYER_DO_HANDLES, 0x201), (26, 0x00C0_0003));
        }
        assert_eq!(fake.host_guests(1000), [1025, 1000]);
        fake.host_other(1025, String::new());
        // The stand-in takes no place on the grid: seven AI cars.
        assert_eq!(fake.host_players(1000), [1000]);
        assert_eq!(fake.host_ai_cars(1000), 7);
        let mut out = Vec::new();
        assert_eq!(race_own(CLASS_PLAYER_UPDATER, 1), 0x0740_0801);
        // Eight stations get blocks 0 to 7.
        let last = race_own(CLASS_GAME_MODE_UPDATER, 1) & 0x3F_FFFF;
        assert!(last >> 8 > 7);
        fake.host_race_start(1000, start, &mut out);
        assert!(!out.is_empty());
        let mut now = start;
        for (seconds, guest, expected) in [
            (29, 2, Stage::Countdown),
            (1, 2, Stage::Locked),
            (4, 2, Stage::Locked),
            (1, 2, Stage::Announced),
            (1, 2, Stage::Created),
            (1, 2, Stage::Setup),
            (1, 4, Stage::Setup),
            (1, 6, Stage::Gathered),
            (1, 6, Stage::Ready),
            (1, 7, Stage::Loading),
            (1, 8, Stage::Racing),
            (1, 9, Stage::Racing),
            (1, 10, Stage::Finishing),
            (1, 11, Stage::Results),
            (1, 11, Stage::Results),
            (34, 2, Stage::Countdown),
            (30, 2, Stage::Locked),
        ] {
            now += Duration::from_secs(seconds);
            let peer = fake.peers.get_mut(&1000).expect("peer");
            peer.guest_state = guest;
            peer.last_seen = now;
            fake.host_race_step(now, &mut out);
            assert_eq!(fake.host_races[&1000].stage, expected, "guest {guest}");
        }
    }

    #[test]
    fn ai_cars_fill_the_free_grid_slots_and_go_to_the_guest() {
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        fake.want_peer(1000, None, String::new());
        fake.peers.get_mut(&1000).expect("peer").peer_station = (CLASS_STATION << 22) | 2;
        assert_eq!(fake.host_ai_cars(1000), 0);
        fake.host_ai = 99;
        // Eight, less the guest's.
        assert_eq!(fake.host_ai_cars(1000), 7);
        fake.host_ai = 2;
        assert_eq!(fake.host_ai_cars(1000), 2);
        // A second real player takes one AI car's place.
        fake.want_guest(1001, None, String::new());
        fake.peers.get_mut(&1001).expect("peer").established_sent = true;
        assert_eq!(fake.host_ai_cars(1000), 1);
        fake.forget_peer(1001);

        assert_eq!(
            FakeStation::handover_message(7, 0x11, 0x0680_0201, 0x00C0_0002),
            [
                0x10, 7, 0, 0, 0, 1, 0, 0, 0, 0x11, 0, 1, 0, 0xC0, 0, 0x01, 0x02, 0x80, 0x06, 2, 0,
                0xC0, 0, 3, 1, 0, 0, 0, 0, 2, 0, 0xC0, 0
            ]
        );
        // Never a joiner's slot: they are in blocks 1 and 2 (one seen with
        // the retail game at 0x06800201).
        for ai in 1..=7 {
            assert_eq!(FakeStation::ai_handles(0, ai).0, 0x0680_0001 + ai);
            assert_eq!(FakeStation::ai_handles(1, ai).0, 0x0680_0009 + ai);
        }
        let slot = fake.ai_slot_stream(0, 1);
        assert_eq!(slot.len(), 35);
        assert_eq!(slot[..4], 0x0840_0802u32.to_le_bytes());
        // Not ours to drive, no name, peer state or setup.
        assert_eq!(slot[4..30], [0; 26]);
        assert_eq!(slot[30..34], 0x0740_0802u32.to_le_bytes());
        assert_eq!(slot[34], 0);
    }

    #[test]
    fn standings_order_cars_by_laps_then_finish() {
        let start = Instant::now();
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        fake.host_ai = 2;
        fake.want_peer(1000, None, String::new());
        let mut out = Vec::new();
        fake.host_race_start(1000, start, &mut out);
        let (player, first, second) = (0x0840_0101, 0x0840_0802, 0x0840_0803);
        fake.peers
            .get_mut(&1000)
            .expect("peer")
            .objects
            .insert(player, (CLASS_GAME_MODE_UPDATER, 0));
        // The start, then each lap: the second AI car is still on its last.
        // The clock is in the data, not when it arrives.
        for (car, clock) in [
            (player, 0.25f32),
            (first, 0.25),
            (second, 0.25),
            (first, 100.0),
            (player, 101.0),
            (second, 102.0),
            (player, 200.0),
            (first, 201.0),
            // A takedown rewrites the data without a new clock.
            (first, 201.0),
            // The race ending on the second AI car: no lap.
            (second, -205.0),
        ] {
            let mut message = vec![0x02];
            message.extend_from_slice(&u32::to_le_bytes(car));
            message.push(1);
            let data = u64::from(clock.abs().to_bits()) << 4;
            message.extend_from_slice(&data.to_le_bytes());
            message.resize(22, 0);
            if clock < 0.0 {
                message[14] = 0x14;
            }
            fake.host_race_mark(&message);
        }
        let standings = fake.host_standings(1000);
        assert_eq!(
            standings,
            serde_json::json!([
                {"place": 1, "car": 1, "pid": 1000, "ai": false, "laps": 2, "time_ms": 200_000},
                {"place": 2, "car": 2, "pid": null, "ai": true, "laps": 2, "time_ms": 201_000},
                {"place": 3, "car": 3, "pid": null, "ai": true, "laps": 1, "time_ms": null},
            ])
        );
    }

    #[test]
    fn a_silent_guest_holds_no_stage_up() {
        let start = Instant::now();
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        let mut out = Vec::new();
        for pid in [1000, 1001] {
            fake.want_guest(pid, None, String::new());
            let peer = fake.peers.get_mut(&pid).expect("peer");
            peer.established_sent = true;
            peer.guest_state = 2;
        }
        fake.host_race_start(1000, start, &mut out);
        fake.host_races.get_mut(&1000).expect("race").stage = Stage::Setup;
        fake.peers.get_mut(&1000).expect("peer").guest_state = 6;
        // The other one is still heard from, so it is waited for.
        let now = start + Duration::from_secs(5);
        fake.host_race_step(now, &mut out);
        assert_eq!(fake.host_races[&1000].stage, Stage::Setup);
        let now = start + Duration::from_secs(60);
        fake.peers.get_mut(&1000).expect("peer").last_seen = now;
        fake.host_race_step(now, &mut out);
        assert_eq!(fake.host_races[&1000].stage, Stage::Gathered);
    }

    #[test]
    fn tracks_rotate_within_the_mode() {
        assert_eq!(next_track(0, 4), 5);
        assert_eq!(next_track(3, 10), 0);
        assert_eq!(next_track(7, 11), 12);
        assert_eq!(next_track(7, 14), 11);
    }

    #[test]
    fn a_crashed_guest_is_dropped_and_the_race_goes_on() {
        let start = Instant::now();
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        let mut out = Vec::new();
        for pid in [1000, 1001] {
            fake.want_guest(pid, None, String::new());
            let peer = fake.peers.get_mut(&pid).expect("peer");
            peer.established_sent = true;
            peer.guest_state = 2;
        }
        fake.host_race_start(1000, start, &mut out);
        let station = 0x00C0_0002;
        fake.peers.get_mut(&1000).expect("peer").peer_station = station;
        let now = start + GONE + Duration::from_secs(1);
        fake.peers.get_mut(&1001).expect("peer").last_seen = now;
        fake.host_race_step(now, &mut out);
        assert!(!fake.peers.contains_key(&1000));
        assert!(fake.host_races.contains_key(&1001));
        // Still in the lobby here, so its station is deleted at once.
        assert!(fake.departed.is_empty());
        let gone: Vec<u32> = fake.take_gone().iter().map(|gone| gone.pid).collect();
        assert_eq!(gone, [1000]);
    }

    #[test]
    fn a_newcomer_to_a_race_is_told_of_it_with_no_stand_in_there() {
        let start = Instant::now();
        let config = SeatWarmerConfig {
            mode: 0,
            track: 4,
            difficulty: 1,
            grace: Duration::from_secs(4),
        };
        let mut fake = FakeStation::new_seat_warmer(1024, "ARMSTRONG", config);
        fake.host_race_on = true;
        let mut out = Vec::new();
        for pid in [1000, 1001] {
            fake.want_guest(pid, None, String::new());
            let peer = fake.peers.get_mut(&pid).expect("peer");
            peer.established_sent = true;
            peer.guest_state = 2;
        }
        fake.host_race_start(1000, start, &mut out);
        fake.host_races.get_mut(&1000).expect("race").members = vec![1000];
        fake.peers.get_mut(&1001).expect("peer").host_synced_at = Some(start);
        fake.tick(start + Duration::from_secs(5));
        assert!(fake.host_races[&1000].greeted.contains(&1001));
    }

    #[test]
    fn race_clock_reads_a_recorded_finish() {
        // The player's finish, shown as 05:07:06.
        let clock = race_clock(&[0x64, 0x89, 0x98, 0x39, 0x94]);
        assert!((clock - 307.067).abs() < 0.001, "{clock}");
    }

    #[test]
    fn updater_creates_carry_one_zero_byte() {
        let mut fake = FakeStation::new(1024, "ARMSTRONG");
        fake.want_peer(1000, None, String::new());
        let message = fake.empty_blob_create(1000, own(CLASS_PLAYER_UPDATER, 1));
        assert_eq!(message.len(), 27);
        assert_eq!(&message[17..], &[2, 5, 0, 0, 0, 1, 0, 0, 0, 0]);
    }
}
