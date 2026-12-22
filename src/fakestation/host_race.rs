//! Experiment (`SPLITSECPC_SEAT_WARMER_HOST=1`, off by default): the seat
//! warmer stays the host after the guest has synced and takes it, with a
//! stand-in as the third station, from the lobby to a started race, with no
//! AI cars yet (`docs/server-host.md`, step
//! 1). Messages and their order follow a recorded two-player race; a race has
//! started this way with the game once. Finishing, results and rematches
//! are not handled, and the state is not kept across a restart.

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
/// Say so (once) when the guest holds a stage up this long.
const STUCK: Duration = Duration::from_secs(20);
const TRUCKS: u32 = 8;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Stage {
    /// Room state 1, naming when the countdown ends.
    Countdown,
    /// Room state 2, the last 5 s; setup is due.
    Locked,
    /// Our player data and peer state 3 sent; the race's shared objects and
    /// the room state naming the cars are due.
    Announced,
    /// Peer state 4 sent; our updaters and the slots naming them are due.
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
    /// The guest left the race; nothing more is sent.
    Over,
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
}

const fn own(class: u32, index: u32) -> u32 {
    (class << 22) | index
}

/// Our handle for a class made at race setup (29, 30, 31, 33): object `index`
/// of ID block 2. The two stations that join us are granted blocks 0 and 1
/// for these (`CLS5_OBJECTS`, one up for the second), and a handle of ours in
/// a joiner's block made it drop back to the lobby.
const fn race_own(class: u32, index: u32) -> u32 {
    own(class, 0x200 | index)
}

impl FakeStation {
    /// Every station in the race `lead` (the real guest) is waiting for, in
    /// station-number order.
    fn host_guests(&self, lead: u32) -> Vec<u32> {
        let mut guests: Vec<(u32, u32)> = self
            .peers
            .iter()
            .filter(|(&pid, peer)| pid == lead || peer.established_sent)
            .map(|(&pid, peer)| (peer.peer_station, pid))
            .collect();
        guests.sort_unstable();
        guests.into_iter().map(|(_, pid)| pid).collect()
    }

    fn host_state(&self, state: u8) -> Vec<u8> {
        self.update_message(own(CLASS_PEER_GAME_STATE, 1), 1, &[state])
    }

    /// Starts the race with `pid`, once it has stayed the grace period.
    pub(super) fn host_race_start(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        if self.host_races.contains_key(&pid) {
            return;
        }
        if let Some(peer) = self.peers.get_mut(&pid) {
            // The guest may ask for object IDs again for the race.
            peer.kind0_answered_mask = 0;
        }
        let event_start = self
            .station_clock(now)
            .wrapping_add(COUNTDOWN.as_millis() as u32);
        self.host_races.insert(
            pid,
            Race {
                stage: Stage::Countdown,
                since: now,
                stuck_logged: false,
                event_start,
                last_car: now,
                last_progress: now,
            },
        );
        log_info!(
            "Stand-in: seat warmer {} hosting a race for PID {pid}: countdown",
            self.pid
        );
        let stamp = self.host_stamps.get(&pid).copied().unwrap_or(0);
        let room = self.host_room_state(pid, stamp, 1, false, now);
        self.send_to_guests(pid, &[room], now, out);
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
        let stamp = self.host_stamps.get(&pid).copied().unwrap_or(0);
        let mut messages =
            vec![self.empty_blob_create(pid, race_own(CLASS_PHYSICS_OBJECT_UPDATER, 1))];
        for index in 1..=TRUCKS {
            messages
                .push(self.empty_blob_create(pid, race_own(CLASS_NEMESIS_TRUCK_UPDATER, index)));
        }
        messages.push(self.host_room_state(lead, stamp, 5, true, now));
        messages.push(self.host_state(4));
        self.send_bundle(pid, &messages, now, out);
    }

