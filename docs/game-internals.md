# Game internals

What the game's own code says about race traffic and car state. Read from
`SplitSecond.exe` (32-bit, image base `0x400000`, no ASLR, so the addresses
below are fixed) with `dumpbin /disasm`, its RTTI and its NetZ DDL strings.
The wire format that follows from it is in `race-protocol.md`. The local tools
that use it are in `mods/local-state` (`carstate.py`, `carmem.py`).

Each statement is marked as in `race-protocol.md`, plus:

- **Read**: read from the code, not yet seen at run time.
- **Checked**: read from the code and matched against logged traffic.

## Sending

**Checked.** Every send in three logged races (about 14,000 datagrams) came from
one call site: a generic socket wrapper (`0x5D3700`, retail build) that calls
`WSASendTo` through a function pointer in the socket object. Sends are
overlapped. Its callers lead into the Quazal transport, then virtual dispatch,
so call stacks at the send do not reach the game's serialisers. The way in is
the class names.

**Read** (2026-12-12, retail build `D:\Prog\Disney Interactive Studios\Split
Second\SplitSecond.exe`, the same `.text` layout as the Steam build): the
wrapper has two callers, at `0x5E0B7A` and `0x5E17DD`, inside the Quazal
library's stream/endpoint code. The Steam build encrypts
`0x401000`–`0x6DE000` of `.text` on disk (SecuROM decrypts it at load; the
retail build leaves the same range in plaintext, and 1208 of 1946 `.text`
pages are byte-identical between the builds). Addresses below are the retail
build's; in the encrypted range they apply to the live process only approximately
(the Steam live call site read from the logger was `0x5D3814`, inside the same
wrapper).

The wire format that follows from the transport is in `race-protocol.md`
("Peer sessions", "NetZ packets", "Joining, starting and finishing").

## Duplicated objects

**Read.** Race state travels as NetZ duplicated objects (DOs), each with a
dataset (DS) generated from a DDL file (`.\NetZ\cATVNet*DDL.cpp`):

| DO | Dataset | Carries |
|---|---|---|
| `cATVNetDOPlayerUpdater` | `cATVNetDSPlayerUpdater` | car updates (below) |
| `cATVNetDOPhysicsObjectUpdater` | `cATVNetDSPhysicsObjectUpdater` | physics objects |
| `cATVNetDONemesisTruckUpdater` | `cATVNetDSNemesisTruckUpdater` | trucks |
| `cATVNetDOGameModeUpdater` | `cATVNetDSGameModeData` | game mode |
| `cATVNetDOPlayerSetup` | `cATVNetDSPlayerData`, `cATVNetDSVehicleData` | players and cars |
| `cATVNetDOPlayerDOHandles` | `cATVNetDSPlayerDOHandles` | each slot's DOs |
| `cATVNetDOPeerGameState` | `cATVNetDSPeerStateData` | peer state |
| `cATVNetDOGameSetup` | `cATVNetDSGameSetupData` | race setup |
| `cATVNetDORoomState` | `cATVNetDSRoomStateData` | room |

The Quazal framework DOs on the same protocol. Class IDs pinned
2026-12-13 by scanning the running host game (vtable -> instances ->
handle at `+0x3C`; see `race-protocol.md` for the method):

| DO | Dataset / methods | Carries |
|---|---|---|
| `Quazal::_DO_Station` | `m_dsConnectionInfo`, `m_dsIdentification`, `m_dsInfo`, `m_dsStationState`; method `SignalAsFaulty` | station URLs and state (class 3) |
| `Quazal::_DO_Session` | `m_dsSessionInfo`, `m_dsUserDefinedState`; methods `RetrieveURLs`, `SynchronizeTermination` | session attributes text (class 4) |
| `Quazal::_DO_IDGenerator` | dataset `m_oMasterRange`; method `RequestIDRangeFromMaster` | ID ranges; the joiner's kind-`0x00` events target these (class 5) |
| `Quazal::_DO_PromotionReferee` | methods `ConfirmElection`, `DeclinePromotion`, `ElectNewMaster` | master-election referee singleton (class 6) |
| `Quazal::_DO_SessionClock` | methods `AdjustTime`, `SyncRequest`, `SyncResponse` | clock pulses (class 18) |
| `Quazal::_DO_cLiveDOStation` | dataset `mStation` | per-game station object for the live-update session (class 19) |
| `Quazal::_DO_cLiveDORoom` | dataset `mCounts` | live-update room counts (class 20) |
| `Quazal::_DO_cNetChatParticipant` | — | per-game chat participant object (class 22) |
| `Quazal::_DO_cDOMessages` | methods `ProcessMessage` (15), `ProcessMessageWithBuffer` | game message pump singleton (class 23) |
| `Quazal::_DO_RootDO` | methods `AddDuplicationLocation`, `DeleteDuplication`, `RemoveFromCachedDuplicationSet` | base of all DOs; class 0's registration objects are unpinned (no live instances found) |

`Quazal::_DO_DefaultCell` (dataset `m_dsParam`) has a vtable in the
retail executable but no live instances in a lobby host process: not a
race-tunnel wire class there.

`cATVNetEventSlotManager` assigns them to slots, migrates updaters between
stations and fills empty slots with AI (its log strings describe this).

## Car update

**Checked.** `cATVNetDOPlayerUpdater` (vtable `0xC2F944`) holds its dataset at
DO+0x58. The dataset's stream writer is `0x8878B0` and reader `0x877890`; they
write 3×2, 8, 4, 2, 1 and 2 bytes, which is the 23-byte car state of
`race-protocol.md`.

| Function | Address |
|---|---|
| Pack float state into the dataset | `0x885000` |
| Unpack (the inverse, for remote cars) | `0x885130` |
| Out-of-order check on receipt (15-bit clock, half range) | `0x885320` |
| Float ↔ half (position) | `0x885C60` / `0x885D30` |
| Float ↔ 10-bit float (motion) | `0x885E00` / `0x885ED0` |
| Motion u64 pack / unpack | `0x886150` / `0x885FE0` |
| Quaternion pack / unpack (smallest three) | `0x885890` / `0x885AC0` |
| Quaternion component quantise / dequantise | `0x885790` / `0x885820` |
| Largest quaternion component | `0x885720` |
| Pedal and steering quantiser | `0x7C1640` (inverse `0x7C16B0`) |

The float state the packer reads (0x60 bytes):

| Offset | Field |
|---|---|
| +0x00 | u16 track node index |
| +0x04 | position x, y, z, relative to the node |
| +0x14 | orientation quaternion x, y, z, w |
| +0x24 | velocity x, y, z |
| +0x34 | angular velocity x, y, z |
| +0x44 | steering |
| +0x4C | accelerate |
| +0x50 | brake |
| +0x54 | age in seconds (unpack only: clock difference × 0.001, 0 above 5 s) |
| +0x5C | passed through from the caller |

## Live objects and their handles

**Checked** on 2026-12-08 in a lobby and in a race. The `cATVNetDO*`
vtables, from the RTTI (complete object locator, then the vtable after the
pointer to it):

| Vtable | Class |
|---|---|
| `0xC2DC14` | `cATVNetDOGameModeUpdater` |
| `0xC2F434` | `cATVNetDORoomState` |
| `0xC2F4F4` | `cATVNetDOGameSetup` |
| `0xC2F634` | `cATVNetDOPlayerDOHandles` |
| `0xC2F7EC` | `cATVNetDOPlayerSetup` |
| `0xC2F944` | `cATVNetDOPlayerUpdater` |
| `0xC2FB6C` | `cATVNetDOPeerGameState` |
| `0xC3013C` | `cATVNetDOEventBase` |
| `0xC30284` | `cATVNetDONemesisTruckUpdater` |
| `0xC3050C` | `cATVNetDOPhysicsObjectUpdater` |

In every one, `+0x3C` is the object's own handle (as in its messages,
`race-protocol.md`) and `+0x14` the handle of the station that masters it
(`0x00C00001`, `0x00C00002`: one per game). `cATVNetDOPlayerDOHandles` also
holds the player's peer state (`+0x70`) and setup (`+0x74`) handles. The
dataset is at `+0x58` (as for the car updater); in the game mode updater,
those are the 16 bytes it sends. A game mode updater changed master at a
race's finish, from one game to the other.

## Countdown and slot management

**Checked** (retail build, 2026-12-12, decompiled with Ghidra; `FUN_` names
are Ghidra's):

| Function | Address | What it does |
|---|---|---|
| countdown gate | `0x873C40` | Returns 1 only if the human count (`0x873540`) reaches the required number **and** every gathered slot object is a valid human slot (`0x8843B0`: byte at object `+0x5C`). The required number is 3 when `DAT_00D6F830+0x5C == 1` and that object's `+0xB0` is 0, else 2, or 1 when the manager's `+0x180` flag is set. Failing the human check logs "Can't start countdown - there's still a non-human cATVNetDOPlayerDOHandles around!" (`0xC2C028`, referenced at `0x873E3F`) |
| start countdown | `0x870340` | Requires the room-state object (`+0xB8`) and room state 1 (`0x880FE0`), then `0x8807F0` starts it. Its log strings are at `0xC2BBD0`/`0xC2BC14` (referenced `0x870373`/`0x87034E`) |
| human count | `0x873540` | Counts gathered objects whose type (`0x59AA60`) is not 4 |
| `Peer_HasAllPlayerDOHandles` | `0x878170` | For slots 0–7 of the room state at `0x00D91E70`: the slot duplicate must be valid and its referenced objects valid (`0x877E40`); logs at `0xC2CBE0`… (`0x8782ED`) |
| `Host_PopulateSlots` | `0x87B1A0` | Per slot: a human slot is kept, a non-human one the host now owns is deleted ("deleting an AI … that we've become an owner of…", `0xC2D538`), an empty one gets AI objects created ("Created AI DOs in slot %d", `0xC2D630`, referenced `0x87B80C`) |
| `HostMigrateAIUpdatersLoadBalanced` | `0x87A4D0` | Per AI slot, picks the next person in rotation (`0x879190`); keeps the updater when the target is the host's own station, otherwise migrates it (`0x87A0C0`). With no target it logs "there's no one we can migrate AI players to!" (`0xC2D278`, referenced `0x87A677`) and gives up |

So a third station starts a public race by replicating a valid human slot
(setup and peer-state objects valid beside it) before any AI slot objects
exist; the race setup then populates AI slots and migrates their updaters
round-robin over the human stations. `src/fakestation.rs` plays that part;
which AI cars it is handed in a three-station race is the rotation in
`0x879190`, not yet decompiled.

Dataset field names read from the DDL registrations (`.data`): the player
slot dataset carries `mStartedAsHumanPlayer`, `mPlayerUpdater`,
`mPlayerSetup`, `mPeerState`, `mIsHumanPlayer`, `mEventUpdater`,
`mPhysicsHandle`, `mXUID`, `mIsHeadsetAttached`, `mActiveIndex`; the game
setup dataset `mTrack`, `mGameModeIndex`, `mAIDifficulty`,
`mRankedMatchStartTime`, `mSessionClockTime`; the room state dataset
`mNumPlayers`, `mEventStartTime`, `mTotalSlots`, `mInviteSlots`. The wire
layouts that follow from the captures are in `race-protocol.md`.

## When the host creates and hands out AI cars

**Read** (2026-12-22, Steam build, static only; not tried live).
`0x881090(state)` changes the room state and runs that state's work:
entering state 5 calls `Host_PopulateSlots` (`0x87B1A0`), entering state 6
`HostMigrateAIUpdatersLoadBalanced` (`0x87A4D0`). Neither has another
caller. The per-state tick `0x881DB0` (jump table `0x881EA0`) goes from
state 2 straight to 5, and state 5 waits for the peers to load. So AI slots
are filled during race setup only: no path was found that gives a car to
the AI mid-race. A slot that is empty when state 5 is entered should get a
host-owned AI car (**assumed**).

A stand-in cannot use this in a public lobby by leaving early: the state-1
tick (`0x881750`, the countdown) returns the room to the lobby as soon as the
human count (`0x873540`) drops below `0x871680` (3 in a public race), and the
slots are filled right after state 2, with no gap to leave in.

## A public lobby from the first join to race start

The wire layouts are in `race-protocol.md` ("What a stand-in station must
do"). This is the order the sessions and objects move in, and what each
side waits for. **Verified** means seen with the game (the 2026-12-13/14
captures and live runs); **assumed** is inferred from the decompiled
functions above.

1. **The host's lobby (verified).** The host creates a public lobby and
   joins it. The game calls `LaunchSession` about 30 ms after creation,
   before anyone else is in; the server answers it as registration (a
   conversation id), not as a start, and the lobby stays open. That call
   starts nothing.
2. **The participant count (server policy; verified live 2026-12-14).**
   The game starts a public race with three participants. The server tops
   a public lobby up with stand-ins to that count: two beside a solo host,
   one beside two real players, none once three real players are in
   (`src/matchmaking.rs`, `refresh_standin`). The top-up waits
   `SPLITSECPC_STANDIN_DELAY_SECS` (default 12 s) after the lobby is
   created, so a late guest can still join a lobby that is not counting
   down yet. A guest who joins during the countdown cannot sync with the
   host (seen live 2026-12-12: the host does not complete a new station's
   join while its countdown runs, and the guest times out after ~6.5 s;
   reconfirmed 2026-12-16 with a ~7.3 s timeout). A prompt join arriving
   inside the 12 s waiting window does work end to end once the stand-in's
   block is the majority of the host's method responses to its kind-0
   events.
   **Seat-warmer variant (verified live 2026-12-16/17, ThinkPad guest):**
   with `SPLITSECPC_SEAT_WARMER=1` the pre-hosted public lobby's host is a
   fake station that speaks the host side of this same exchange. The guest
   maps at once, sends all 21 kind-0 IDGenerator requests in one burst, gets
   the captured answer pairs, then creates its own classes 28/22/19/25/26 at
   block 1 (station datasets 1 and 4 first). The host sends its own player
   objects only after seeing the guest's slot create, both sides reach lobby
   state, and after the 4 s grace the fake host disconnects and the lobby is
   removed with `NOTIFY_GONE`. The guest stays alive and creates a fresh
   public lobby (it becomes owner/host) ~8 s after the leave. The former
   host's station is retired completely (its account/PID is not reused as a
   stand-in for the guest's next lobby: the guest game caches that PID from
   the pre-hosted lobby and never sends the NAT probe for its new station
   URL, so behind a relay its tunnel port never learns the guest's address
   and only one stand-in would sync). The server waits up to 20 s for the
   guest's own lobby (`seat_warmer_rejoin`); when the guest registers a
   public lobby it skips the 12 s top-up delay and allocates two fresh AI
   stand-ins (normal 3-participant top-up, AIs leaving as three real players
   fill the lobby); the server also spaces its `NAT` 2 probe requests 400 ms
   apart so both stand-ins get probed. A private guest lobby
   or an expired wait lets a fresh pre-hosted lobby be armed for that mode,
   but only when no real public lobby of that mode is open; a failed
   creation retries after 5 s. By default one seat warmer runs per game
   mode (race, elimination, survival); with no fixed track each picks the
   track of its mode with the fewest folded non-skipped road matches
   (preferring one not already hosted by another seat warmer; race and
   elimination 0-10, survival 11-14), and idle pre-hosted lobbies re-check
   every 5 s and rotate when another track needs road-map data more, without
   restarting the server or touching a lobby with a real guest. Changing a
   player's car in the lobby needs no
   stand-in rename or player-setup rebuild: the static published name and
   slot handles stay, and only class-25 dataset 2 is resent (the mirrored
   host car, or the re-picked AI driver's car with `SPLITSECPC_STANDIN_AI=1`
   from the pick over every peer's latest car model and room-wide seed and
   difficulty, sent to every established peer session), frozen at peer
   state 7. A long-running ThinkPad game
   that was stuck in quickmatch earlier stalled for 35 s/20 s instead; a
   fresh game launch completed the whole exchange in under a second. The
   wire layouts and the reliable-retransmission fix are in
   `race-protocol.md` ("Seat-warmer host station").
3. **A stand-in becomes a station (verified, lobbies 138/139).** With
   `SPLITSECPC_STANDIN_PEER` the stand-in is not a listing: it signs in
   as its own account, gets station URLs that are its own race-tunnel
   ports, and the server asks the host to probe it (`NAT` 2 with the URL),
   so the host's own `0x51` probe reaches `src/fakestation.rs` and is
   answered in the response form. The two PRUDP sessions (the one the host
   opens, and the one the stand-in opens back) then carry the lobby
   exchange, and the fake adopts the host's clock (2 s packet, `0x043C`
   SyncRequest / `0x083C` SyncResponse).
