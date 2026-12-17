# Stand-in AI driving

Status: design + first implementation (2026-12-17). The recorded-profile path
is wired into the stand-in station behind `SPLITSECPC_STANDIN_AI=1`; it has
unit tests only and has not been live-tested in the retail game yet. The
existing host-follow replay remains the fallback when a track has no profile
and stays available for comparison. Production has not enabled this mode.

## Why not a byte replay

A stand-in car is a remote car to every real game. Receivers extrapolate its
position from its velocity and its orientation from its angular velocity
between updates, so arbitrary recorded bytes or a copy of the host car do not
make an independent, physically plausible driver. Earlier tests proved the
protocol side by replaying the room host's class-29 state behind the host
(`SPLITSECPC_STANDIN_AI` host-follow), but the goal is a stand-in that drives
its own car from real recorded driving data.

The rules for this work (originally kept in the 2026-12-16 planning note):

- drive stand-ins from real recorded driving data, not a blind byte replay;
- use a closed-loop vehicle model over a per-sector track model with heading,
  speed, width and successors;
- recordings must carry the car model (`Musclecar_`, `Supercar_`, `Truck_`,
  `Unique_`) so speed and handling match the car the stand-in drives;
- write our own controller from our own recordings; reading the game's code
  for understanding is allowed, copying decompiled logic is not.

## Inputs and profile

Each track gets a [`DriveProfile`] JSON document stored in the database table
`road_drive_profiles` (migration `0009_road_drive_profiles.sql`). It is built
from two things the server already has:

- the track's road map (`src/roads.rs`): solved node origins, measured road
  width/edges (`a` and `b`), and pruned directed links;
- up to the latest 32 recorded replays for that track (`matches.replay_file`);
  only races where a car completed a full lap contribute.

Replays now also expose each sender's own player car model: the replay reader
collects class-25 dataset-2 messages (`raceprotocol::car_models`) into
`Replay.models`. AI cars have no player-setup message in the race traffic, so
their model is not recorded and their samples only feed the overall sector
profile, not a per-model profile.

The profile has one `DriveSector` per road-map node:

| Field | Meaning |
|---|---|
| `node` | game track node (`place \| extra << 8`) |
| `origin` | tile origin (the frame car-state positions are relative to) |
| `center` | midpoint of measured road edges `a`/`b` |
| `heading` | unit forward vector in raw x/z, averaged from the busiest incoming/outgoing link directions |
| `half_width` | half the measured drivable width, metres |
| `successors` | outgoing links, highest recorded crossing support first (route-change branches remain as alternatives) |
| `overall` | speed percentiles (p25/p50/p85/p95 and sample count) over every usable recording at the node |
| `models` | the same percentiles keyed by recorded player car model |

Speed samples come from consecutive frames of the same sender and car object
on the same node, using local-position displacement (world differences are the
same within one node) over the recording's time gap; frames with non-finite
values, `0xFFFF` nodes, implausible speeds outside 1-80 m/s or gaps outside
20-750 ms are ignored. This is deliberately measured from positions rather
than raw sender velocity, whose scale differs per machine and is calibrated
separately by `roads::fold`.

## Closed-loop model

`src/standin_drive.rs::StandinDrive` runs one stand-in car:

1. It starts on the first successor-bearing sector with a small along-link
   offset and alternating lane fraction (`±0.28` of half width) to keep two
   stand-ins from overlapping. The seed (station PID) chooses deterministically
   between route branches; it does not alternate routes per lap.
2. Steering is pure-pursuit-like: it projects the car onto the current link
   and aims at a look-ahead point on the successor polyline
   (`max(12 m, 0.9 s × speed)`), so it starts turning before the next node.
3. Target speed is the profile median for the stand-in's car model when that
   model has recorded samples, otherwise the overall median scaled by the
   game's car rating table (`0.85 + 0.30 × rating`). The target is reduced for
   the upcoming turn angle and current heading error, and acceleration,
   braking and lateral grip scale with the car rating.
4. It integrates yaw rate and forward speed with a 0.5 s dt cap. A sector
   boundary is crossed when the projected distance reaches the next node
   within the road corridor (or within 4.5 m of it).
5. Each update packs the state into the game's 23-byte class-29 dataset-1
   form:
   - offsets 0-5: local x/y/z as half-precision floats from `node.origin`;
   - offsets 6-13: velocity x/y/z and angular velocity x/y/z as the game's
     10-bit floats, with accelerate/brake 2-bit inputs in bits 60-63;
   - offsets 14-17: smallest-three orientation quaternion from the yaw;
   - offsets 18-19: the stand-in session's 15-bit clock, supplied per peer;
   - offset 20: steering quantised to the game's 15 levels
     (`0, 18, ..., 127, ..., 254`);
   - offsets 21-22: current node index.
   Velocity, yaw rate and orientation are generated from the same integrated
   state, so a receiver's extrapolation agrees with the next update.

The model deliberately does not use the host car's position, velocity or
handling in AI mode. It still reads the host's setup (track, seed, difficulty,
cars) to pick the car model and select the profile, and it still echoes the
host's slot/gather lifecycle messages required by the race protocol.

## Wiring and operations

- Migration: `splitsecpclive migrate` applies
  `0009_road_drive_profiles.sql` before deploying a server that reads profiles.
- Building profiles: `splitsecpclive drive rebuild <track|all>` (needs
  `SPLITSECPC_DATABASE` and `SPLITSECPC_REPLAY_DIR`) compiles and stores them.
  Normal `after_match` road-map updates also try a best-effort rebuild for
  every track whose road map was rebuilt. A server with a missing profile
  table or empty profile row logs and keeps using the old path.
- Runtime: `SPLITSECPC_STANDIN_AI=1` (off by default; requires peer stand-ins)
  makes a stand-in stay in the race at peer state 9. At race load it looks up
  `accounts.drive_profile(track)`; if present it drives with `StandinDrive`.
  Otherwise it falls back to the existing lagged host-follow replay
  (`follow_history`). `track` is read from the host's class-24 GameSetup
  message (peak stream byte 2).
- No wire-format, control-protocol or saved-state-layout change was made. The
  new table is optional to old servers/tunnels; `FakeStation`'s new fields are
  not in its saved binary, so a server restored mid-race falls back to
  host-follow until the next setup message supplies the track.

## Limitations and next validation steps

- The implementation is unit-tested (profile geometry/speeds, model loop,
  wire packing, FakeStation selection and fallback) but not yet live-tested
  with the retail game. The live lab should verify that stand-ins follow the
  recorded line, stay in the corridor, and remain plausible to a watching
  client, then compare their speed/lap timing against the recording.
- Route-change power plays are not simulated: `successors` contains both
  branches, and the seed chooses a deterministic branch at each split. This is
  valid where both routes close the lap, but dynamic section opening/closing
  from power-play events is future work.
- Per-model profiles only contain models real players drove in the recordings;
  missing models use the rating-scaled overall profile.
- Replays captured before this change still contain class-25 messages (the
  reader now extracts them), so existing recordings can be compiled without
  re-recording, as long as the player's car model message is in the `.race`
  file.
- Once live-verified, `SPLITSECPC_STANDIN_AI` can be enabled in production
  after running the migration and `drive rebuild`; until then it stays off.
- Do not tune or copy the game's AI logic into this module; changes should be
  justified by test races and recordings only.