    /// Our car's updaters and the slot naming them.
    fn host_race_cars(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let name = self.name.clone();
        let stream = self.slot_stream(
            race_own(CLASS_GAME_MODE_UPDATER, 1),
            1,
            own(CLASS_PEER_GAME_STATE, 1),
            own(CLASS_PLAYER_SETUP, 1),
            race_own(CLASS_PLAYER_UPDATER, 1),
            true,
            &name,
        );
        let messages = vec![
            self.create_message(pid, race_own(CLASS_GAME_MODE_UPDATER, 1), &[0; 16]),
            self.empty_blob_create(pid, race_own(CLASS_PLAYER_UPDATER, 1)),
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
    /// naming every car's slot (ours, then by station) and the trucks.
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
        let mut slots = vec![own(CLASS_PLAYER_DO_HANDLES, 1)];
        for guest in self.host_guests(lead) {
            let slot = self.peers.get(&guest).and_then(|peer| {
                peer.objects
                    .iter()
                    .filter(|(_, (class, _))| *class == CLASS_PLAYER_DO_HANDLES)
                    .map(|(&handle, _)| handle)
                    .max()
            });
            slots.extend(slot);
        }
        let event_start = self.host_races[&lead].event_start;
        let clock = self.station_clock(now);
        let mut stream = vec![0u8; 97];
        stream[..4].copy_from_slice(&stamp.to_le_bytes());
        if cars {
            for (index, slot) in slots.iter().take(8).enumerate() {
                stream[8 + 4 * index..12 + 4 * index].copy_from_slice(&slot.to_le_bytes());
            }
            for index in 0..TRUCKS as usize {
                let truck = race_own(CLASS_NEMESIS_TRUCK_UPDATER, index as u32 + 1);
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

    /// Moves the race on as far as the guest's state allows, and keeps our own
    /// car and the load progress coming. Called after the guest's datagrams
    /// and on the station tick.
    pub(super) fn host_race_step(&mut self, pid: u32, now: Instant, out: &mut Vec<Out>) {
        let Some(race) = self.host_races.get(&pid) else {
            return;
        };
        let (stage, since) = (race.stage, race.since);
        let Some(lead_state) = self.peers.get(&pid).map(|peer| peer.guest_state) else {
            return;
        };
        // A stage is passed when every station has reached it.
        let guests = self.host_guests(pid);
        let guest = guests
            .iter()
            .filter_map(|to| self.peers.get(to).map(|peer| peer.guest_state))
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
                    self.host_race_cars(to, now, out);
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
                    self.send_placed_event(to, now, out);
                }
                self.host_stamps.insert(pid, start);
                Some(Stage::Racing)
            }
            _ => None,
        };
        // 2 is the lobby, 11 results and 12 an aborted load: after setup any
        // of them means the guest is out of the race.
        let left = !matches!(
            stage,
            Stage::Countdown
                | Stage::Locked
                | Stage::Announced
                | Stage::Created
                | Stage::Setup
                | Stage::Over
        ) && matches!(lead_state, 2 | 11 | 12);
        let next = if left { Some(Stage::Over) } else { next };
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
            && !matches!(stage, Stage::Countdown | Stage::Racing | Stage::Over)
            && now.duration_since(since) >= STUCK
        {
            race.stuck_logged = true;
            log_warn!(
                "Stand-in: seat warmer {} race for PID {pid} stuck at {stage:?} (guest peer state {guest})",
                self.pid
            );
        }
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
        for to in guests {
            if progress_due {
                self.send_race_progress_event(to, now, out);
            }
            if car_due {
                // Our own car has nobody to drive it: parked under the track.
                let clock = self.clock_for(to, now);
                let state = Self::parked_state(&self.peers[&to], clock);
                let message = self.update_message(race_own(CLASS_PLAYER_UPDATER, 1), 1, &state);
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
        let mut out = Vec::new();
        assert_eq!(race_own(CLASS_PLAYER_UPDATER, 1), 0x0740_0201);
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
            (1, 2, Stage::Over),
        ] {
            now += Duration::from_secs(seconds);
            fake.peers.get_mut(&1000).expect("peer").guest_state = guest;
            fake.host_race_step(1000, now, &mut out);
            assert_eq!(fake.host_races[&1000].stage, expected, "guest {guest}");
        }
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