4. **The join exchange (verified).** The host sends the ver-01 mapping:
   `A` is the stand-in's station handle `0x00C0000N`, `B` the host's, then
   the room's station list (a `u16` count, then per station a `u32`
   handle, `u32` URL count and the URLs as length-prefixed text). The
   stand-in answers `0x0d` (B then A) and outcomes the host's class-0
   station registrations by handle index. The host then creates its lobby
   objects: the 21 class-5 IDGenerators, the class-23 message pump and
   the class-27 room state. For each IDGenerator the stand-in sends one
   kind-0 event (`0x0a`, 21 bytes); each generator answers with a dataset-1
   UPDATE (`0x02`, `m_oMasterRange` `[start u32][size 0x3FFFFE]`, `start
   >> 8` is the 0x100 object block, per-class low bytes vary) and a
   method RESPONSE (`0x0b`, 15 bytes, new range `[b0, b1, 0, 0]` at offset
   11). The UPDATE is broadcast to every peer and names every station's
   allocation: two stand-ins requesting in the same host tick both received
   the block-1 UPDATE broadcast before their own response (live 2026-12-17),
   so voting on UPDATEs froze both at block 1 and the host's gather looped
   4 -> 2 every 5 s. The grant for this station is the RESPONSE to its own
   event (the counter matches, delivered only to the requester); the
   stand-in votes only on those responses and sends its own objects as
   soon as it has all 21 responses (the vote still freezes at eight so
   handles already sent never move). Live 2026-12-17 with a solo host and
   two stand-ins: station 2's responses majority block 1, station 3's
   block 2; both created their objects at their own blocks and the host's
   gather ran 0 -> 3 -> 4 -> 6 -> 7 -> 8 -> 9 to the grid in non-AI mode
   (stand-in quits the race at load) and in AI mode (stand-in stays and
   drives). Do not let the station number override the response majority.
   On 2026-12-16 a 2-real + 1-stand-in lobby (host station 1, guest
   station 2, stand-in station 3) answered the stand-in with 15 block-2
   and 6 block-3 responses; the host's copies and the guest's load
   validation used block 2, and forcing the station-named block 3 made
   the guest abort 8 -> 12 at load on both a fast host and a fast guest
   (the same mismatch, not machine timing). With the frozen majority
   (block 2) the guest loaded, and the race started with the two real
   games racing while the stand-in left the race at load as designed
   (ThinkPad host, VM1 guest, public race, 2026-12-16). The same rule
   gave the two stand-ins of a solo host blocks 1 and 2 and reached the
   grid too (2026-12-16). An earlier solo capture (2026-12-14) had seen
   the station-named block arrive as a late answer, which is where the
   wrong station-number override came from. The stand-in then creates classes 19
   (live station), 22 (chat participant), 25 (player setup, mirroring the
   host's vehicle data), 26 (player DO handles) and 28 (peer game state)
   at that block, plus the class-30 physics updater in the host's form,
   and answers the host's equivalent creates; it accepts the AI updaters
   the host migrates to it later (`0x08` answers keyed by the created
   handle's index).
5. **A second station in the same room (verified live 2026-12-14).** A
   newcomer's mapping lists the stations already in the room, and the host
   sends it the existing stations' URLs; each existing guest then opens
   its session to the newcomer, so every station ends up with a session to
   every other. Two stand-ins in one room pair with each other through the
   server's own routing (`set_standin_peers`), and that pairing must not
   make either one the other's session host: with a solo host and two
   stand-ins, the pairing ran before the host's port mapping, each
   stand-in adopted the other as its host, ignored the real host, and the
   lobby never started (`want_peer` vs `want_station_peer`). With that
   fixed and the object block taken from the mapped station, the host's
   gather ran 0→3→4→6→7→8→9 for both stand-ins and the race started on
   the grid (public elimination, solo host). The earlier failed run's
   reset 4→2 and stuck `SYNCING` row were the block collision below, not
   the missing guest-guest session.
6. **The gather (verified at 2 real + 1 stand-in and at solo + 2 stand-ins,
   2026-12-14).** At the
   end of the lobby countdown the host refreshes its player data (peer
   state 3) and creates one physics updater (class 30) per station, then
   finalizes the slot (the long car create and the slot
   broadcast, UPD26) and steps to peer state 4. The stand-in waits for
   that, then sends the owner's bundle in its own handles (game-mode
   updater class 33 and car class 29 at the granted block, with the slot
   stream: gamemode, local byte, name padded to 17, peer game state,
   setup handle, car handle, human byte) and its car-state placed event
   (kind `0x67`, state 3) so the guest queues the placement for load.
   Seen live: 3→4 at t, the owner bundle 225 ms later, 6→7 another ~440 ms
   on. The car and game-mode objects must exist before the placement (the
   guest aborts 8→12 at load otherwise), and echoing the host's handles
   back loops its setup. The class-30 create at peer state 3 is answered
   with an `0x08` outcome by the create's handle index, as the AI updaters
   are; a stand-in that does not answer it leaves the host's gather at 4
   and it resets to 2 within ~250 ms, then retries with the next handle
   index about 5.7 s later.

7. **Load and 8→9 (verified).** The host steps to 8 (setup done) and,
   about 18 s later (the track load), to 9 (race loaded). In the default
   mode the stand-in quits the race, not the room: it parks its car with
   node-0 drops, steps its peer state back to 2, deletes its car and
   game-mode objects (its own and the host's copies for the slot), and
   keeps its slot object so a rematch works (a disconnect at load purged
   the lobby row and no rematch formed, seen 2026-12-12). With a solo
   host and two stand-ins (live 2026-12-14) both stayed in the race, the
   results listed them first and third with the host second, and the
   lobby showed both again with racing number 99 for the next race. With
   `SPLITSECPC_STANDIN_AI=1` the stand-in deliberately stays in the race
   like a real player at peer state 9: it keeps its slot/car objects and
   sends its own car updates every tick, replaying the room host's own
   car class-29 updates (identified by the host's local=1 slot update)
   lagged by 600 ms + 600 ms per station slot (so two stand-ins trail the
   host at different offsets) with its own clock in the 15-bit clock
   field, starting from the oldest held sample while it waits for the
   lag. Live 2026-12-17: a solo ThinkPad host and two AI-mode stand-ins
   loaded to 9, both logged `racing in AI mode`, echoed the host's slot
   updates, and sent host-following car updates on their own handles for
   the running race (with the host idle their replayed pose stayed on
   the grid). The class-29 host-follow simulation is in the unit test
   `ai_car_follows_the_hosts_state_with_its_own_clock`.
8. **The start gate (decompiled, above).** The countdown starts only
   when the human count (`0x873540`, objects whose type is not 4) meets
   the required number (3 when `DAT_00D6F830+0x5C == 1` and that object's
   `+0xB0` is 0, else 2, or 1 when the manager's `+0x180` flag is set),
   every gathered slot is a valid human slot (`0x8843B0`, byte `+0x5C`),
   and `Peer_HasAllPlayerDOHandles` (`0x878170`) finds every slot 0–7's
   duplicate and its referenced objects valid. A stand-in slot must
   therefore be the host's finalized human slot with valid setup and
   peer-state objects; a slot whose handles point into another object
   block fails the gate even though the count is met. The guest shows the
   stand-in's car from load onward, not during the countdown: the host
   introduces it at load only, and the guest defers the stand-in's burst
   to load.
9. **Countdown zero (verified).** The stand-in does not reach the guest's
   clock directly; the host→guest clock frame is tapped
   (`note_host_guest_clock`) so the stand-in appears at countdown zero
   with no clock jump.

Remaining unknowns, flagged:

- Whether the class-30 outcome is strictly required: the gather now
  completes with the block fix and the outcome both in, and removing the
  outcome alone has not been tried again since.
- What the host waits for between the peer-state-4 echo and 6: which of
  the owner's bundle, the placed event (kind `0x67`) and the object
  creates it actually requires (all are sent now; removing them
  one-by-one has not been tried).
- The AI updater rotation (`0x879190`) for three or more stations: which
  AI cars a stand-in is handed, and how many updaters one station may
  own.
- Station numbering beyond four: the capture covers stations 1–4 only
  (`0x00C0000N` is extrapolated).
- How the host allocates object blocks when stations join: the
  four-station capture gave station 3 block 1 and station 4 block 3; a
  2-real + 1-stand-in lobby (stations 1, 2, 3) answered the stand-in
  mostly block 2 (15 responses) with 6 block-3 responses, and block 2 was
  the one the host and guest used; a solo host with two stand-ins gave
  blocks 1 and 2 (station 3's own method RESPONSEs, when both stand-ins
  joined in the same tick, carried block 2 while the block-1 UPDATE
  broadcast also reached it). The stand-in uses the majority of the
  RESPONSEs to its own kind-0 events; the host's allocation rule itself
  is still open.
- The order of room-state writes that satisfies the start gate: the
  function's inputs are known, the exact sequence of stamp and slot
  writes that ends with a passing gate is not.
- What triggers the guest's deferred flush of the stand-in's burst at
  load (the burst FETCH ack lands ~29–32 s after the burst in every
  combined capture; the trigger itself is unknown).
- Whether a stand-in→guest clock session would work, instead of tapping
  the host's frame (only the tap is verified).
- Whether all 21 kind-0 events are needed or a subset suffices (all are
  sent today).

A stand-in station **does survive a server restart** (since 2026-12-14,
saved state version 6): the saved lobby state carries the stand-in pool
and each station's whole session - PRUDP ids, signatures and sequence
numbers, the NetZ object handles, counters, peer state and block votes,
the handle indices of its own objects (so a rematch after the restart
uses the next index), its clock epochs and its paired peer. A game that
is mid-session never handshakes again, so without that it kept polling
while the restored stand-in answered nothing. Verified live: a solo
host's lobby restarted during the countdown, the restored stations
carried the gather 3→4→6→7→8→9 and the race reached the grid, and the
following race gathered again with handle index 2. Not carried over: the
out-of-order packet buffer, partial fragments and the per-bundle answer
queue (each lives for one datagram or one bundle), and the tunnel's
in-progress match records (replay/live tracking of a race under way).
Force-
closing a lobby (`POST /api/v1/lobbies/<id>/close`) ends the participants'
connections and, while they are in the lobby, the game leaves by itself.
Called during a race it does not: the game played the race out to the
results and came back to its own lobby screen, while the server had no
lobby for it (live 2026-12-14), so the operator call belongs in the lobby.
If the server restarts while a client is mid-call, the client stays on
"PLEASE WAIT" (the known restart-freeze), so close and restart are best
kept apart.


## From the car to the update

**Read.** `PlayerInput::cRemoteDataNetUpdater::SetState` (`0xABA8C0`) copies
that state into the updater (at this+4) and packs it into the DO whose handle
is at this+0x64. The state is built by `0xAB8CB0` for each local player, in a
loop at `0xAB8870`, which `GameStates::cInGameRunState` (vtable `0xBA36A4`)
runs each frame through `0x4B4F90` and `0x4B2670`.

`0xAB8CB0` only sends while the vehicle's state `[V+0x67C]` is `0x1D`, and
reads these fields of the vehicle object `V`:

| Field | Offset |
|---|---|
| steering, brake, accelerate (floats) | `+0x500`, `+0x518`, `+0x538` |
| state | `+0x67C` |
| world position x, y, z | `+0x175C` |
| rotation matrix rows, 16 bytes apart (`0x4AF7B0`) | `+0x177C`, `+0x178C`, `+0x179C` |
| velocity x, y, z | `+0x17BC` |
| angular velocity x, y, z | `+0x17CC` |

The quaternion is made from the rotation matrix (`0x579A40`). The position
sent is the world position minus the origin of a track node found by
`0x8B89A0` from the track object; the node's index is the u16 in bytes 21–22.
Velocity is copied unscaled, so packet positions and velocities share the
game's world units.

Pointer chain to every car (**Checked** in a race on 2026-12-07, one human
and three AI cars per machine; except `track`, which is **Read**):

```
X    = 0xD66B14                    static cInGameRunState (first dword 0x00BA36A4)
R    = [X+0x10]                    race object; frame counter at +0x1A738
S    = [R+0x14]
U    = [S+0x130]                   one updater per car slot, local or not; count at [U+4] (8)
G    = [S+0x134]
upd  = [U+8+4n]                    slot at [upd+0x14], cRemoteDataNetUpdater at [upd+0x1C]
P    = [[upd+0x20]+0x18]           player record, static at 0xD6F1C0 + 0xC8*slot
V    = [[G+0x20+0x20n] + 4 + 4*slot]
track = [[G+0x18+0x20n] + 0xF4]
```

The player record holds the car model as text at `P+0x48` (for example
`Musclecar_01`, `Supercar_04`) and the driver's name at `P+0x78`: the
signed-in name for humans, the AI driver's (`ROBINSON`, `HAYTON`, ...) for AI
cars (**Checked**, all eight slots of one race).

Byte `[P+0x6C]` holds the player's flags: bit 4 set means the car is driven by
another machine (`0x78F780`, the gate in `0xAB8CB0`), bit 3 set means AI.
Seen: `0x42` local human, `0x52` remote human, `0x08` local AI, `0x18` remote
AI. Every machine holds all cars; each sends only its own.

Checked against the packets the machine sent at the same time: each local
car's velocity matched one sent car object, with a median speed ratio
(packet/memory) of 0.985–0.991 and a median velocity difference of about 1
unit/s, which is the 10-bit truncation plus up to 250 ms between a packet and
the sample.

## Handling and drifting

**Checked** in a race on 2026-12-07 (one car). A second per-car block holds
the handling state:

```
D = [0xD6A04C] + 0xFA8 * index
```

The rumble code (`0x4CD610`) gets the index from a per-player table
(`0x78E490`: `[players + n*4 + 0xD0]`); in that race block n matched slot n
for all eight cars (by speed).

| Field | Offset |
|---|---|
| wheel blocks, 0x94 bytes apart (4) | `+0xC40` |
| wheel slip velocity, per wheel | `+0xC50`, `+0xCE4`, `+0xD78`, `+0xE0C` |
| steering | `+0xE54` |
| speed in mph | `+0xF4C` |
| slip angle in degrees (90 when stopped) | `+0xF58` |
| drifting (byte, the game's own flag) | `+0xF88` |
| bounding box in the car's frame, minimum x, y, z | `+0xF2C` |
| bounding box, maximum x, y, z | `+0xF3C` |

The bounding box is the same for every car of one model and differs between
models (**Checked**, eight cars, three models): Musclecar_01 −1.095 to 1.087
(x), −0.071 to 1.183 (y), −2.189 to 2.161 (z); Musclecar_03 the same width,
up to 1.223 high and 2.238 long; Supercar_04 −1.17 to 1.162, −0.071 to 1.187,
−2.049 to 2.303. Axes as the rotation rows (x left, y up, z nose), origin at
the vehicle's position. Read as a bounding box from its shape and size; not
yet compared with the Havok collision shape.

Speed in mph is the vehicle's velocity × 2.237, so **the world units are
metres**.

The drifting flag was checked by recording 30 s of drifts at 10 Hz: it was set
through every drift. With that car it turned on at about 9–10° of slip and off
below about 5–7°. The thresholds may depend on the car; the flag itself is
what the game decided, so reading it works for any car. The scoring settings
`RaceSetup/Scoring/Drifting/Angle in degrees (min/max)` and `Speed in mph
(min/max)` (`0xD7E8F8`–`0xD7E910`) are registered and clamped but have no
other reader.

### Car axes and the signed slip angle

**Checked.** Rotation row 2 (`V+0x179C`) is the car's nose (the velocity of a
car driving straight is along it) and row 0 (`V+0x177C`) its **left**: with
the steering at −1 (left, per `race-protocol.md`) the nose turned toward row 0
in 18 of 23 samples, and away from it in 38 of 47 at +1. Row 1 is up.

The game's slip angle (`D+0xF58`) has no sign. The angle of the nose relative
to the direction of travel is `atan2(v·row0, v·row2)`, positive when the nose
points right of travel. A recorded drift gave +47.5° (nose right) with the
steering at −1, which is counter-steering, as expected.

## Gear and engine RPM

**Checked** in a race on 2026-12-07 (Downtown, a 4-gear car): the cars drive
on the game's own physics, not Havok's vehicle (`hkpVehicleInstance` has
`rpm` +0xB8 and `currentGear` +0xCD, but only two instances exist and they do
not move). Gears and revs come from the engine **sound**, which runs its own
gearbox: a static array of audio state entries, one per engine-sound settings
index (`mStateEngineSettingsIndex`, looked up by `0x856050`):

```
E = 0xD8CD50 + 0x7C8 * index      the local player's car was index 0
```

| Field | Offset |
|---|---|
| gear count (at most 7; `SettingGearCount`) | `+0x33C` (i32) |
| per gear g (1-based), 0x2C bytes from `+0x328 + 0x2C*g`: speed band low, high (`+0x08`, `+0x0C`, on a 0–150 scale), RPM low, high, entry (`+0x18`, `+0x1C`, `+0x20`) | |
| **current gear** | `+0x698` (i32) |
| **engine RPM** (the sound's: rises with throttle within a gear, sags off it, capped at 6000 on that car) | `+0x684` |
| current gear's RPM low, high, entry | `+0x6B0`, `+0x6B4`, `+0x6B8` |
| current gear's speed band, mph (the 0–150 band × `[+0x754]`/150) | `+0x6C4`, `+0x6C8` |
| top speed the bands are scaled to (130 mph on that car) | `+0x754` |
| speed driving it, mph (also at `+0x474`, `+0x688`) | `+0x758` |

The gear is picked from the speed against the bands (`0x85D610`), stepped up
by the gear-up callback (`0x85EF00`, `cGearChangeUpCallback`), and down on
braking; over three minutes of racing it went 1 → 4 and back down to 2. The
other seven entries (AI cars) stayed in gear 1 and did not change: only the
player's engine runs the gearbox. Reverse is not represented here.

**Top gear loops.** There is no gear past the count, yet the sound keeps
shifting up: when the speed input reaches the top of the last gear's band,
the gear-up callback (`0x85EF00`, its branch for gear ≥ count) plays an
upshift (`+0x650` goes 0 → 1) and takes the band's width (`[+0x74C] -
[+0x6C4]`, 34.5 on that car) off its speed fields (`+0x474`, `+0x74C`,
`+0x750`, `+0x758`, `+0x7AC`), keeping the gear at the count. Over 45 s of
racing a 4-gear set did that three times (heard as 5th, then 5th and 6th
after a downshift), the speed input dropping 129.9 → 95.4 each time. The
input is not plain road speed (it runs ahead of it under load): one loop came
at 81 mph, another at 100. The overlay once counted these loops as gears,
which reached 11 in a long slipstream; it now shows the gear word alone.
Three cars checked on 2026-12-08 all had four gears (entries 1-4; entry 0
is a 0-3 standing band, 5-7 hold the menu's placeholders), sharing the
1st and 4th bands (0-40, 110-150) and differing in the middle bands, the
RPM entry points and the top speed (120 or 130 mph); the gear word never
went past 4 and its upper bytes stayed zero.

**Car state.** The word at handling block `+0xF60` (the block that holds
the speed at `+0xF4C`) is 7 while the car drives and 2 from a wreck until
its respawn; `+0xF64` goes 29 → 17 and the floats at `+0xF6C`/`+0xF70` read
−1.0 over the same span (one wreck, 2026-12-07). It stayed 7 while the car
was held at the start. The pause menu: the byte at `0xD8B104` (static, `.data`) is 1 while it
is open and 0 otherwise (two pauses in one online race, 2026-12-07). The
race goes on behind the menu online, so the race's frame counter does not
show it. `0xD49808` changes with the menu too, through several values
(its selection or animation).

The engine sound's player objects (`Audio::Tonic::Grain::Playback::
cPlaybackEnginePlayer`, vtable `0xC32278`, four of them for the nearest cars)
smooth a target RPM at `+0x20` into `+0x298` for the grain playback
(`0x8A1C5E`); the debug line `rpm [%.2f] rpm rate-of-change [%.2f] load
[%.2f]` prints it.

## Race progress

**Checked** in a race on 2026-12-07 (Downtown, eight cars). The game logic
keeps one `GameLogicNew::cPlayerLogic` per car, in slot order:

```
G     = [S+0xE4]                   GameLogicNew::cGameLogic (vtable 0xBA9A74); S as above
count = [G+0x18]                   8
L     = [[G+0x1C]+4*slot]          cPlayerLogic (vtable 0xBA63D4); [G+0x1C] is the array
T     = [[L+0xB0]+0x2C]            cTrackLogicOutput (vtable 0xBA7AB4)
A     = [L+0xB4]                   cLaps (vtable 0xBA8DE8)
```

The array is a separate allocation. An earlier reading, `[G+0x70+4*slot]`,
worked for some races only by coincidence: in a later race `G+0x70` held the
first player logic object itself (allocated right after G), and the overlay's
standings vanished.

| Field | Offset |
|---|---|
| distance along the lap, metres | `T+0x24` |
| lap length, metres (5037.8 on Downtown) | `T+0x2C` |
| laps completed | `A+0x3C` |
| 2 in both races seen, maybe the number of laps (not confirmed) | `A+0x8C` |
| race time, seconds (also `A+0xC0` in hundredths); **not reliable**, see below | `A+0xBC` |
| power amount (0..100; the overlay logs its level, in thirds, on change) | `B+8`, `B = [[L+0xD0]+0x2C]` (cPowerBar output, vtable `0xBA8680`; component vtable `0xBA8644` at `L+0xD0`, its update `0x43D0F0`) |

`A+0xBC` stayed 0.000 on every car for whole races in some online races
(seen 2026-12-22), while the same game sent the server lap times in its game
mode data (103.43, 205.30, 307.37 s). So the game keeps time; where to read it
instead is not known. The overlay hides its HUD in such a race.

The distance rose with each car's driving (about 30–40 m/s). Ordering the
cars by laps × lap length + distance matched the game's own ranking (the
second `cRanking` of each car's `cRankingManager`, `[L+0x114]+0x38`, output
at `+0x24`, 0 = first) as cars overtook each other.

The player record's byte at `P+0xB0` is a permutation of 0–7 that did not
change while cars overtook: likely the starting grid, not the place.

## AI track graph

**Checked** on Downtown (2026-12-07). The AI's route is a graph of
`SSAITrack::cTrackNode` joined by `SSAITrack::cTrackLink`, in two static
arrays of 12-byte entries (vtable, data pointer, index), in index order:

| Static | Array | Entry vtable |
|---|---|---|
| `0xD70840` | nodes (310 on Downtown, indices 0–309) | `0xC64E3C` |
| `0xD7083C` | links (318: 0→1, 1→2, …, plus 8 branches) | `0xC64E14` |

The counts are not stored beside them; walking until the vtable or index
stops matching works. Node data (`[entry+4]`):

| Field | Offset |
|---|---|
| orientation quaternion x, y, z, w (its z axis points along the track, x across) | `+0x00` |
| position x, y, z | `+0x10` |
| width of the AI's corridor, metres (5–24, median 13) | `+0x40` |

Link data starts with its two node entries (from, to), then a bounding box,
an orientation and directions; `+0xC0` looked like its length (57.3 m for one
link). The width is the full width of the corridor the AI keeps to: over 984
samples of all eight cars, the distance from the link's centreline was within
0.44 of the width 90% of the time and 0.55 98% of the time. It is **not the
road's edge**: checked by eye on Downtown (nodes 304–309, under the bridge), the
corridor sits off-centre, reaching past a row of posts on one side while the
real drivable edge on the other is several metres beyond it. The road's edges
are better taken from where the cars drive (the website's model) than from
these nodes; the node positions themselves are exact (the car updates are
encoded against them).

**Sections.** Every link's data holds at `+0xCC` a pointer to its section's
entry (8 bytes: vtable `0xC64E58`, data); Downtown has 24 sections in one
array. Section data: `+0x10` up to four sections leading into it, `+0x20` up
to four it leads to (zeros unused), `+0x30` a pointer to a 16-byte state whose
first float is **1.0 while the section is open and 0.0 while it is closed**.
Checked in a Downtown race: the four closed sections were the route-change
branch (links 39→231 … 238→239) and three alternatives whose nodes (72–81 with
276–277, 244–252, 259–264) no car visited in 70 recorded races. A section open
in itself can still be unreachable: Downtown's section 9 (nodes 89–98,
154–163, 201–226) is entered only through node 93, from the two branch tails
that follow the route change. **Checked** live, mid-race: triggering the route
change (the game's "press to switch route" prompt) flipped two sections in the
same frame: the route-change branch (39→231 … 238→239) opened and section 0,
the old road it replaces (nodes 0–19 and 123–180, 57 links), closed. Section
1 (7→8→32 … 40) stays marked open but is entered only from section 0, so it is
unreachable too. Read the states at any time; they are not fixed per race.

These are the nodes the car updates are encoded against: `0xAB8CB0` takes
the car's AI follower (`[[G+0x18+0x20n]+0xF4]`, a `cTrackLink`), and
`0xA1BC50` returns whichever of its two nodes is closer; the u16 sent is the
node's index and the offset is from its position.

The website's Downtown model (`track-reconstruction.md`, with the frame in
`mods/local-state/probe.py`) is 11.6 m from this centreline at the median and
up to 50 m (model points 58–65 and 109–113 worst). The best single scale,
rotation and offset (1.292, −1.16°) only brings the median to 6.7 m, with 10%
still over 21 m, so the model's shape is off in places, not just its frame.
Its reconstructed tile origins, compared node by node, are 36 m off at the
median.

**Checked** live with `mods/local-state/sentinel.py` (one race, 987 car
updates sent and received, 157 nodes): node origin + the update's offset
matched a car in memory (within 6 m plus 0.3 s of travel, the packets being
older than the memory samples) for every update, so that is how the game
encodes it. Against that, the website's placement (tile + offset, mapped
through `probe.DOWNTOWN`) was off in every update:

- in xz, 35 m at the median (8–64 m per node); the corrections lean one way
  (about −18 m in x and +14 m in z in the model frame) but vary along the
  track, so no single shift fixes them;
- in elevation, 1.1–5.1 m too low (3.0 m at the median), also varying: about
  2 m around nodes 45–48, 4.7 m around the start (51–53);
- the car was outside the model's road while on the game's in half the
  updates.

The offset is in the game's metres while the model frame is scaled by 1.25,
so tile + offset cannot be exact (its implied tile varies by about 1.3 m
within a node). With the offset divided by the scale, the right tile is the
node origin in the model frame; the sentinel writes that for all 310 nodes
(`tiles_from_game.json`), including the 28 that have no tile in the model
(72–81, 160, 244–252, 259–264, 276–277).

## Camera

**Checked** with the chase camera in a race (2026-12-07). The camera code is
the `Tripod` library: `cCameraManager`, `cCamera`, `cCameraBlender`, with the
game's `Cameras::cCameraDirector` and `cChaseCamera`, `cBumperCamera`,
`cBonnetCamera` (18, 12 and 6 instances in that race).

`[0xD67710]` is the one `Tripod::cCameraManager` (vtable `0xC5249C`), 0x10
bytes into the `cCameraDirector` (`[0xD6770C]`). The rendered view is at
manager+0x430:

| Field | Offset |
|---|---|
| position x, y, z | `+0x430` |
| left | `+0x440` |
| up | `+0x450` |
| forward | `+0x460` |
| two angles in radians | `+0x470`, `+0x474` |
| `1000.0` (likely the far plane) | `+0x494` |

The same layout as the car's rotation rows. Checked: the forward row pointed
at the car in every sample (dot product 0.93–0.99), 4–8 m away, and with the
chase camera behind a car driving straight the three rows matched the car's
left, up and nose rows (dot products 0.99–1.0). During the finish the camera
was hundreds of metres from the car (cinematic cameras). The two angles grew with speed (1.221/0.916 to 1.243/0.933), so
they are likely the fields of view; which is horizontal is not confirmed.
Not yet checked: the bumper and bonnet views, replays and the takedown cameras.

**Checked** with the overlay (the standalone `splitsecpclive/overlay` repository) drawing each car's bounding box
in this projection over captured frames: the vertical field of view is the
**first** angle (`+0x470`; at 1.221 rad, about 70°), with the aspect ratio
from the screen. With the second the boxes were 1.41 times too large. The
cars' positions read during `Present` are about two frames (33 ms at 60 fps)
behind the picture: moving each car along its velocity by 33 ms lined the
boxes up, 66 ms put them a car's length ahead.

## AI drivers

**Checked** on 2026-12-08: each game picks the AI drivers itself, from inputs
both games share, so no AI name or driver number is ever sent. Predicted from
the recorded seed and matched against the game's own entrant list in three
races in a row (a new lobby and two rematches), all six names each time, plus
one race reproduced afterwards.

The online setup (`0x517F2E` onwards, race type `[R+0]` = 7 for a Quick Race;
`R` is the race object, static at `0x00D6EE78`, whose player records at
`R+0x348 + 0xC8*n` are the `P` above):

1. **Race rating.** For race types 6 and 7: the mean of the human players' car
   ratings, then the larger of that and `[R+0x9AC]` (0 online). A car's rating
   is `+0x19C` (float) of its entry in the car table (`[0xD64E4C]`: count at
   `+4`, `0x1BC`-byte entries at `[+8]`, the model name first): `0x516D90`.
   Supercar_07 is 0.75 and Musclecar_01 0.2, for example.
2. **Difficulty.** `[R+0x9A8]` through a table at `0x518BB4`: 1 gives 0.25, 2
   gives 0.5, 0 and 3 give 0. It is the lobby's difficulty, 0 easy, 1 medium,
   2 hard, sent in the event setup's seventh byte (`race-protocol.md`).
3. **Seed.** `0x517280` takes 666 if `[R+0x9B2]` is set, the network session
   seed when its flag is set (race types 6 and 7), and a local value
   otherwise. The session seed is read from the host's room state
   (`cATVNetDORoomState`, handle `0x06C00007`, kept at `0x00D91E70`; the
   `u32` at offset 6 of its 103-byte message). The host stamps it with its
   own clock in milliseconds since the lobby opened: when the lobby opens
   (330, 331 and 333 seen), when a race starts, at the finish, and when the
   players return to the lobby. The stamp current while the players are in
   the lobby is the one used, which is why the names show there already;
   the race-start stamp comes after the pick.
4. **Pick** (`0x517280`). The pool is the 92 driver profiles at `[0xD64E24]`
   (`u32` count, then pointers; each profile has its number at `+0`, its name
   at `+4` and its car model at `[+0x30]`; every driver always drives the same
   car, ATKINSON a Truck_02, PATEL a Supercar_06). Candidates are the drivers
   whose car rating is within 0.15 of the race rating; preferred are those
   between `target - 0.15` and `target`, where
   `target = rating + 0.25 * difficulty + 0.01`. Eight picks, from the
   preferred ones while any are left, then from the rest:

   ```
   seed = (lcg(seed) + 1) & 0x3FFFFFFF
   index = ((seed >> 15) * count) >> 15        # remove the pick from its list
   ```

   where `lcg(a)` is `a * 0x1DF5E0D` truncated to 30 bits, computed in 15-bit
   halves (`0x576500`: `((a>>15)*b' + (b>>15)*a') << 15 & 0xFFFF8000` plus
   `a' * b'`, where `x'` is `x & 0x7FFF`).
5. **Order.** The picks are sorted by driver number (`0x516E10`), and the AI
   slots take them in that order; the racers' names end up in a static array
   of eight 0x28-byte strings at `0x00D723E8` (humans first). The slot order
   is the car number: in match 17 the game's slots 2-7 held the sorted picks,
   and the same numbers ran on the host (even) and guest (odd) as the car
   updates showed.

`src/aidrivers.rs` does the same pick from the tables in `data/` (read from
the game's memory: the 92 drivers in pool order, the 84 car ratings), and
the replay API names AI cars with it from the seed and difficulty the
tunnel stored. It reproduces all six races above.

The season's rivals (RIGG, BRAWN, THE HAMMER, ...) come from a second list of
28 at `[0xD64E24] + 0x18C`, picked by `0x5170A0` with the fixed seed
123456789; that path (`0x517790`) is the one taken when the setup's
parameter file matches, not online.

The names are the developers' surnames, from the credits.

**Parked exploration (2026-12-12): quality-ranked numbers and elite
names.** Idea: instead of the stand-ins' flat racing number 99 (see
`race-protocol.md`, "What a stand-in station must do"), rank them by
how "good" a driver is, and let them present as elite racers (the
season rivals above). Since dumped live (2026-12-12, read-only from
the running game): the rivals are 7 personas (RIGG, BRAWN, THE
HAMMER, TORPEDO, LIVE WIRE, RAPTOR, VIXEN) × 4 tiers, numbers 1-28
in that cycle, cars Unique_05..Unique_20 (`data/ai-rivals.tsv`:
VIXEN is #7/#14/#21/#28 on Unique_06/10/14/18; THE HAMMER #3/#10/
#17/#24 on Unique_05/09/13/17). The same dump scanned whole profiles
(0x230 bytes): beyond number/name/car pointers (+0/+4/+0x30, strings
inline right after each pointer) the only non-padding dwords are at
+104 (the number again; -6 for THE HAMMER), +112 (37 in all three
sampled) and a stride-8 sequence from +136 (1, 2, 4, 5, ...) —
**identical between same-car drivers** (#74/#76), so no per-driver
skill/aggression attribute was found; the online pick's only quality
signal remains car rating + seed. Numbers 1-92 are pool order
(`data/ai-drivers.tsv`), not a ranking. A hardcoded server-side
mapping (pool stand-in -> rival name/car) is possible for the fields
the server publishes (name, car model, number byte) and would need
no game data beyond the dump above; it cannot make the host treat
the slot as AI (see the `mStartedAsHumanPlayer` latch in
`race-protocol.md`) or give it the rival's livery. Note the rivals
path is not taken online, so elite names there would be cosmetic
publishing, not a pick the host would make.

## AI decisions (SSAI)

**Read** (2026-12-22, Steam build). How an AI car decides what to do, as far as it was
looked at; the steering and line following are not traced yet. Meant for making the
stand-ins drive and fight better.

**Reading the code.** Much of `.text` is SecuROM-encrypted in `SplitSecond.exe`, including
the SSAI functions near `0x51xxxx`-`0x52xxxx`, but it is plain in the running game. On
Linux `/proc/<pid>/mem` of the Proton process, from `0x401000` for `0x799F91` bytes, gives a
dump that `objdump -D -b binary -m i386 --adjust-vma=0x401000` reads; with
`kernel.yama.ptrace_scope=1` that needs `sudo`. Class names and vtables come from the RTTI
in the executable.

**Classes.** A manager and actors (`AIBase::cAIManager`, `cAIActor`), shared data
(`cBlackboard`, `cBlackboardManager`, `SSAI::cPlayerBlackboard`), contexts (player, the
Nemesis trucks and demolition boss, tutorial drones, powerplays), a route planner, a track
navigator, and `cAction` subclasses, each of which returns its name from a virtual
function (`0x51F3F0` returns "Follow Close Racing Line"):

| Kind | Actions (`SSAI::c...Action` or line follower) |
|---|---|
| Driving | `cFollowRacingLine`, `cFollowCloseRacingLine`, `cDroneFollowRacingLane`, `cDrift`, `cHoldFormation` |
| Fighting | `cBlockVehicle`, `cNemesisBlockVehicle`, `cTriggerPowerplay`, `cTriggerNemesis`, `cGainPowerBar` |
| Recovery | `cTurnAround`, `cRespawn` |

The base class's reset (`0xABD9D0`) clears a float at `+0x8` and a byte at `+0xC`, and
`0xABD9E0` sets the byte: probably a score and an active flag, with actions chosen by score
(not verified).

**Gaining power** (`cGainPowerBarAction`, `0x52C000`). The AI's power does not come from the
player's rules. Its bar is the float at output `+0xC`, capped at 100. Blackboard `+0x10F1`
set: the bar is set to the float at `+0x10BC`. Otherwise up to three gains add up, each
`dt` (blackboard `+0x10C0`) x rate x the multiplier at `+0x28` of the object `0x511410`
returns (presumably per driver):

| Function | Condition (blackboard) | Rate per second (tuning) |
|---|---|---|
| `0x52BEF0` | byte `+0x10F0` set | 14 (`+0x14`) |
| `0x52BE60` | float `+0x10D4` >= 0.5 (`+0x18`) | 10 (`+0x1C`) |
| `0x52BF70` | float `+0x10CC` >= 0.6 (`+0x20`) x float `+0x10D0` | 1 (`+0x24`) |

The tuning block is the object at `[0xD6ACD8]` (built by `0x434710`); the values were read
from the running game in an online race. What the three conditions stand for is not known.

**Triggering powerplays** (`cTriggerPowerplayAction`, `0x52CE20`). `0x52CBC0` gathers the
candidates (0xFC bytes each: cost float `+0xA4`, id `+0xA8`, button u16 `+0xAC`, flags
`+0xB0`). `0x52C390` scores each from 0 to 1: a blend of two values from `0x51AE40` by a
factor clamped to 0-1 (from `0x51A0F0`, not identified; a place where difficulty or rubber
banding could act). The first candidate whose score is at least a draw from `0x576540`
(apparently random in 0-1) is taken. `0x52C590` gives the reaction delay (flag 4 or 8 takes
a fixed value from the owner object, `+0x50` or `+0x4C`), which counts down by `dt` in the
action (`+0x10`). Then the button goes to output `+0x4` and the cost comes off output
`+0xC`.

## Who drives a car: input streams and the control-mode byte

**Read** (2026-12-13, retail build; all addresses below are past the
SecuROM-encrypted range except `0x4BD0D0`, which is in it, so that one is
approximate on the Steam build live). Every car slot's driving input comes
from one of four *input streams*, held by the object at
`cPlayerInput+0x20` (built by `0xABA6C0`):

| Offset | Stream | `vtable[2]` |
|---|---|---|
| `+0x08` | `PlayerInput::cPlayerInputStream` (local human devices) | `0xABAE10` |
| `+0x0C` | `PlayerInput::cAIInputStream` | `0xABB4C0` |
| `+0x10` | `PlayerInput::cRemoteInputStream` (only created when the player record's type at `P+0` is 6 or 7) | `0xABB290` |
| `+0x14` | `PlayerInput::cTrackTivityInputStream` | `0xABB4C0` (same as AI) |

`+0x18` is the player record `P` and `+0x1C` a copy of the dword at
`P+0xA8` taken at construction. Each stream is 12 bytes: vtable, a
back-pointer to `P` (written when dispatched), and a data pointer at `+8`.
The human stream polls the device singleton at `0xD646C8` into the output
sample; the AI and Tracktivity streams merely copy the sample at
`[stream+8]` into the output (`0x7CD550`), so the AI/trajectory code must
already have computed that sample for the slot. Dispatch
(`0xABA7A0`, called from `cPlayerInput::Update` at `0xAB9080`) picks the
stream with `0xABA620`, sets `[stream+4] = holder+0x20`, calls
`vtable[2](dt, holder+0x20, out)`, and if no stream is selected writes 3
to the frame's `+0x4C` instead.

### The control-mode byte, `P+0x6C`

The selection is driven by the flags byte the overlay already reads
("From the car to the update"). Decoded setters/getters (all `__thiscall`
on `P`, in the `0x78F6xx` cluster):

| Function | Effect |
|---|---|
| `0x78F6E0` | flags = (flags & ~0x2C) \| 0x42: local human (bits 1+6) |
| `0x78F6F0` | flags = (flags & ~0x2A) \| 0x44: bits 2+6 |
| `0x78F700`(x) | flags = (flags & ~0x26) \| 0x08 (bit 3, AI); `P+0xAC = x` |
| `0x78F720` | flags = (flags & ~0x0E) \| 0x20 (bit 5) |
| `0x78F730`(b) | b==1 clears bit 4, else sets bit 4 (remote/not locally controlled) |
| `0x78F750`/`0x78F760`/`0x78F770`/`0x78F780`/`0x78F7A0`/`0x78F7C0` | getters: bits 1-2 / bits 2-3 / bit 5 / bit4==0 ("locally controlled") / bit 6 / bit 2 |
| `0x78F6B0`(byte)/`0x78F6C0` | set/get a separate byte at `P+0xA8` |

`0xABA620` (the selector) then chooses, for a locally controlled car
(bit 4 clear): bit 5 → Tracktivity stream; else bits 2-3 → AI stream;
else bits 1-2 → human stream; else none. For a remote-controlled car
(bit 4 set) it chooses the remote stream, except that it chooses the AI
stream when `P+0xA8` is non-zero and the frame byte at `+0x1A` is clear —
so `P+0xA8` is a second "this slot is AI-driven here" latch, independent
of the flags byte. The values seen live (`0x42` local human, `0x52`
remote human, `0x08` local AI, `0x18` remote AI) are these bits combined.

### Who re-decides it every frame

`PlayerInput::cPlayerInputManager::Update` (`0xAB8640`, called from the
run-state tick at `0x4B07C8`) runs the decision per slot, then calls
`cPlayerInput::Update` (`0xAB9080`). Its settings block (the groups
object `[S+0x134]`) carries: count at `+4`, the *local human* player ids
at `+8` (dwords, filled by `0x78E490`), one flag byte per local player at
`+0x10+i`, a hold timer at `+0x114`, a mode byte at `+0x118`, a data
pointer at `+0x11C` (written by the caller from `[runstate+0x1A748]`) and
a byte at `+0x120`. Per slot: if the slot is in the local-id list and its
flag byte is set, the mode is forced to `0x44` (`0x78F6F0`) and the hold
timer is reset to `+0x114`; if the flag is clear the timer counts down
and at zero the mode returns to `0x42` (`0x78F6E0`) — so `0x44` is the
"AI drives this human slot, then hand back after a short hold" mode. If
the slot is not in the list, the mode byte decides instead: 0 → AI
(`0x78F700`), non-zero → human (`0x78F6E0`), only on a change of the byte
(kept at manager `+0x48`).

In `0xAB9080` itself, for player types 6/7 the bit-4 state is maintained
against slot ownership (the "now set to locally controlled" log, applying
`0x78F730`). It also feeds the streams: when bits 2-3 are set it copies
the frame's AI-data pointer into the AI stream (`0xABA690`:
`[aiStream+8] = frame+4`'s pointee +0x10); and the Tracktivity mode is a
latch driven by the frame byte at `+0x15` — on its rise it sets bit 5
(`0x78F720`) and points the Tracktivity stream at frame `+8` data
(`0xABA6A0`), on its fall it drops back to plain AI mode
(`0x78F700(P, 0)`).

The settings block is produced just before by `0x4BD0D0` (from the same
tick): it fills the id list, then per local player decides the flag byte
from GameLogic component outputs (component at static index
`0xD03700`, byte at output `+8`; a second component via `0xD065F4`; the
arg struct's first dword and bytes at `+0xC`/`+0x9C`), the globals at
`0xD71944` and `0xD7194C`, and the singleton at `[0xD71940]` (`+9` forces
the flag). The hold timer it writes is 2.0 s (`[0xD11B2C]`) when that arg
dword is 5, else 0.5 s (`[0xD11B24]`), or 0. Its first loop also stores,
per local player, an AI pointer fetched through `0x5199B0` (an array
getter on `[0xD71940]+4`, `+8` table) into the settings entries at
`+0x14` stride `0x20` — so an AI output object is attached to human slots
too, at least as data. Which component output byte `+8` is, and which
gameplay state (cutscene/script, vehicle state, camera) drives it, is not
yet traced; the overlay can settle the symptom first by watching `P+0x6C`
for the local player through a race intro, a wreck respawn and the
finish, logging any `0x42 -> 0x44` (or bit-5) transitions.

`GameLogicNew::cVehicleState` (`ChangeState` at `0x431D90`, state at
component `+0x34`, timer at `+0x3C` reset on change) is the neighbouring
state machine behind the overlay's vehicle-state reads (`V+0x67C`,
handling `+0xF60`/`+0xF64`); its `Update` (`0x431DF0`) only acts for types
6/7 and consults a per-player table before forcing state 4. The enum
behind `0x1D` on track (and the `0x18`/`0x17`/`0x9`/`1` seen through a
wreck) is not yet mapped to the `E_RIDERSTATE_*` names.

### Auto-drive in the overlay (implemented 2026-12-13)

**Checked** live on the Steam build (Downtown Central, Quick Play): the
overlay's F11 toggle hooks the selector `0xABA620` with a 6-byte
trampoline (prologue `push esi; mov esi,ecx; mov ecx,[esi+0x18]`). While
enabled, for a locally controlled human slot it applies the game's own
`0x78F6F0(P)` (the `0x44` mode), feeds the AI stream from the frame
(`[aiStream+8] = *(frame+4) + 0x10`, the `0xABA690` write) and returns
the AI stream. Applied there it sticks: the manager (`0xAB8640`) has
already made its decision for the tick, and the selector runs after it
inside `0xAB9080`'s dispatch. (A poke from Present would lose to the next
tick's manager pass, as predicted.) SSAI does compute a live sample for
the human slot in this mode — frame `+4` is populated and its sample
(throttle 1.0 on the straights, steering through corners) drives the car:
launch from the grid, braking and drifting carried out unaided, 8th to
5th on lap 1 in the first test. Toggling off hands back the next tick
(the manager's timer path reapplies `0x42`); the toggle persists in
`overlay.ini` as `autodrive`. The AI sample alone would swallow the
player's buttons (notably powerplay fire): while forced, the hook also
polls the human stream (`0xABAE10`, its vtable[2]) into a scratch sample
and ORs the button dwords it writes (`+0x1C..+0x48`, `+0xA8..+0xB4`) into
the AI sample, axes untouched; each distinct button mask is logged.
**Checked** live 2026-12-13: RCtrl merges as the `+0xAC` dword
(mask `0x200`) and RShift as the `+0xBC` byte (mask `0x1000`), with
auto-drive staying on and no poll fault. Development builds (`OVERLAY_DEV`) also have an F9 toggle for auto route switch. The toggle has no HUD prompt. Route switch is an L2 powerplay. While the toggle is on, the overlay taps synthetic RShift, which is L2. It does not tap RCtrl, which is L1. It taps only while the game's route-switch prompt is showing. The prompt is the route hexagon: a `cHud2DPPHighlight` element in the PowerPlayIcons Scaleform movie. Each pooled instance (12 per HUD manager, found live by their static command-name pointers, e.g. `TriggerBluePulse` at +0x4C) stores the shown command index at +0x3C (13 = none; `Show` at `0x55DFC0`): 2..5 are the four `ShowRouteChanger*` directions, and the route prompt's key at +0x24 stays -1 (car-targeted icons such as ForwardFire carry the car index there). The tutorial race also shows a text entry - HUD message 96 (`TEXT_TRIGGER_ROUTE_SWITCHER`, case `0x562FCE`, id-3 byte-mapped at `0x564164` to entry 40) from a per-trigger producer (`0x4C4C40`, edge-deduped on the trigger pointer) via the dispatcher at `0x55A890`: resolved text `PRESS RShift TO SWITCH ROUTES *ROUTE_PP*`, 1.0 s entry. **Checked live** 2026-12-14 at 15:22:42: text 96 appeared in the same moment an instance went 13->5 (`ShowRouteChangerLeftForward`) with +0x24=-1; the manual RShift fired the switch (`YOU SWITCHED ROUTES`) while the index stayed up ~4 s, outliving the 1.0 s text. The text is tutorial-only; the hexagon is the normal-race signal, so the overlay polls PPHighlight instances (heap scan for the name-pointer signature, once, no code patch) for index 2..5 with key -1. Note `0x4C47B0` and ids 99/101/103 nearby are the helicopter messages, not route. The pulses reach the game through its device poll when driving manually. Under auto-drive they reach it through the button merge above. The route fires when the prompt is up and the car's power level is ready. The flipped sections appear in the overlay log through its section notes. We found the missing unload restores while testing the ASI-loader install. `boot.c` patches the XInput export table and the exe IAT. It also writes `hook_title_update` into title vtable slot 15. `bindhook.c` patches the bind IAT slot. `unhook()` now restores all of these. Before the restores, a taken-over or ejected copy left the game calling into unloaded code. The dev build installs locally as an .asi through the bundled minimal loader (`asi-loader-dinput8.dll`). Ultimate ASI Loader's `dinput8.dll` crashes this SecuROM exe at the same game offset on every launch. With the dev .asi installed, dev injections take over live through the stop event. The release zip ships the same loader as `dinput8.dll` next to the release .asi. The single-file proxy `dinput8.dll` remains available from source builds. Any steering input (arrow keys/A/D held)
also hands back at once, with the same banner as the toggle. Pad-stick
detection was tried via `XInputGetState` and removed: calling it through
the export table `boot.c` patches recursed through the hooks and
overflowed the stack (`0xC00000FD`) the moment auto-drive was enabled
with the setting persisted on, which also stopped all HUD drawing for
that session (the overlay's fault handler). Online races send vehicle
steering/brake/accelerate (`V+0x500`/`+0x518`/`+0x538`) regardless of
source, so it works there too - in development builds (below).

**Released builds refuse it online.** The release objects (`dinput8.dll`,
the `.asi`; no `OVERLAY_DEV`) never engage auto-drive in a networked
race: the race object's type at `[0xD6EE78]` being 6 or 7 (the networked
setup paths at `0x517F6E` and `0x4536F4` branch on exactly those two;
**Checked** live 2026-12-13: offline Quick Race reads 3, the menu 9
(fresh boot) or 4 (after a network race), and writing 7 into it mid-
offline race made the game itself report "NETWORK CONNECTION LOST" and
return to the main menu), or any remote player car (bit 4) being in the
race. The selector hook checks this on every call, a persisted toggle is
cleared (ini rewritten, banner) when an online race starts, and F11
mid-race is refused (**Checked** live by that same write: the toggle
cleared within a frame). Dev builds are exempt so the gate can be
tested against a lobby; a real online race with a released build has
not been run yet.

**The game's own takeover shows too, grey, and locks the toggle.** The
hook is installed and watching with auto-drive off: your slot's entry
flags at the selector are the manager's decision for the tick (in normal
driving it rewrites `0x42` every tick, which our application does not
survive), so AI bits (2-3) or Tracktivity (bit 5) at entry is the game
driving you. The hook latches that per tick for your slot (published by
the HUD's car pick); while latched, F11 and steering hand-back are
locked (banner "LOCKED: GAME IS DRIVING", nothing changes) and the HUD
shows it in grey. **Checked** live 2026-12-13: a 0.58 s episode at grid
placement and a 2.1 s episode mid-race, both logged at the edges.

Indication is Forza-style. The map is a disc with a flat bottom (a chord
cut just above the screen margin, the disc itself larger than the part
that survives), the F11 prompt fitted under the flat. Whoever is driving
sets the colours, always borderless on the road: yours, a thin cyan ring
sweeping in from top-centre in both directions over 0.8 s, an "AUTO-DRIVE ON" status line
along the bottom of the disc under the centred car marker (the F11
prompt under the flat always reads "AUTODRIVE") and a
pale-cyan road (lighter than the ring); the game's, the same ring in
grey, an "AI DRIVING" status line and a grey road; manual, no ring and a
white-grey road. The map zoom follows speed with no key any more: 60 m
of road in view at a standstill, 600 m at 200 mph, eased between. A
transient "AUTO-DRIVE ON/OFF" banner over the gauge marks changes. The
game's own banner system is `Hud::cMessageElement` (RTTI at `0xD1F6C8`;
GFx externals `GfxSetText`/`GfxShow`/`GfxHide`/`GfxShowNewMessage`/
`GfxOverrideMessage`/`GfxSetIsPositive`, name strings at `0xBB0734`
"SetText" and `0xBD2914` "ShowNewMessage") — the "POWER PLAY"/takedown
banners come from it. The overlay drives it by *calling* (never
patching) the show functions on the live instance: the dispatcher
singleton at `[0xD7491C]` holds two message objects, the 16-entry one
at +0x28C and a 2-big-entry one at +0x290 (routed only message id 13).
Show-message `0x5619E0` (`__fastcall`, object in ecx; text key, id, a3,
a4, duration seconds) creates or updates an entry; the danger sibling
`0x561DB0` clears the whole queue (set-id 0 through the size at +0x10),
sets the object's +0x2C/+0x2E bytes and delegates. Measured live in an
elimination (2026-12-14): `TEXT_DANGER` is id 87, a3=0, **a4=2**,
1.0 s; `ELIMINATED` id 86 the same; the elimination countdown id 90
a3=1, a4=2. a4=2 is what renders the orange alert banner (a4=0 renders
plain cyan), so steering back in dispatches "AUTODRIVE DISENGAGED"
(kind0 object, danger fn, a3=0, a4=2, our id 200) while F11 toggles
stay on the plain queue. Kind0 entry fields: id +0x8C, countdown
+0x90, a3 +0x94, a4 +0x98 (kind1: +0x100C/+0x1010/+0x1014/+0x1018).
Calling these repeatedly sprouts no worker pairs (gate stays 257) —
the pool reaction is to *patching* the code, not calling it (below).

### The frame limiter, and why not to patch it (2026-12-14)

The tick at `0x50CF60` stores the clamped frame dt (QPC delta over
frequency, clamped against the qword at `0xBC0130`) at `[0xD72320]`.
The frame waiter at `0x558880` accumulates that dt into
`[0xD747F4]` against a 1/30 step (`[0xBA0C14]` = 0.0333333): per whole
step it adds 2 to the count passed to the update vfunc (vt+0x14, i.e.
2x1/60 physics steps) and sleeps the remainder
((step - accumulator) * 1000 ms, via the Sleep IAT kept in ebx);
a separate 60 Hz accumulator (`0x50E400`, step `[0xBA0D20]` = 1/60,
counter `[0xD72330]`, getter `0x50D2C0`) feeds animation timing.
Presents therefore lock to 33.33 ms even on a 119 Hz display.

A dev-only unlock experiment (halving `[0xBA0C14]` to 1/60 and the two
`esi=2` immediates at `0x5588E6`/`0x55895C` to 1) reached ~57 fps but
ran the physics fast, and — decisively — a worker pair
(`SplitSecond.exe+0x1253DC0`/`+0x12525E0` via `CreateRemoteThreadEx`
from `game+0xF8072E`, CPU jumping to ~170%) spawned 34 s after the
patch was applied. The SecuROM pool reaction is to code patches
generally, not only the old `0x5619E0` route hook: do not patch game
code from the overlay. The experiment was removed unshipped.

Related, and easily confused with that degradation: pinning the game
to 2 physical cores (affinity `0xF000` on the 5800X3D = logical
12-15) at BelowNormal priority reproduced the geometry break-up
(streaming starvation: 30 fps held, gate 257, no pairs, no hot
thread) and lifting the affinity cured it in the same race. The
affinity guard that did this was a containment measure for the
runaway workers and is retired now that the patch reaction is fixed
at the root (the `0x5619E0` hook removed); the game runs at normal
priority on all cores.

### The menu cursor and focus (overlay, 2026-12-13)

**Checked** live (Steam build, disassembled from the running process;
these addresses are in the SecuROM range): the mouse acquire at
`0x40D480` does `ShowCursor(0)` twice, `SetCapture(hwnd)` and
`SetCursorPos(window centre)`, and the read at `0x40D540` recentres
every call and reports the delta from centre. It is acquired in menus
too: in car select the cursor sat hidden at centre, an external
`SetCursorPos` to the second monitor was undone within a frame, and a
click there hit the game - there was no way to click away. The game
imports no `ClipCursor` or `SetForegroundWindow` (import-table scan);
Alt-Tab did leave it and nothing stole the foreground back over 12 s in
a menu. The overlay hooks the game's user32 IAT slots for
`SetCursorPos`/`GetCursorPos`/`ShowCursor`/`SetCapture`: while no race
is active (the frame counter is stopped) the capture, hide and recentre
are swallowed (`GetCursorPos` still answers centre-plus-movement, so
menu mouse motion reads once per move) and the cursor is a normal
visible one; in a race everything passes through untouched.
`free_cursor=0` opts out. The gate is "a race is being driven": the ESC
pause menu counts as a menu (online the frame counter keeps moving
behind it, so the movie-name check above is what frees the cursor and
stops arrow-key menu navigation from handing auto-drive back there).
Checked live after: the cursor stays where
put, a click on the second monitor foregrounds there and stays, it
hides itself after 3 s still over the focused game window
(`cursor_idle_ms`, 0 = off) and reappears on any move or focus loss.
The first move into the game window starts it hidden (it is already
hidden when the game starts over it); a later move inside shows it,
and a return to the window's centre counts as a move like any other -
it resets the idle timer and shows a hidden cursor again (the game
warps the cursor there at transitions).
The borderless window likewise no longer retops itself on resets
(`cover_monitor` uses `SWP_NOZORDER` and never shows): it only comes to
the front (attach-thread `SetForegroundWindow`) when a race starts and
input capture resumes - checked by alt-tabbing away through a load,
which stayed away until the race went live.

### Boot intro skip, measured

**Checked** 2026-12-13 (Steam build, hook counters in the overlay log):
the game polls `XInputGetState` **zero times** during the boot movies, so
the XInput pad synthesis `boot.c` inherited from Back on Air (whose
virtual-pad layer taps through the game's own input abstraction) cannot
skip them here — the playlist ran its full 117.2 s. Enter taps through
the system input (`SendInput`, the path the login paste uses) do skip:
29.6 s to the title when the game has focus, 22.6-31.5 s to the main
menu with `boot_to_menu`. The taps are focus-gated (never sent into
another app while alt-tabbed away) and masked out of the own-input
watch; `boot_to_menu` ignores key presses while the movies still run
(they cannot succeed, and handing off then left the title screen waiting
forever) and hands off normally once the play list is over.

## A public race's setup, seen from the host's messages

Read from recordings of real races through the race tunnel, from a game hosting
its own lobby against a local server, from the game's code, and from trying to
host one from the server (2026-12-22). "Verified" means seen on the wire or with
the game; the rest is marked.

### Room state (class 27, 97 bytes)

| Bytes | Lobby | Race |
|---|---|---|
| 0..4 | a stamp, **never zero** (a game hosting uses its clock at creation) | the same until the start, then a new one (the AI seed) |
| 8..40 | zero | the cars' slot handles |
| 40..72 | zero | the 8 truck handles |
| 72..76 | `0xDEADBEEF` or other junk | the number of cars |
| 76..80 | zero | `01 xx 80 07`; `xx` varied 0-4 in public races (meaning not known) |
| 80..88 | 0, then when the countdown ends, on the session clock | 0 from state 6 |
| 88 | **the room's state** (below) | |
| 89..97 | the session clock when the state was set | |

A public race recorded with two real players lists the slots in station order:
host, second station, third. A game hosting keeps the session clock as
milliseconds since it created the lobby.

### Room state values

Byte 88 is a state, not a change counter. Taking it for one was why a server
hosted countdown read as already over: each station got the next number.

| State | When a hosting game sends it | What the lobby shows |
|---|---|---|
| 1 | in the lobby; with the event time 30 s ahead once enough players are in | seconds to the event time, plus 5 |
| 2 | at the event time: car and map lock | its own 5 s, from the state's time |
| 3 | 5 s later, as setup starts | |
| 5 | about 30 ms later, naming the cars | |
| 6 | about 0.1 s later, event time 0 | |
| 7 | at the start, with the new stamp | "game in progress" in a lobby (assumed) |
| 8, 9 | around the results, then 1 again | |

4 was not seen.

In the code (Steam build): the lobby shows the number through
`_root.SetCountdown` (call at 0x4759C4). It is `0x8702A0()` plus 5 when
`0x873E80` allows it (state 1 and enough players), else `0x870E60` (state 2,
the lock). `0x881430` returns the seconds to the event time, and 999 when that
time is 0, so **`1004` on screen means state 1 with no start time**. The room
state object's vtable is 0xC2F434: stamp +0x58, slots +0x60, trucks +0x80,
[72..76] +0xA0, [76..80] +0xA4, event time +0xA8, state +0xB0, the state's
time +0xB8.

### The host's state machine (read from the code)

`0x881090` sets the room state (host only); `0x881DB0` runs the current state's
tick each frame (table at `0x881EA0`). "All" and "any" are over the peers'
own states (class 28): `0x880810`, `0x880A70`. Minimum players (`0x871680`): 3
in a public lobby, else 2 or 1.

| Room state | Tick | Leaves when |
|---|---|---|
| 1 lobby | `0x881B90`, countdown `0x8815A0` | enough players: event time = now + 30000 (`0xD43A78`); too few again: event time 0. No time left: 2 |
| 2 locked | `0x881750` | 5000 ms in the state (`0xD43A80`): 3. Too few players: 1 |
| 3 | (none) | at once: 5 |
| 4 arbitrating | `0x881BD0` | no station still arbitrating: 3 (ranked, assumed; not seen) |
| 5 setup | `0x881840` | all at 6 or more: event time 0, 6. After 15000 ms (`0xD43A88`) or too few players: 1 |
| 6 loading | `0x881950` | all at 8 or more: 7. After 120000 ms (`0xD43A98`): 7 if any is ready, or 1 if none is at 7 |
| 7 racing | `0x881A10` | any peer at 10 ("someone has finished"): 8. Nobody at 9 or 8: 10 |
| 8 finishing | `0x881A80` | nobody at 9: 9 |
| 9 results | `0x881AB0` | by the game's phase: 6 (rematch, assumed) or 1 |

So the lengths measured on the wire (30 s, 5 s) are the game's constants, and a
race ends on the peers' own states: the host needs no timer for it.

### The end of a race

A game hosting, to a guest (one race, 2026-12-22; times from its peer state 10):

* 0 s: peer state 10, its game mode data (class 33), room state 8, then 9
  (+0.04 s), peer state 11.
* +30 s: its player setup (class 25).
* +34 s: its slot (class 26), game setup (class 24, the next track), peer state
  2, room state 1 with a new stamp, then 1 again with the event time 30 s
  ahead.

The host's own 10 is its game finishing, like any peer's; the room states
follow from the table above.

### Setup order

A recorded public host sent, about 30 ms apart:

1. its player data and vehicle (class 25) and peer state 3;
2. the shared objects (classes 30, 31 x8), the room state naming every car,
   peer state 4;
3. its cars' updaters (33, 29) and the slots naming them.

A real guest then took about 1.6 s to load, created its own 33 and 29, filled
its slot and went to 6. A guest that gives up sends its slot with the updater
handles zero and goes to 2. With our earlier order and a zero stamp the game did
that within 10 ms; after fixing both at once it no longer did (which one
mattered is not known).

With only two stations the server could see, the game showed "exchanging player
data" and stayed at state 4. A third *slot* owned by the host's station was not
listed in the lobby (assumed: the game lists one player per station).

### The countdown

A lobby of the game's own, hosted with two stand-ins, showed 35 and counted
down by one a second. Its messages to them: state 1 with no start time at
creation, nothing more until state 2 with the event time equal to its clock,
30.4 s after the two arrived; state 3 after 5.0 s, the cars after 5.1, state 6
after 5.2, the race stamp after 16. On returning from that race to the lobby it
sent state 1 with the event time 30 s ahead. That a joining guest is sent that
for the first race of a lobby is not seen.

### A third station arriving (from a recorded host)

* To the newcomer: a ver-01 mapping naming its station and the host's, then a
  u16 count and, per station already there, `u32 handle, u32 URL count, (u16
  length, URL NUL)*`.
* Its ID blocks are one further on than the second station's (verified from the
  IDGenerator broadcasts).
* To the second station: the IDGenerator updates, an action
  `05 <class0 0x00c00002> 01 <station 1> <station 3> ...`, and, in answer to
  that station's own request, the newcomer's URLs. No new mapping.

### The game's log

The retail build (Steam) still passes its debug messages to a print function at
`0x7D8120` whose body is `ret`. The linker folded every empty function into that
address, so its 2185 call sites are not all logging. Hooking it
(`overlay/gamelog.c`, `game_log=1`) produced a full log once, then crashed, and
with a safer thunk hung the game at start-up. Cause not found; left off.

## Other names worth knowing

**Read**, from strings only:

- `cVehicleState` (`GameLogicNew`) logs remote-player state changes:
  `E_RIDERSTATE_ONTRACK`, `_CRASHING`, `_PERFORM_RESPOT`, `_HIDING`,
  `_NOUPDATE`.
- Remote cars are dead-reckoned and smoothed; the tweakables live under
  `Networking/DeadReckoning/*` and `Networking/Use Hermite Interpolation`.

## Open

- The track lookup at `0x8B89A0` could give each node's exact origin, which
  would replace the reconstructed tile chain in `track-reconstruction.md`.
- Whether the drift thresholds differ between cars, and where the game
  stores them.

## Fonts

The game's Scaleform fonts stay in memory after loading, one object each
with the vtable `0x00C3CA7C` (found 2026-12-07 from the name
`PositecBold-Italic`; checked against the font file of the Hungarian
translation project, every ASCII glyph identical):

| Offset | Contents |
|---|---|
| `+0x10`, `+0x14`, `+0x18` | ascent, descent, leading (floats, em = 1024; PositecBold-Italic 962, 214, 152) |
| `+0x20` | name (`char *`) |
| `+0x28`, `+0x2C` | glyph objects (pointer array) and their count (820 for PositecBold-Italic) |
| `+0x34` | code table: `u32` count, `u32` mask, then mask + 1 entries `{s32 next (-2 empty), u16 code, u16 glyph}` |
| `+0x38` | 12 bytes per glyph: `f32` advance (em = 1024), then `s16` left, top, `u16` width, height of its bounds (shape units) |
| `+0x44` | another table of the same kind, 0x277 entries (kerning, assumed) |

A glyph object (vtable `0x00C3BF34`) holds at `+0x30` a pointer to its
outline: a 2-byte header (3 bytes when the first byte has bit 3 set),
then a SWF DefineFont3 shape in twentieths of the em = 1024 units. The
fonts present in a lobby: PositecBold-Italic, Positec-Italic, Arial, the
HelveticaNeueLT W1G family and the `$`-prefixed symbolic names (`$HudFontB`,
`$MessageFont`, ...), several of these more than once.

## The rendered frame

**Checked** 2026-12-11 by hooking the game's `IDirect3DDevice9` vtable and
matching each draw's return address (`_ReturnAddress()`) to the executable.

One `BeginScene`/`EndScene` pair per frame; the world, the post-processing
chain and the whole 2D UI are all drawn inside that single scene. The game
never calls `SetTransform(D3DTS_PROJECTION)`. The finished frame lives in a
full-size render target (2560x1440 here) which is copied onto the backbuffer
with `StretchRect`; drawing at Present therefore always lands on top of the
UI, which is why the overlay has to draw earlier.

Draw call sites (image-relative, base `0x400000`):

| Address | What it draws |
|---|---|
| `0x508A42` | the 3D world (the bulk of the frame, ~1400 draws) |
| `0x52F011` | the post-processing chain (fullscreen 4-vertex quads, ~150) |
| `0x5367DB` | the UI renderer's `DrawIndexedPrimitive` |
| `0x53601B` | the UI renderer's `DrawPrimitiveUP` |
| `0x5089B9`, `0x508C6C` | a few UI-related draws; `0x508C6C` samples the UI's movie textures |
| `0x50E496` | the `StretchRect` of the finished frame onto the backbuffer |

The UI renderer at `0x5367DB`/`0x53601B` draws the letterbox bars, the pause
menu and the in-race HUD. The pause menu draws directly into the full-size
frame target. During a race the only UI draws are the bars and the HUD movie.

### The in-race HUD movie

**Checked.** The car-side HUD (position, lap, the power meter) is a Scaleform
movie rendered into its own render target of **512x288**, exactly a fifth of
2560x1440, then stretched over the screen. Its text is therefore ~7 px tall
in the source and looks blocky at any modern resolution.

The target is created from the function around `0x5109C0`; the call site that
reaches `CreateTexture` is `0x510A9C`. The movie renderer object keeps the
target size as `u32` at `+0x64` (width) and `+0x68` (height), and the
`ppTexture` argument of that call is `&object[0x60]`, so a hook on
`CreateTexture` can find the object (`ppTexture - 0x60`).

Making the texture 2560x1440 while patching only those two fields does **not**
give a crisper movie: the content stays at the 512x288 scale in the target's
top-left corner. The missing piece is the *pass* block (below): its size at
`+0x4C/+0x50` drives the movie's viewport, and with it the view scale. Patch
both — the texture descriptor's size **and** the pass's — and the movie is
rendered at the new size with its layout unchanged (the view scales with the
viewport because the movie's stage is 16:9 like the target).

That is the fix the overlay uses for the car-side HUD, at the movie's own
authored size:

- the HUD pass is authored at **1280x720** (the dial movies it composes are
  smaller: `DialsInfoD` is 1024x512 and `DialsPowerD` 768x384), and the game
  renders it at 512x288, i.e. a 0.4x raster;
- the overlay's `CreateTexture` hook creates that render target at 1280x720,
  writes the same size over the descriptor's `+0x64/+0x68`, and writes it to
  the pass block's `+0x4C/+0x50`; the glyph atlas is then rasterised at 2.5x
  the density and the on-screen composition is identical, because the
  composite still maps UV 0..1 onto the car panel;
- 2x native (2560x1440) also works and looks sharper still on a 1080p screen
  for some content, but the owner judged it overblown, so native is used.

The pause menu, drawn at full size, is unaffected.

The frontend movie manager singleton is at `0xD64E0C` (built by
`FUN_00462100`, which registers every frontend movie in the table at
manager `+0x08` under an ID: SignIn is `0x17`, `Resident|UI/Frontend/Flash/SignIn.gfx`).
Its `+0x14` holds the SignIn movie instance while the credentials screen
is up and is null on the main menu and episode select (differential
sampling between screens in the live process, 2026-12-12); the overlay's
login-screen key hints gate on it.

#### The 3D front-end menus and their highlighted item (checked live 2026-12-16)

The main menu, online menu, mode/episode/event select, options and other 3D
front-end screens are C++ layer objects, not Scaleform screens. The front-end
**layer** manager singleton is at `0xD64E04`: `+0x04` is a table of `0x98`-byte
entries whose `+0x94` points at the layer object (the layer id is the table
index), `+0x24` is the active layer stack count, and `+0x28` is the stack of
layer ids. The top of the stack is the active layer: `[7, 9]` on the main menu
(id 9 = `cMainMenu`, vptr `0xBB0F1C`), `[7, 9, 27]` on the online menu (id 27
= `cOnlinePlay`, vptr `0xBAFAD4`), and 46 = `cLobby` (vptr `0xBAF814`, which
has no `cDynamicMenu`).

Each 3D menu layer owns a `System::UI::cDynamicMenu` (vptr `0xBABBB4`;
`cMainMenu` stores it at `+0x140` and its config at `+0x148`, `cOnlinePlay`
at `+0x13C` and `+0x140`). Its config object at `+0x88` points back to the
owning screen at config `+0x04`, so the active menu can be found without
hard-coding those per-class offsets. `Configure` is `0x45E230`. The menu's
public state is:

| Offset | Meaning |
|---|---|
| `+0x58` | current (base) menu item index, 0-based |
| `+0x60` / `+0x64` | pending selection queue count / 3-dword array |
| `+0x7C` | item count passed to `Configure` (main menu 10, online play 3) |
| `+0x88` | config object (`+0x04` = owning screen) |

`cDynamicMenu::GetMenuPosition` (`0x44EA00`) returns the newest queued index
when the queue is non-empty, otherwise `+0x58`. Input handlers call the step
helpers `0x45DBF0` / `0x45DC70` (right/left, via `0x45DB70`), and the
per-frame update compares every item with that index and passes a selected
bool to the config object's vfunc at `[config vtable+4]` (for `cMainMenu`
`0x47E2C0`). That vfunc calls `SetActive` on the tile's
`FE_MediaModule03_Movie` and directly invokes `PlaySelectedLoop` /
`PlayDeselectedLoop`, so the Scaleform setter/invoke capture alone does not
show the selection (the bool in `SetActive(label, true)` is not it). The main
menu's item label and help tables at `0xD6FBE0` and `0xD6FBEC` (ten entries
each) are game data and are not copied here.

**Layer ids and embedded menus (checked live 2026-12-16).** Each 3D screen
constructor calls the common base constructor `0x456a40` with its layer id
and `FE_*` movie name, which gives the manager table ids: 7 title-screen
background (`cTitleScreenLayer`), 8 Press Start (the title's
`cPressStartLayer`), 9 `cMainMenu`, 10 `cNewQuickPlay` (`FE_quick_play`),
13 `cCredits3D`, 15 `cLeaderboards`, 16 `cDecalsViewer`, 27 `cOnlinePlay`,
28 `cMore`, 29 `cStats`, 30 `cOptions`, 36 `cPCProfileSelection`,
40 `cPCInviteSelection`, 41 `cPCFriendSelection`, 45 `cVehicleSelect`,
46 `cLobby`, 47 `cPopUpScreen`, 48 `cCreateMatch`, 49 `cQuickMatch`,
54 `cEpisodeSelect`, 55 `cEventSelect`, 56 `cConfigureControlsPC`. The stack
keeps underlying screens when a child is pushed: a public lobby read
`[7, 9, 27, 10, 49, 46]` (quick match 49 sits below lobby 46).
`cNewQuickPlay` (`0xBAFD34`) embeds two `cDynamicMenu` components rather
than owning one directly: `+0x1B0` is the game-mode menu (config vtable
`0xBB2360`, three items: Race / Survival / Elimination, used while
`+0x240 == 0`) and `+0x140` is the track menu (config vtable `0xBB224C`,
used while `+0x240 == 1`). Their config `+0x04` owner points at the member
address (`screen + 0x1B0` / `screen + 0x140`), not the screen base, so a
reader matching menus to the active screen must account for that. Right /
Left move the mode menu's selection (verified live: `menu_selected` 0 -> 1)
and confirming item 0/1/2 with Return creates the matching public/private
lobby (`+0x240` set to 1 only for the track-select path).

**Menu flow (from the input handlers, live-verified where noted).** The
shared front-end input packet passed to each screen's input-handler method
(such as `cMainMenu` `0x47EDD0` or `cLobby` `0x4786D0`) uses bytes `+0` and
`+8` for confirm (Enter/A and Start), `+1`/`+9` for cancel/back (Escape/B),
`+2` X, `+3` Y, `+4`/`+5` right/left and `+6`/`+7` down/up (the prompt bar
maps A/B/X/Y/START to Enter/Esc/Space/Tab/End). `cMainMenu` switches on
`GetMenuPosition` for its ten items: 0 pushes layer 54 (`cEpisodeSelect`),
1 pushes layer 10 (`cNewQuickPlay`, `0xD6EE78` game-state word set to 3 for
quick play), 2 opens the online flow (layer 27 `cOnlinePlay`), 3 is LAN,
4 pushes 36 (profile), 5 checks for a second controller, 6 pushes 30
(options), 7 pushes 56 (controls), 8 pushes 28 (more), 9 asks to quit.
`cOnlinePlay`'s handler (`0x479240`) confirms items 0 public / 1 private by
pushing layer 10 with the game-state word at `0xD6EE78` set to 6 (public)
or 7 (private) and `[0xD6F830+0x5C]` set to 1 or 2; item 2 pushes layer 40
(invitations), and cancel pops back to layer 9. Confirming a mode in layer
10 pushes layer 49 (`cQuickMatch`) and then layer 46 (`cLobby`); the lobby
title names the mode (`PUBLIC LOBBY - RACE`, `PUBLIC LOBBY - SURVIVAL
BATTLE`, ...). In the lobby, Y opens stats (29), X the vehicle screen (45),
Escape asks to quit the lobby, and START (the End key) starts the game. A
just-opened menu can swallow the first Right/Return while its tiles are
still loading; closed-loop retries after ~2.5 s succeed (verified live on
the ThinkPad via the overlay's `goto` command, which reads
`GetMenuPosition` and the layer stack).

#### The prompt bar (the ESC/Enter row at the bottom of every menu)

One shared bar draws the bottom-row prompts (`ESC BACK`, `Enter SELECT`, …)
for all frontend screens, and an in-game variant: `CommonUI::cLayer_PromptBar`
playing `Resident|UI/CommonUI/Prompt_Bar.gfx` (layer name `promptbar`).
It is created during manager init (`FUN_004d7b50` allocates `0x6e0` bytes,
constructs it with `FUN_004db2b0`, and registers it in the manager table
at `+0x08` under the movie's own ID — live: table slot 0, object `+4` = 0,
`+0x14` = `promptbar`; cf. SignIn at slot 23/`0x17`). Primary vtable
`0xBBA98C`, secondary (GFx external-function) vtable `0xBBA9E0`. The
overlay/mods should reuse this bar for any keyboard prompts they show
instead of drawing their own caps: the caps, layout and device icons then
come from the movie, identical on every screen.

Movie layout: `main.bar_mc` holds five button slots — `buttonA_mc`,
`buttonB_mc`, `buttonX_mc`, `buttonY_mc`, `buttonSTART_mc` (with
`barskew_mc` mirrors), each an `icon_mc` (key-cap/pad-glyph clip) plus a
`text_txt`. The bar also contains `help_mc.helpText1_txt` (a scrolling
help line above the buttons), `message_mc.message_txt` (a centred message
with up to four response buttons), save/loading and network-busy icons,
and game-start/game-end countdown clips. The ctor reads
`main.scrollLeft`/`main.scrollRight` and the `buttonX_mc` icon-to-text
gap (`+0x3C0`, doubled) from the movie; a probe table at `0xD14AB0`
(stride `0x1C` per slot: clip path, `.text_txt.text`, `._width`, …) gives
the tick the paths it positions. The C++ slot texts live in the object at
`+0x78`, five `0x88`-byte entries (live on the login screen:
`TEXT_SELECT`, `TEXT_BACK`, `TEXT_CHANGE_ONLINE_PROFILE`, empty,
`START GAME` — the third is set but mask-hidden, below).

External GFx functions (movie AS → C++; registered by the ctor with
`FUN_005377b0(this, table@0xD14AB0, 15, 0)`, dispatched by
`FUN_004dbef0` on the numeric ID in table order):

| ID | Name | Handler / effect |
|---|---|---|
| 0 | `PB_BarOn` | `FUN_004da7a0`: `main.gotoAndPlay` frame `On`; bar-on flag `+0x320 = 1`; clears the transition flags `+0x6D1/+0x6D2` |
| 1 | `PB_BarOff` | `FUN_004dbb90`: frame `Off`, `+0x320 = 0`; defers (`+0x6D0 = 1`) while mode `+0x3C4` is 1 or 2 |
| 2 | `PB_Buttons` | `FUN_004d9c90(atol(arg))`: visible-slot mask → `+0x324` (→ deferred `+0x32C` while `+0x3C4 != 0`, e.g. a message is up) |
| 3 | `PB_Pressed` | no dispatcher case — press feedback is local to the movie |
| 4 | `PB_AlwaysOn` | mask → `+0x328` (live `7` on the login screen) |
| 5/7 | `PB_HelpText` / `_Immediate` | `FUN_004dac20(text, 0, immediate)` (below) |
| 6/8 | `PB_RepeatHelpText` / `_Immediate` | `FUN_004dac20(text, 1, immediate)` — loops |
| 9 | `PB_MessageText` | `FUN_004d9770`: sets `message_mc.message_txt`, clears the response buttons (`FUN_004d9700`), defaults an OK button (`TEXT_OK`); empty text clears (`FUN_004dbe40`) |
| 10 | `PB_MsgResponse` | if the bit is in `+0x324`: callback at `+0x680` (`FUN_004d9a60`), else `PlaySound Select` via the command handler |
| 11 | `PB_ButtonText` | `FUN_004dade0` (below) |
| 12 | `PB_DefaultButtonText` | `FUN_004dad30`: the five defaults (below), set twice (skew + normal bar) when not in-game |
| 13/14 | `PBTransitionInFinished` / `…OutFinished` | set `+0x6D1` / `+0x6D2` |

`PB_ButtonText("A;B;X;Y;START")` (`FUN_004dade0`) splits its argument at
`;` into at most five segments (127 chars each) and assigns them to slots
A, B, X, Y, START in order, through the localisation lookup
`FUN_004da090` (or `FUN_004126d0` in message mode `+0x3C4 != 0`; a second
pass fills the normal bar when not in-game, flag `+0x6D3` byte — offset
as decompiled). It then resets every slot's icon to the PC key cap:
`icon_mc.gotoAndStop(...)` (A uses the wide-key frame `PC_GenKeyLong`)
and `icon_mc.keyText_txt.text` = `KEY_RETURN` (A), `KEY_ESCAPE` (B),
`KEY_SPACE` (X), `KEY_TAB` (Y), `KEY_END` (START) — the `KEY_*` strings
are themselves localisation keys for the cap legends (`Enter`, `ESC`, …).
So on PC the caps are fixed per slot; a screen chooses only the texts and
which slots are visible. `PB_DefaultButtonText` sets
`TEXT_CONFIRM;TEXT_BACK;TEXT_EXTRA1;TEXT_EXTRA2;TEXT_START_GAME`.

The tick (`FUN_004db6a0(dt)`, primary vtable `[3]`) runs every frame: it
ORs the button mask `+0x324` with `+0x320` (live `3` on the login screen,
with `+0x324 = 0` — the two-word effective mask is not fully decoded),
writes the per-slot visibility flags at `+0x334` (live `1,1,0,0,0`, with a
duplicate array at `+0x348`), and repositions visible slots right-aligned
(from `60 + 1180` in movie units, subtracting each slot's measured
`._width` and the `+0x3C0` gap) via `FUN_004da200`, which sets
`<slotpath>._x` on the movie (setter at movie vtable `+0x2C`) only when
the value changed. It also animates the help line (scroll state machine
at `+0x3F4`: delay → scroll → hold → return, positions `+0x3D8/+0x3E0`;
alpha fades via `FUN_004d9fd0`, which sets `<entrypath>._alpha` =
value × 100), fades the save/loading/network-busy icons from the manager
state at `DAT_00d64E1C+0x1C` (`main.FadeInSaveIcon` etc., debounced at
`+0x6C8`), and advances the movie (`FUN_005368e0(dt, 2)`). Message-box
input (`FUN_004db150`, vtable `[16]`) polls the four response buttons and
forwards presses as `PB_MsgResponse` with bits `0x10000 << i` (or to the
`+0x680` callback). `FUN_004d9b50(bool)` switches the bar between its
frontend and in-game variants (`gotoAndPlay` labels `FE_PromptBar` /
`In Game_PromptBar`, then `main.InitXenon`).

Who calls what: each screen movie's AS calls `PB_BarOn` / `PB_Buttons` /
`PB_ButtonText` when it shows (no C++ imm32 xref to the `PB_Buttons`,
`PB_ButtonText`, `PB_MessageText` or `PB_HelpText` name strings;
`PB_BarOn` has one, at `0x474EAF`). C++ screens drive the help line and
messages directly through the AppGfx command handler singleton
(`*0xD66B40`, vtable `[1]` = invoke by name, e.g.
`PB_RepeatHelpText` at 36 sites; the message builder is `FUN_004d91c0`,
a `cUIMsg` ctor taking the message text and up to four button texts).

Reusing it from a mod (as the overlay does for the login screen's
`[Backspace] Delete`, `[Tab] Switch field`, `[Ctrl+V] Paste` prompts,
verified live 2026-12-12):

- The login movie's AS re-sends `PB_ButtonText` at high frequency
  (its X text is `TEXT_CHANGE_ONLINE_PROFILE`), resetting texts and
  legends each time, so writing from a Present hook loses the race
  to the next render, and re-writing on a timer visibly re-animates
  the bar. The overlay instead detours `FUN_004dade0` itself
  (6-byte prologue `sub esp,0xa4`): on the login screen it substitutes
  the segment string, then restores its legends after the original
  returns. The tick then right-aligns all five slots (right edge
  `60 + 1180` from the tuning globals at `0xD14B40`/`0xBBAD34`,
  separation `0xD14B38` = 30, lerp `0xD14B30` = 0.3) with no fighting.
- Legends: `PB_ButtonText` sets them to `KEY_RETURN`/`KEY_ESCAPE`/
  `KEY_SPACE`/`KEY_TAB`/`KEY_END` (A/B/X/Y/START). Overwrite a slot's
  `icon_mc.keyText_txt.text` through the movie setter (vtable
  `+0x2C`, `Value{type 4 = string, char*}` at `+0`/`+8`) directly —
  going through `FUN_004da090` with a pointed-at-the-icon probe
  entry stomps the entry's cached slot `_x` (entry `+0x14`) with the
  icon's local `_x`, and the tick's lerp then keeps re-animating
  the slot. The movie `Invoke` (vtable `+0x48`) is
  `(path, &retValue, &argValue, nargs)` — ret before arg.
  `PC_GenKeyLong` is the generic PC key-cap frame every slot's icon
  uses on PC (the pad glyphs are other frames of the same clips;
  a bad `gotoAndStop` argument falls back to the pad glyph frame).
  "Backspace" is wider than the generic cap: the overlay stretches
  the X icon (`_xscale` 170) and shrinks/recentres its legend.
- `PB_Buttons` ignores a 0 mask, and the visible mask also includes
  the always-on mask at `+0x328` (7 on the online menu, which is why
  its `[Space] CHANGE LOGIN CREDENTIALS` X prompt shows there).
  Restoring a saved 0 mask therefore needs a direct poke of
  `+0x324`, or the extra slots stay visible on the next screen.
  While a message is up (`+0x3C4 != 0`) `PB_Buttons` goes to the
  deferred mask `+0x32C` instead. The command-handler invoke by
  name (`*0xD66B40` vtable `[1]`, `__thiscall` with
  `(movie, name, arg)`) did not reach the PromptBar registrations
  in tests; the overlay calls `FUN_004da7a0`/`FUN_004d9c90`
  directly on the promptbar object (table slot 0) instead.

What the movie's canvas really holds was read back from the live texture
(2026-12-11): a mostly empty 512x288 frame with the position (`7TH/8`), the
lap (`LAP 1/3`) and the status text (`DRAFT`) around its centre, opaque black
elsewhere (the composite is additive, so black is transparent on screen). The
text is ~14-19 px tall there and lands ~2x that on screen, which is the
blockiness.

The render target is one of the game engine's own texture wrappers: the object
at `ppTexture-0x60` is referenced from a heap block named `HUD_pass`, whose
layout is

| Offset | Contents |
|---|---|
| `+0x04` | pointer to its name (`HUD_pass`) |
| `+0x08` | `0x80000204`, the engine's block tag |
| `+0x4C`, `+0x50` | the movie's stage size (512, 288) |
| `+0x64` | the render-target descriptor (`ppTexture-0x60`) |
| `+0x74`, `+0x78`, `+0x88` | the engine's dynamic textures used by the pass |
| `+0x9C`, `+0xA0` | two floats, 1.0 and 1.0 |

Those three dynamic textures are `Crayon2::cTextureDynamic` (vtable
`0x00BC04B0`, named through its RTTI complete object locator). Writing 5.0 to
the two floats makes the HUD vanish, so they are not a content scale.

The engine's `HUD_pass` block is found by scanning for the render-target
descriptor pointer and checking the stage size beside it. Walk the committed
regions of the heap (VirtualQuery) rather than a fixed window: the arena is
not contiguous, and a +-2 MB sweep stops at the first unreadable page and
misses the block on some loads, which leaves the movie rendered at 512x288
into a 1280x720 target (its content shrunk into a corner). C++ vtables in the
running process lead to RTTI (`vtable[-1]` is a complete object locator with
a `.?AV...@@` type descriptor), which is how `cTextureDynamic` was named.

### The car-side HUD's fade

**Checked** (2026-12-11) by extracting the movies: the fade in at a race
start is not a quad alpha or a shader constant, it is a timeline alpha tween
on the root container of the dial movies the HUD pass composes.

| | `DialsInfoD` (`1230.dat`) | `DialsPowerD` (`3898.dat`) |
|---|---|---|
| stage | 1024x512 | 768x384 |
| frames at 30 fps | 90 | 88 |
| `transin` label | frame 2 | frame 1 |
| fade in | frames 31-58: alpha 9 .. 247, then 256 | frames 30-57 |
| `transout` label | frame 60: alpha down to 0 by frame 89 | frame 58, down by 87 |

So the movies start with the race and run a 30-frame empty lead-in (1.0 s),
then a 28-frame linear alpha ramp (0.93 s). That is the delay seen on screen:
the car HUD starts dimming in one second after the green light.

The game does not fade the HUD *out*: when a cinematic starts it simply stops
drawing the composite quad (the page had already shown the quad's vertex
colour staying 1,1,1,1 and the shader constants unchanged), so the hide is
instantaneous. Because the alpha lives in the movie's display list and is not
a scalar the game exposes, an overlay cannot read it; the overlay mirrors the
authored hold and ramp, triggered by the same event (the HUD appearing).

### Drawing the overlay under the UI

The overlay draws its HUD into the game's full-size frame target at the first
UI-renderer draw of the frame whose target has the screen's dimensions, then
restores every piece of device state; the UI drawn after it (bars, menus)
covers the HUD, so nothing has to be clipped. A frame with no
such UI draw falls back to drawing at Present (above everything).

Two traps:

- The UI movie's own target must be excluded from that rule. Once enlarged
  to screen size it looks like the frame target, and the overlay gets drawn
  into the movie texture and then stretched with it (which reads as "the UI
  is scrambled").
- The returned finished-frame image is above the UI, so any drawing at
  Present is above the bars and menus, whatever the overlay's own state says.

### Letterbox

**Checked.** The bars are animated inside the UI movie (the `Letterbox.gfx`
movie, AS3 property `LetterboxFullyOn`), so there is no C++ value to read;
the overlay infers the cinematic state from the race (intro, pause, wreck,
replay, results, no car) and only uses it to decide whether to draw. Measured
from the screen: bars in over ~0.4 s, out over ~1.0 s, 184 px of 1440 =
12.8 % per side (2.39:1). Because the bars are UI drawn after the overlay,
they cover the HUD as they move; nothing is clipped to them. (The HUD's own
fade follows the game's car-side HUD, above.)

### Practical notes for hooking the device

Vtable indices in `d3d9.h` order (an index off by one silently replaces an
unrelated method and crashes the call that follows):
`23 CreateTexture`, `34 StretchRect`, `43 Clear`, `47 SetViewport`,
`57 SetRenderState`, `65 SetTexture`, `81 DrawPrimitive`,
`82 DrawIndexedPrimitive`, `83 DrawPrimitiveUP`, `84 DrawIndexedPrimitiveUP`,
`92 SetVertexShader`, `107 SetPixelShader`.

`_ReturnAddress()` inside a vtable hook gives the game's call site directly.
`RtlCaptureStackBackTrace` returns 0 frames for these draws (the render path
cannot be unwound), so call-site matching is the only usable signal.

The executable on disk is packed (the section table has `Stext`,
`Sitext`, `Sdata`, `.securom` and the visible `.text` is not the real code):
static disassembly of `SplitSecond.exe` from disk is useless for code.
Addresses are still fixed from run to run, and the code can be dumped from
the live process and disassembled there (that is how the `0x510A9C` call
site was read). The retail build (no `S*` sections) carries the same
`.text` in plaintext — 1208 of 1946 pages byte-identical to the Steam
build — and is the readable copy for the encrypted range
`0x401000`–`0x6DE000` (the Quazal library); see "Sending" above.


## Save files and their serialiser

**Checked** 2026-12-11 by hooking the live process with Frida and logging every
call into the game's own `Oats::cSerialiseBIN` write vtable. The field names
below are the strings the game passes to its serialiser, so they are
authoritative rather than inferred from byte patterns.

A save writes two files in `Documents\Disney Interactive Studios\Split Second\`:

| File | Size | Contents |
|---|---|---|
| `_<hex(profile)>.sav` | ~57.5 KB | the profile: settings, quick race, progression, season, unlocks, garage, online, track records, decals, controls |
| `config_ss.cfg` | 65 B | global display settings only: `FileVersion`, `ScreenWidth`, `ScreenHeight`, `VSync` |

Both use the same container. `config_ss.cfg` is a complete container (header,
`Root`, `Settings`, two `END` markers), so the save converter can parse it with
the same reader.

### Container

An `Oats::cSerialiseBIN` stream:

```
node  := u32 0xCDAB0DF0, u32 key, item*, u32 0xBADCADDE
item  := node | u32 key, value
value := bool (u8) | int/float (u32) | double (u64) | string (u16 len + bytes)
```

`key` is `crc32(name) ^ 0xFFFFFFFF` (reflected CRC-32, init `0xFFFFFFFF`, no
final xor). The file stores no type tags; the serialiser knows each type at the
call site, which is why the hook below is the reliable way to recover the
schema.

### Hook points

`cSeasonDirector::SerialiseToSavefile` is at **`0x774470`**. It is called on
every save and receives the serialiser object as its only stack argument
(`__thiscall`, `ret 4`). Read the vtable from that object, then hook:

| Vtable slot | Method |
|---|---|
| `+0x0C` | `BeginObject(name, bool)` |
| `+0x10` | `EndObject(name)` |
| `+0x9C` | bool: `(name, bool*)` |
| `+0xA4` | float: `(name, float*)` |
| `+0xB0`, `+0xB4` | int: `(name, int*)` (both slots resolve to the same function) |
| `+0x28`, `+0x30`, `+0xD4` | string methods |

On the live process the write vtable was `0xC50454`; the method addresses were
`0xA39FC0` (begin), `0xA38E80` (end), `0xA39B10` (bool), `0xA395E0` (float),
`0xA394E0` (int), `0xA39770` / `0xA396E0` / `0xA3B8B0` (strings). The vtable
address is allocated at run time, so resolve it from the object rather than
hardcoding it.

The section routines call the serialiser from these return addresses (the
containing function starts earlier; the address is the instruction after the
`call`, which is what a hook sees):

| Section | Call site(s) |
|---|---|
| SeasonMode | `0x774470` (entry), tracks `0x773028`, modes `0x7732FB`, played modes `0x773B4B`, episodes `0x7759B6`, championship `0x77629A` |
| Settings (profile) | `0x78A628` (AudioVolume `0x78A65A`, Music `0x78A685`, Brightness `0x78A6B0`, Control Variation `0x78A6CB`, Vibration `0x78A6E0`, SplitScreen `0x78A6F5`, OptionVersion `0x78A717`, Difficulty `0x78A762`, GfxQuality `0x78A793`) |
| QuickRace | `0x41C330` (Version `0x41C36F`, reminders `0x41C435`) |
| GameProgression | `0x41B819` (Version `0x41B858`, stats `0x41B8ED`+, tutorial flags `0x41BFB9`+, takedowns `0x41C06E`, HUD flags `0x41C0B4`) |
| Unlockables | `0x41AD60` (Version `0x41ADAD`, `Unlock00` `0x41AE80`) |
| Garage | `0x41A874` (Version `0x41A8B8`, `PaletteIndex` `0x41A985`, favourites `0x41A9F5`) |
| Online | `0x41A30B` (Version `0x41A34A`, `RaceForm` `0x41A3D3`, `RaceFormGuide` `0x41A3F2`, `RaceStartedMarker` `0x41A407`, `NumDisconnects` `0x41A420`) |
| TrackRecords | `0x41A0D9` (Version `0x41A118`, `LH0` `0x419E43`) |
| Decals | `0x419D28` (Version `0x419C5B` for Controls, `HasPureSave` `0x419D53`) |
| Controls | `0x419C19` (Version `0x419C5B`); map header/blob `0x78A9D3`, `0x78AA12`, `0x78AAB7`, `0x78AAD0`, `0x78AAE9` |
| Global settings (`config_ss.cfg`) | `0xA12A18` (Version `0xA12A56`, `ScreenWidth` `0xA12A98`, `ScreenHeight` `0xA12AB4`, `VSync` `0xA12ACC`) |

The executable's normal `.text` is readable on the current Steam install and
these addresses match the live process; the packing note above applies to the
`Stext`/`.securom` sections, not to this code.

### Field schema

`Root` (profile) is `FileVersion` (float) then, in this order: `Settings`,
`QuickRace`, `GameProgression`, `SeasonMode`, `Unlockables`, `Garage`, `Online`,
`TrackRecords`, `Decals`, `Controls`.

**Settings** — `Version` float; nested `Settings`: `AudioVolume`,
`MusicVolume`, `Brightness` (float), `Control Variation` (string, written twice
by the string API), `VibrationEnabled`, `SplitScreenVertically` (bool),
`OptionVersionNumber`, `Difficulty`, `GfxQuality` (int). The global
`config_ss.cfg` root has `FileVersion` and `Settings` with `Version`,
`ScreenWidth`, `ScreenHeight`, `VSync`.

**QuickRace** — `Version` float, then `reminder0`..`reminder14` (int). The
reminder values include `-1`, small negative numbers and `10000000`; their
meaning is not known yet.

**GameProgression** — `Version` float; `Total` and `Best` are 25 ints each:
`PowerplaysTriggered`, `Crashes`, `RouteChangersTriggered`, `DistanceDriven`,
`NearMisses`, `AirTime`, `RivalsWrecked`, `TotalDrift`, `BestDrift`,
`TrucksPassed`, `SuddenDeathTime`, `TruckCombo`, `ChopperWavesPassed`,
`ChopperPerfectWaves`, `AirStrikeCombo`, `MissilesReturned`,
`EliminationSurvived`, `PlayTimeRace`, `PlayTimeElimination`,
`PlayTimeSurvival`, `PlayTimeAirStrike`, `PlayTimeAirRevenge`,
`PlayTimeTimeTrial`, `PlayTimeTotal`,
`TimeSpentWatchingYourselfGetWrecked`. Then seven bools
(`ShownSeasonModeTutorialVideo`, `ShownHelicopterRevengeTutorialVideo`,
`ShownHelicopterSurvivalTutorialVideo`, `ShownDemolitionTutorialVideo`,
`ShownEliminationTutorialVideo`, `ShownNemesisTutorialVide`,
`ShownTimeTrialTutorialVideo`), `HasPlayedTutorial` (bool),
`NumTakedownsTrigged` and `HudSlowMoFlags` (int).

Stat encoding: stored as `value + 1000000000`; `999999999` means "not set".
`DistanceDriven` additionally has bit 31 set in the file (`0x80000000 | value`);
mask it with `0x7FFFFFFF`. `PlayTime*` is in seconds.

**SeasonMode** — `Version` float, `CurrentEpisode` int, `RaceDCB`,
`ChopperDCB`, `NemesisDCB`, `TimeTrialDCB` floats,
`mLastEventsFinishingPositions[0..4]` ints. Then:

| Node | Fields |
|---|---|
| `progFlags` | `ESPF_UNLOCKED_QUICK_PLAY_TRACK`, `ESPF_UNLOCKED_QUICK_PLAY_GAME_MODE` (bool) |
| `newQuickPlayTracks` | one bool per track, named as below |
| `newQuickPlayGameModes` | one bool per mode |
| `playedGameModesStr` | `0PLAYER`, `1PLAYER`, ... each with the lowercase mode bools |
| `Episode0`..`Episode11` | `Event0`..`Event5`, `Episode` stats, `PlayOrder` int, `PlayedComingUpMovie` bool |
| `championship` | `championshipTable` (eight `player0`..`player7` nodes), `leaderboard` and `oldLeaderboard` (eight `indexN` nodes with `playerIndex`, `championshipPoints` ints) |

An event is `Position` (int), `Score` (int), `Time` (float),
`ShownUnlockedAnim` (bool). Unplayed events are `-1`/`-1`/`-1`; a positive
`Time` counts as played, and unlockers write `0`/`0`/`0.1` as a 1st-place
result. `PlayOrder` is `-1` for an unplayed episode. The
per-episode `Episode` node holds `PowerplaysTriggered`, `Crashes`,
`RouteChangersTriggered`, `DistanceDriven`, `NearMisses`, `AirTime`,
`RivalsWrecked` as ints. `RivalsWrecked` has been seen as `0x00010031` while the
profile total was 49, so the low 16 bits look like the count; the serialiser
itself writes an `int`.

Track names (19): `airport_test_03A`, `docksA`, `docksB`, `docksC`, `docksD`,
`DowntownA`, `DowntownB`, `DowntownC`, `end_sequenceA`, `GraveyardA`,
`GraveyardB`, `nem_downtownA`, `nem_graveyardA`, `nem_graveyardB`,
`nem_stormA`, `nem_trainingA`, `nem_warehouseA`, `PowerplantA`,
`PowerplantB`.

Mode names (25): `AISkillTests`, `CarCapture1`..`CarCapture4`, `ChampRace`,
`Demolition`, `Development`, `Elimination`, `EndSequence`, `FinalChampRace`,
`HelicopterRevenge`, `HelicopterSurvival`, `LearningAll`, `LearningDrift`,
`LearningHazzards`, `LearningJustRecord`, `Nemesis`, `NemesisMulti`,
`NemesisSplitScreen`, `QuickRace`, `TimeTrial`, `TimeTrialNoPowerplays`,
`Tutorial`, `UnlockVid`. The per-player `playedGameModesStr` children use the
same names lowercased.

**Unlockables** — `Version` float; `DLC` with `Unlock00`..`Unlock15` bools.

**Garage** — `Version` float; one node per car, each with `PaletteIndex` (int);
then `FavouriteVehicle0`..`FavouriteVehicle2` ints (car-name hashes). The 84
car names are: `Musclecar_01`..`Musclecar_16`, `Musclecar_Drone`,
`Musclecar_Ghost`, `Supercar_01`..`Supercar_16`, `Truck_01`..`Truck_08`,
`Truck_Demolition`, `Unique_01`..`Unique_20`, `Placeholder_01`..`Placeholder_20`,
`NemesisTruck01`.

**Online** — `Version` float, `RaceForm` int, `RaceFormGuide` int,
`RaceStartedMarker` bool, `NumDisconnects` int, `RVData` with `RVLogin` and
`RVPassword` strings. The credentials must never be logged or rendered.

**TrackRecords** — `Version` float, `LH0` int, then an opaque block (the
serialiser does not name the rest). **Decals** — `HasPureSave` bool plus an
opaque bitmap.

**Controls** — `Version` float; `DecalAnchoviesPC` (opaque); nested `Controls`
with `ControlsVersionNumber` float, `MaxElements` int (32), `Elements` int (32),
`Size` int (`0xB080` = 32 × `0x584`), `ControllersMap` int, then the raw map.
A written map block is 69 records of five u32s: `input`, `device`, `type`,
`value`, `action`; `input` is a Windows virtual-key code for keyboard bindings.
Two blocks are written, the rest is untouched memory. Action names are not in
the save.

The live log was captured with `research/frida_save.py` in the save-converter
repository; it installs the hooks on the first save and records the whole file
on the second.

### Career rules: credits, cars and event unlocks

The rules live in `data\resident.ark` (extract with `Split_Second_ARK_Tool -e`);
the XML career config is `4683.dat` in the extracted set. It defines:

- **Initial cars** (`<InitialCars>`): `Musclecar_01`, `Supercar_04`, `Truck_03`.
- **Basic cars** (`<UnlockableBasicCars>`): credits thresholds 100, 200, 300, 400,
  500, 650, 800, 1000, 1200, 1400, 1600, 1800, 2000, 2200, 2400, 2600, 2800,
  3000, 3300, 3600 (`Musclecar_09` is last).
- **Elite cars** (`<UnlockableEliteCars>`): `Unique_02`, `Unique_01`, `Unique_03`,
  `Unique_04` need 36, 64, 80, 96 championship points (`Unique_01` also
  `NumEpisodesThatMustBeFinished="6"`).
- **DLC cars** (`<UnlockableDLCCars>`): 16 cars (`Musclecar_11..16`,
  `Truck_05..08`, `Supercar_10..16`), unlocked by `DLC` → `Unlock00..15`.
- **Credits per event:** 50 for 1st, then 40, 30, 25, 20, 15, 10, 5 for 2nd–8th.
  No credit total is stored in the save; the game computes it from the event
  results that count.
- **Episodes:** 12, each with four Qualifier events, one Championship event
  (ChampRace, awards championship points 8..1, not credits) and one Extra event
  gated by that episode's `RivalsWrecked` (`UnlockCriteria Type="RivalsWrecked"
  Data="20"`, `25` or `30`).

Unlocking every car therefore requires: all 72 events won (3600 credits), every
episode's `PlayOrder` set in order (`0..11`) and `PlayedComingUpMovie` true so
the episode's events count, every episode's `RivalsWrecked` at least 30 so the
Extra events are unlocked and counted, the player row's `championshipPoints` at
least 96, and the 16 DLC flags true. Verified in the retail game: after writing
exactly those values the Season screen shows 3600 total credits, all events at
1ST and the banner "ALL VEHICLES UNLOCKED!". The garage stores no per-car
unlock flag — all 84 car nodes exist even on a fresh profile, so availability is
derived entirely from these values.

The quick-play block (`progFlags`, `newQuickPlayTracks`,
`newQuickPlayGameModes`, `playedGameModesStr`) is still unmapped: setting all
of them at once crashed the retail game while loading the profile (`Fault
offset 0x0012f6b2`, right after the profile read), so it is not written by the
save editor.

## The physics world (Havok 5.5.0, checked 2026-12-22 on Downtown)

- Seen in one running game: `*(0x00D9A1F8)` is the `hkpWorld` (`0x00D9A200`
  holds it too).
- World +0x20: the fixed simulation island. +0x28/+0x2C: array and count of
  active islands. +0x34/+0x38: of inactive ones. Island +0x48/+0x4C: array and
  count of bodies (`hkpRigidBody`).
- Body +8 world, +16 shape, +112 name, +184 island, +224 transform (three
  rotation columns and the position, four floats each).
- The static road is the body named `environment_collision`: an
  `hkpMoppBvTreeShape` (child shape pointer at +52) over an
  `hkpExtendedMeshShape` (subpart array at +80, count at +84; per 64-byte
  subpart: triangles +16, vertex base +20, stride +24, vertices +28, index base
  +48, stride +52, index type +56).
- A detonator lap, snapshot on the grid and again before the finish: 168 bodies,
  then 417. Power plays moved bodies that were already there
  (`PP18_Collision_I_rig` down 20 m, two `footbridge_coll_grp` down 3 to 4 m,
  `coll_01` pieces) and added debris (bodies named `primitive`). None removed.
- On disk the same data is in `data/environments/levels/<level>.ark`: LZSS
  compressed (4 KB ring starting at 0xFEE, flag bits low first, set = literal)
  Havok packfiles that carry their own type layouts. In the Downtown mesh each
  subpart is its int32 index triples, then float4 vertices, 16-byte aligned.

The overlay's dev build draws this live. It is for checking the server's logic;
the server learns from recorded races only.

### What makes a body a hazard (Downtown files and one live race, 2026-12-22)

- Body +12 points at the game's export record; record +4 points back at the
  body, +0 is its type. Type 4 is a scripted ("animated") body: +8
  `AvoidedByAI`, set on 37 of 475 such records on Downtown. Type 2 is a trigger
  volume.
- Body +216 motion type (6 keyframed, 7 fixed, others dynamic), +412 inverse
  mass, +44 collision filter (layer in the low 5 bits: 2 props, 10 triggers,
  11 blast areas, 18 debris, 19 scripted pieces).
- In the files only: `HavokRespotBoxExportUserData.forceCrash` (4 of 8 boxes),
  `HavokAreaOfEffectExportUserData` (276 areas with an event name).
- Not known: how the game decides that hitting a wall wrecks a car.
- Seen in a race: cars are layer 0, mass 1600; a power play's clutter is layer 2
  props of 2 to 120, driven straight through; the one thing that hurt (a bus)
  was a type 4 body on layer 19 with `AvoidedByAI` set.
- `AvoidedByAI` does not mark every hazard: the 14 m bus-shaped `coll_01`
  bodies (keyframed, layer 19) have it clear, and AI cars regularly crash into
  them, so the flag likely means only "the AI steers around this" (assumed to
  be intentional). Treat every keyframed layer 19
  body of some size as one.
- Power play mesh pieces (the 11 m burning vehicle, road blocks) use
  `hkpStorageExtendedMeshShape`, not `hkpExtendedMeshShape`; same leading
  layout. Matching only the latter name missed them.
- Seen in play: scripted obstacles that have moved from where they were first
  seen are almost always deadly; ones that have not moved are mostly harmless.
- Roadside furniture (rails, posts) is `furniture_collision`: a fixed
  `hkpExtendedMeshShape` on layer 2 (the loose props' layer) with no triangle
  subparts. Its pieces are in the shape subparts at +88 (count +92, 64 bytes
  each: child list +16, count +20, quaternion +32, translation +48), mostly
  `hkpConvexTransformShape` (child +24, transform +32) over convex vertices.
  Downtown: 1223 pieces.
- `environment_collision` includes backdrop triangles kilometres outside the
  track; anything indexing the meshes spatially needs a window.
