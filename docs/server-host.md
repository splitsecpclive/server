# The server as race host (design study)

Not implemented. What the server would have to do if a seat warmer stayed the
host instead of leaving after the guest has synced (`race-protocol.md`,
"Seat-warmer host station"), and handed the AI cars to the real players'
games.

## Why

The host decides which slots are AI and which station drives each one
(`HostMigrateAIUpdatersLoadBalanced`). A server that hosts could create every
empty slot as AI and hand it to the players, who need no overlay. The
server-side driving of stand-ins would then be unnecessary.

## What the game sends as host

From one recording of a full race with two stand-ins and **no AI cars**
(2026-12-22). Stages are the host's peer state.

| Stage | Host sends, besides clock and pings | Seat warmer today |
|---|---|---|
| lobby | station objects, 21 ID generators and their replies, singletons, own player objects | done, verified live |
| 3 setup | creates classes 30 and 31 (x8); player data and vehicle (25); room state (27); peer state (28) | missing |
| 4 | creates car (29) and game mode (33) updaters; slot update (26); ID generator updates (5) | missing |
| 6, 7 | class 0 subtype-1 registrations (5 to each peer); peer state | missing |
| 8 | room state stamp; race progress event `0x6f` | missing |
| 9 racing | car-state event `0x67`; `0x6f` about every 5 s; car updates for its own cars; game mode data (33) at laps | missing |
| 10 finishing | room state; game mode data; peer state | missing |
| 11 results | deletes car, game mode, physics and truck objects; updates setup (24), player (25) and slot (26) | missing |
| 2 lobby | the same deletes and updates again, room state, peer state | missing |

The game also drives the room through its own states (`0x881090`,
`game-internals.md`): waiting for peers to load, deciding that someone has
finished, returning to the lobby. A server host has to make those decisions.

## A full-grid race, message by message

**Seen** in a production recording of a two-player race (read 2026-12-22).
H is the host's game, G the guest's; times are from the first setup object.

| s | Who | Messages |
|---|---|---|
| 0.00 | H | room state; player data; peer state 3; creates 30 (x1) and 31 (x8); per AI car a game mode updater (33), a car updater (29) and a slot (26), six times |
| 0.04 | H | room state; peer state 4 |
| 0.06 | G | player data; peer state 3, then 4 |
| 0.07 | H | creates 33 and 29 for its own car, and updates its own slot to name them |
| 0.12 | G | creates its own 33 and 29, updates its slot; peer state 6 |
| 0.17 | H | peer state 6 |
| 0.21 | H | the handover (below); room state; peer state 7 |
| 0.25 | G | echoes each handed slot update twice; one `0x08` per handover create; peer state 7 |
| 8.95 | H | peer state 8 |
| 10.78 | G | peer state 8 |
| 10.81 | H | race progress `0x6f`; room state; peer state 9. Both games send car updates within 40 ms |
| 16 | both | car state `0x67` |
| 25 | both | first game mode data (33) |
| 254 | H | peer state 10; the guest stays at 9 |
| 271 | G | slot update and class 0 subtype-1 creates (handing the AI cars back); peer state 11 |
| 271 | H | `0x08` acks; player data; peer state 11 |
| 275 | G | player data; creates; peer state 2 |
| 276 | H | player data; slots; deletes 26, 29, 30, 31, 33; peer state 2; room state |

Object create bodies after the master handle are `02`, `u32` bytes to the
end, `u32` blob length, blob: one zero byte for 29, 30 and 31, and `01` plus
16 zero bytes for 33.

### The handover

The host creates all six AI cars itself (slot indices 2 to 7) and hands every
second one to the guest, with four of the eight trucks (31). For each of the
three cars it sends a slot update (local 0, human 0) naming the car and game
mode handles. It then sends one class 0 subtype-1 create per object handed
over, 13 here (slot, car and game mode for three cars, and four trucks):

    10 <counter> 01000000 <class 0 handle> c000 <handed object handle>
    0200c000 03 01000000 00 0200c000

`0200c000` is the guest's station (`0x00C00002`). The guest creates nothing.
It echoes each slot update twice and answers each create with `0x08`, counter
= the class 0 handle index. From then on it sends car updates and game mode
data for those cars, so it drives them and reports their laps.

## Not known

1. **One player taking all the AI.** The recordings have two players, four
   cars each. Whether one guest accepts and drives all seven is untested.
2. **The server's own car.** The host station is a player with a slot. Whether
   that slot can be handed to a guest as AI, or left out, is untested. If not,
   one car in the race has nobody driving it.
3. **Results.** A guest reports laps for the AI cars it is handed (above).
   Whether the server, as host, has to send anything of its own for the
   results screen is not established.
4. **AI in a public race.** A public race normally ran with its three
   participants only. Whether a guest accepts AI slots there is untested.
5. **The countdown.** No countdown event (`0x69`) is in the recording; what
   starts the countdown on the guest is not identified.

## Order of work

1. Have a seat warmer stay as host and get one guest from lobby to a started
   race, with no AI. This proves the stage machine.
   Built (`src/fakestation/host_race.rs`, `SPLITSECPC_SEAT_WARMER_HOST=1`),
   not yet tried with the game.
2. Add AI slots and hand all of them to the guest. This answers 1 to 4.
3. Finish, handback, results, rematch.

## Tried with the game (2026-12-22)

Step 1 works as far as the start: on a local server a stand-in joined the
hosted lobby as station 2, the retail game (station 3) listed all three,
counted 35 s down, locked at 5, went through setup and was racing (peer state
9), as was the stand-in. One race, one machine.

What it took, beyond the messages a recorded host sends:

* The room state's byte 88 is a state, not a change counter; a counter gave the
  guest "setup" where "locked" was due, and its countdown read as over
  (`game-internals.md`, "Room state values").
* State 1 with the countdown's end 30 s ahead, then state 2 at that time.
* A stand-in still holding a session with the player from an earlier join has
  to drop it, or it never greets them.

Not handled: finishing, results, rematches, AI cars, a second real guest, and a
restart during the race. The host's own car is parked under the track.
