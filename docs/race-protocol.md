# Race traffic

What the games send each other during a race. This was worked out from eight
captures of two PCs with unmodded games, all through this server's race tunnel, seen
from one of the two machines. Direct game-to-game traffic was not captured.

Each statement is marked:

- **Confirmed**: matches every captured packet, or a deliberate test.
- **Likely**: fits the data, but has had no test that could disprove it.
- **Guess**: an idea to test.

Offsets count bytes from 0. Numbers are little-endian.

## Packets

**Confirmed.** The same PRUDP framing as the server traffic, with two
differences: nothing is encrypted, and the checksum is computed with `0` where
server traffic uses `0xd2`. One datagram often holds several packets.

| Bytes | Field |
|---|---|
| 2 | `11 11` |
| 1 | type (low 3 bits) and flags (high 5 bits) |
| 1 | session |
| 4 | signature |
| 2 | sequence number |
| 4 | connection signature, `SYN` and `CONNECT` only |
| 1 | fragment number, `DATA` only |
| 2 | payload size, if flag `0x8` is set |
| n | payload |
| 1 | checksum |

## Peer sessions

**Confirmed** from the tunnel captures (matches 155 to 171, both directions
seen because the tunnel carries both). Between two games there are *two*
PRUDP sessions, one initiated by each side, over the one station socket
(UDP 9103 directly, or the tunnel port). Source and destination bytes are
both `0x11`. Each session has its own random session ID (one byte, never 0)
and connection signature (the four bytes in `SYN`/`CONNECT`); sequence
numbers are counted separately for reliable data, unreliable data and pings,
CONNECT being sequence 1 of the reliable space.

The side that initiates a session sends, in order:

1. `SYN` (kind 0, flags `NEED_ACK|HAS_SIZE`): session 0, signature 0,
   sequence 0, connection signature placeholder `0`, size 0. The answer is
   a `SYN` with `ACK|HAS_SIZE` whose connection-signature field holds the
   initiator's signature.
2. `CONNECT` (kind 1, flags `RELIABLE|NEED_ACK|HAS_SIZE`): the session ID,
   signature = own connection signature, connection-signature field = the
   peer's, and a 12-byte payload: a u32 length (8) and two u32s. The first
   initiator sends `0, 0`; the side initiating the second session sends the
   two station handles (`0x00C00001`, `0x00C00002`) there (**Confirmed** in
   every captured join, both host orders).
3. The answer is a `CONNECT` with `ACK|HAS_SIZE`, the responder's own
   session ID and signature, empty payload.

Reliable `DATA` (flags `RELIABLE|NEED_ACK|HAS_SIZE`) is acknowledged by a
`DATA` with `ACK|HAS_SIZE`, empty payload, sequence = the acknowledged
sequence, in the *acknowledger's own initiated session*. Both sides send a
`PING` (kind 4, `NEED_ACK|HAS_SIZE`) about once a second when nothing else
is due, answered the same way in their own session. Leaving sends a
`DISCONNECT` (kind 3, `RELIABLE|NEED_ACK|HAS_SIZE`, next reliable sequence)
on each side's own initiated session, answered like a reliable `DATA`.

Fragmentation follows `src/server.rs`: a payload is split into chunks, the
fragment byte counts 1, 2, … and the last chunk carries 0. In the captures
Payloads are chunked at 963 bytes (977/991-byte datagrams depending on
header variant; 116 instances across 43 captures, 2026-12-13); the
server's own 900-byte message
chunks are accepted by the game, so any chunking that reassembles is fine.

Reliable packets the peer does not acknowledge are resent with the same
sequence (**Likely**, from the PRUDP design; no loss was captured in the
tunnel). The server's client connections resend after 1.5 s, eight times.
Reliable order is strict: ACK each received sequence individually, buffer
sequences ahead of a missing one, and never skip past the gap. An older
retransmission is ACKed and dropped. Skipping ahead when a UDP fragment
was lost or reordered emitted the tail as a standalone NetZ payload and
dropped the retransmitted head as old; live 2026-12-18 a public lobby's
host join burst left one stand-in at `SYNCING` for minutes, the host
never getting its lobby objects acknowledged in order.

## NetZ packets

**Confirmed.** A payload is one NetZ packet:

| Bytes | Field |
|---|---|
| 4 | size: the payload length minus 5 |
| 1 | packet type, below |
| n | body |
| 1 | checksum, as in bundles above |

Types seen between games (bundle messages carry the same type byte as their
first byte, without the size or checksum). The names and the dispatch are
**Read** from the retail executable: `ObjDupProtocol`'s receiver switch
(`0x5a70a0`) on the wire type byte, with one handler function per type
(addresses in the last column; handler arguments are the parsed packet, a
process flag, a trace flag and a trace context). Types not listed (3, 6, 7,
9, 0xc, 0xe, 0x11–0x13, 0x16–0xfd) fall through the switch and the packet is
rejected as invalid; `0xfe` is silently accepted, `0xff` is EOS.

| Type | Name | Where | Meaning | Handler |
|---|---|---|---|---|
| `0x00` | JOIN_REQUEST | alone, reliable | Join request carrying one AuthenticationInfo (below), sent once by the joining station right after the host's `0x15` answer; the host reciprocates with its own SYN about 12 ms after receiving it, and not before (match 199) | `0x5a6110` |
| `0x01` | JOIN_RESPONSE | bundle, reliable | Station/session mapping with a response byte, sent once by the side that initiated the second session, right after it connects: `01 01 <station A> <station B> 00 00` (12 bytes; the second byte is the response code the handler logs) | `0x5a6330` |
| `0x02` | UPDATE | bundle, reliable or not | Duplicated-object data: `<handle u32> <dataset u8> <stream>`. Reliable for setup objects, unreliable for car updates | `0x5a4db0` |
| `0x04` | DELETE | bundle, reliable | Object deletion: `<handle u32>` (**Confirmed**: format from the guest's deletes of the stand-in's car/game-mode objects in combined lobbies, 2026-12-13; the stand-in sends it likewise when quitting at race load) | `0x5a6690` |
| `0x05` | ACTION | bundle, reliable | Object action/method call (not seen between games in our captures) | `0x5a6700` |
| `0x08` | CALL_OUTCOME | bundle, reliable | `08 <counter u16> 01 00 06 00` (7 bytes). Sent by the receiving side after object migrations and at join; the counter counts up per sender like other RMC counters (263, 264, … in captures); the meaning is **Likely** a duplication-master acknowledgement of the preceding subtype-1 create, in order | `0x5a6e80` |
| `0x0a` | EVENT (library name RMC_CALL) | bundle, reliable; alone, unreliable | In a bundle: an event (below). Alone: the station clock packet below, every 2 s and in a burst at join | `0x5a6480` |
| `0x0b` | RMC_RESPONSE | bundle, reliable | A reply per duplicated object after the join-time updates: `0b <counter u16> 01 00 06 00 <state bytes>` (15 bytes) | `0x5a6e10` |
| `0x0d` | FETCH | bundle, reliable | Answer to `0x01`: `0d 01 00 <station A> <station B>` (11 bytes) | `0x5a67c0` |
| `0x0f` | BUNDLE | alone, reliable | A bundle (above) | `0x5a6f20` |
| `0x10` | DOPROTOCOL | bundle, reliable | Create a duplicated object (below) | `0x5a5470` |
| `0x14` | GET_PARTICIPANTS_REQUEST | alone, reliable | Station URL announce (below) | `0x5a60d0` |
| `0x15` | GET_PARTICIPANTS_RESPONSE | alone, reliable | Answer to `0x14`: `15 <u32 1> <u8 0>`; on receiving it the joining station sends its JOIN_REQUEST | `0x5a55d0` |
| `0xff` | EOS | alone, reliable | End of session for a station | `0x5a6860` |

### The station clock packet (`0x0a` alone)

**Confirmed** in structure: each station sends one every 2 seconds (and
a burst of about a dozen as it joins). It is an RMC call on the
SessionClock object (target `0x04800003`); that class registers three
methods (**Read** from the retail executable: `_DOC_SessionClock`'s
constructor registers AdjustTime, SyncRequest and SyncResponse in that
order, IDs generated sequentially — 11, 12, 13 in captures). A pulse is
a SyncRequest carrying one millisecond clock; the peer answers with a
SyncResponse echoing that clock, then its own, then zero. When a game
sends them, and what it does with the answer, is under "What the game's own
code does". Body
(counts below exclude the type byte and the trailing checksum):

| Bytes | Field |
|---|---|
| 2 | RMC counter, counting up per sender |
| 4 | Flags: `0x3c` base plus a method bit: `0x043c` on SyncRequest, `0x083c` on SyncResponse, in every capture from both stations (38k samples, 2026-12-13) |
| 4 | Source station handle |
| 4 | Target object `0x04800003` (the SessionClock object) |
| 2 | Method ID: 12 SyncRequest, 13 SyncResponse (11 AdjustTime, never seen between games) |
| 8 | Millisecond clock (SyncRequest), or the echoed clock (SyncResponse) |
| 8 | Own millisecond clock (SyncResponse only) |
| 4 | Zero (SyncResponse only) |

So a SyncRequest payload is 30 bytes and a SyncResponse 42, the two
undecoded lone-`0x0a` sizes noted under "Message bundles" — they are
this packet, not a race-start call.

### Station URL announce (`0x14`)

**Confirmed.** Sent reliably by a joining station right after its session
connects: `14 <u32 counter = 3>` then its station URLs, each a u16 length
(including the NUL) plus the text, then the packet checksum. Three URLs are
sent (the game's own addresses, LAN and public, each tagged `RVCID=<PID>`),
whether or not the race tunnel rewrites them for the peer — through the
tunnel the peer still connects to the tunnel port it was given by the
server, and treats these as the station's other addresses. The host answers
`0x15` and then initiates its own session back.

### Join request (`0x00`, AuthenticationInfo)

**Read** from the retail executable (receiver `0x5a6110`; the info is
parsed/printed by `0x5a7990` as "Authentication info: %d,%d,%d,%d,%d,%d" and
built for a response by `0x5a7a70`). The 34-byte body is one
AuthenticationInfo serialized packed (the in-memory struct has a padding
byte after the third byte, which the packed form drops):

| Wire bytes | In-memory offset | Field | Value in captures |
|---|---|---|---|
| 0 | 0 | byte | 2 (builder constant) |
| 1 | 1 | byte | 2 (builder constant) |
| 2 | 2 | byte | 12 (`0x0c`, builder constant) |
| 3–6 | 4 | u32 | `0x00110001` — a session-object field (getter `*(session+0xc)`) |
| 7–10 | 8 | u32 | `0x07100096` — a session-object field (getter `*(session+0x10)`) |
| 11–14 | 12 | u32 | `0x00000468` — a global session field (response builder reads `*(session+0x40)`) |
| 15–18 | 16 | u32 | 0 (the response builder zeroes it) |
| 19–22 | 20 | u32 | `0x00300002` (**Likely**, by the same packing; not in the parse list) |
| 23 | 24 | byte | 1 (builder constant) |
| 24–33 | 25–34 | bytes | all zero in captures |

The whole packet is byte-identical in matches 160, 162, 169, 170 and 171
(from both machines): no station handle, session id, PID or address field
appears in it — the fields are library/session configuration constants, so
a third station sends the same bytes. Sent reliably alone, the reliable
sequence right after the announce. The host answers with a JOIN_RESPONSE
(type `0x01`) and its own session initiation.

### Creating an object (`0x10`)

**Confirmed** in layout from many captures; the subtype field's exact
meaning is **Likely** as read:

| Bytes | Field |
|---|---|
| 1 | `0x10` |
| 4 | counter, counting up per sender over all its creates |
| 4 | subtype: 2 for ordinary game objects, 1 and 3 only for the two station objects at join and for the per-object registrations at race setup |
| 4 | object handle |
| 4 | duplication master station handle |
| 1 | `2` |
| 4 | bytes from here to the end of the message |
| 4 | blob length |
| n | blob: `<dataset u8> <stream>`, the object's initial data (empty blob for objects with no initial data) |

Subtype 3 (one per join, the *peer's* station object) and subtype 1 (the
peer's station object from the other side, then per-physics-object
registrations at race setup) carry two extra bytes after the handle (a
`0x00c0` marker and the slot handle they belong to); their blobs are a
station's URL list and a station handle respectively. The exact split is
**Likely**; a stand-in must reproduce them byte for byte per station role.

## Message bundles

**Confirmed** for payloads whose fifth byte is `0x0f`. Car updates and power
plays travel in these.

| Bytes | Field |
|---|---|
| 4 | size: the payload length minus 5 |
| 1 | `0x0f` |
| 4 + n | a message length, then the message; repeated |
| 4 | `0`, ending the list |
| 1 | checksum (below) |

Every NetZ packet payload (a bundle, or a single message sent alone) ends
with one checksum byte: the PRUDP word-sum checksum with key `0`, over all
the preceding payload bytes (**Confirmed**: every bundle in eight captures,
1282 in one of them).

Car updates are sent unreliably (PRUDP flags `0x08`), power plays and other
one-off messages reliably (`0x0e`).

Some unreliable payloads have `0x0a` as their fifth byte (30 and 42 bytes long):
the station clock packet's SyncRequest and SyncResponse above.

## Car update (29 bytes, type `0x02`)

**Confirmed.** Each machine sends four cars, its player's and three AI cars, about
every 233 ms (four distinct car handles per sender in tunnel captures,
2026-12-13).

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | `0x02` |
| 1 | 4 | object ID of the car |
| 5 | 1 | dataset 1 (always `0x01` in car updates) |
| 6 | 23 | car state, below |

Offsets within the car state. Fields marked **Read** were read from the
game's own code (`SplitSecond.exe`: the NetZ dataset `cATVNetDSPlayerUpdater`,
written at `0x8878B0`, packed at `0x885000`, unpacked at `0x885130`) and then
checked against three logged races (about 14,000 pairs of updates). The code
addresses and the car state behind each field are in `game-internals.md`.

| Offset | Field | Status |
|---|---|---|
| 0–5 | Position as three half-precision floats: the car's world position minus the origin of the track node in 21–22. | Read |
| 6–13 | Motion, one u64, below. All zero in a paused or stopped car. | Read, confirmed |
| 13, bits 4–5 | Accelerate, 0–3 (motion bits 60–61). A held key or full trigger gives 3. | Confirmed |
| 13, bits 6–7 | Brake or reverse, 0–3 (motion bits 62–63). A held key or full trigger gives 3. | Confirmed |
| 14–17 | Orientation, a u32 "smallest three" quaternion, below. | Read, confirmed |
| 18–19 | Millisecond clock, 15 bits. | Read |
| 20 | Steering, 15 levels from `0x00` (full left) through `0x7f` (centre) to `0xfe` (full right). | Confirmed |
| 21–22 | One u16: the index of the track node the position is relative to (repeats each lap). | Read |

Motion bits 0–9, 10–19 and 20–29 are the velocity x, y, z; bits 30–39, 40–49
and 50–59 the angular velocity x, y, z. Each 10-bit value is a small float:
bit 9 sign, bits 5–8 exponent with bias 7, bits 0–4 mantissa (exponent 15 with
mantissa 30 or 31 is infinity or NaN, exponent 0 denormal). The encoder
truncates, so values read about 1% low. Checked: velocity matches the position
change over the clock interval (median ratio 1.012).

Orientation bits 0–1 give the largest component of the quaternion `(x, y, z,
w)`, which is left out and made positive; bits 2–11, 12–21 and 22–31 hold the
other three in order, each `n / 1023 · √2 − 1/√2`. Checked: the car's local
`+z` axis points along its velocity.

Velocity and position are in the same world units, with no scale applied: metres
(the game's own mph field is the velocity × 2.237; `game-internals.md`).

Tested with a keyboard and an Xbox controller. The 15 steering levels are
`0, 18, 36, 54, 73, 91, 109, 127, 145, 163, 181, 200, 218, 236, 254`; no car in
any capture sent another value. The controller's triggers gave pedal values 0,
2 and 3; some other cars also send 1.

## Events (type `0x0a`)

**Confirmed**: every captured message of type `0x0a` in a bundle has this
shape.

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | `0x0a` |
| 1 | 2 | RMC counter, counting up per sender |
| 3 | 4 | Flags (for clock pulses: the station-slot word, above) |
| 7 | 4 | Source station handle |
| 11 | 4 | Target object handle (`cDOMessages` for race events, `SessionClock` for clock pulses) |
| 15 | 2 | Method ID: 15 (`ProcessMessage`) for race events; 11/12/13 for clock pulses |
| 17 | 1 | kind of event |
| 18 | 2 | body length: the message length minus 20 |
| 20 | n | body |

Kinds seen: `0x64` power play, `0x67` car state, `0x68` takedown, `0x69`
countdown/timer and `0x6f` race progress, below. Kind `0x69` (36 bytes,
host-sent at load and during the race) has two body shapes: stages
`[0][start clock ms][duration ms][-1]` (60000, then 20000 60 s later)
and ticks `[1][0][0][0..2]` (decoded from 39 captures, 2026-12-13).
Kind `0x6d` (80 bytes, 60-byte all-zero body) was seen once per session
early, in both directions. A kind `0x00` noted earlier was not seen in
42 tunnel captures (2026-12-13).

### Car state (kind `0x67`, 32 bytes)

| Offset | Size | Field | Status |
|---|---|---|---|
| 20 | 4 | car, 0–7 | Confirmed |
| 24 | 4 | state | |
| 28 | 4 | millisecond timestamp (constant `0x87010f` when state is 5) | Likely |

| State | Meaning | Status |
|---|---|---|
| 1 | wrecked | Confirmed: four filmed wrecks |
| 2, then 3 | back on the track, about 3.4 s after the wreck | Confirmed |
| 3 alone | placed on the track at the start, every car | Likely |
| 5 alone | placed, the local player's car in the host's burst (fixed timestamp field `0x87010f` in all captures) | Confirmed (captures) |
| 4 | sent around the end of a race (car 2 seen) | Guess |

AI cars report their wrecks the same way.

### Power play (kind `0x64`, 40 bytes)

**Confirmed**: four power plays fired by the player each produced one of these.
AI cars use it too.

| Offset | Size | Field | Status |
|---|---|---|---|
| 20 | 4 | ID of the power play: the same whichever car fires it, in every race on that track | Confirmed |
| 24 | 4 | a small index, 0–25 seen, fixed per ID: likely its number on the track | Likely |
| 28 | 4 | another small index, usually fixed per ID but not always, see below | |
| 32 | 4 | car that fired it, 0–7 | Confirmed |
| 36 | 4 | millisecond timestamp | Likely |

The ID looks like a hash of a name, not an index. Offset 28 names the stage:
**confirmed** on 2026-12-08, when the player fired Airport Terminal's
`229f5931` twice, sending 15 the first time and 27 the second, and each time
a different route change followed (table below). So `d94c76f5` on Downtown
Central, seen with 11, 12 and 15 (car 7 sent both 11 and 15), likely has
several stages too.

With two machines, each sends the power plays of the cars it owns (its player
and its AI cars): confirmed on 2026-12-07 against the server's recording of
both senders, one machine sending only even car numbers and the other only
odd ones. The host has the even cars: on 2026-12-08, with the other machine
hosting, the same game sent cars 1, 3, 5 and 7 and its player was car 1. How
cars are shared out among more players is unknown.

A car's number is its slot's place in the room state's list (below): the
players first (the host 0), then the AI in the order they were picked
(verified 2026-12-08 against the game's memory in match 17: slots 0, 2, 4
and 6 run on the host, 1, 3, 5 and 7 on the guest, AI slots 2-7 holding the
picked drivers). The slot messages name each slot's car object. In every
two-player race seen (7 to 17), the host created its six AI cars with
consecutive handles in slot order and then its own car, so the host's own
car has the highest of its handles, not the lowest: numbering each machine's
cars in the order they first appeared, as `replay.rs` did before, gave the
host's player's events to the last AI car and shifted the host's AI cars by
one.

No field has been found that separates level 1 from level 2.

#### Which track sections a power play opens

**Confirmed** on 2026-12-07 by firing power plays with the overlay logging the
game's track sections (its `overlay.log`) and `mods/telemetry-log` logging the
datagrams, lined up by wall clock (`decode.py --events --overlay`). A link
`a->b` is between two of the game's track nodes, as the server's replays and
road maps number them.

| Track | ID | Kind | Opens | Closes |
|---|---|---|---|---|
| Downtown Central | `0cbdebba` (25, 25) | route change, fired by the player | the section from link 39->231 (the branch the website draws), 6.3 s after firing | the section from link 0->1 |
| Airport Terminal (track 0) | `1fd321e6` (2, 3) | route change, fired by the player | the sections from links 21->367 and 99->375, 7.0 s after firing | the sections from links 99->270 and 21->309 |
| Airport Terminal | `18056958` (1, 1) | shortcut, fired by the player and AI cars alike | the section from link 129->380, within 2 s, for about 4 s | the same section again |
| Airport Terminal | `229f5931` (14, 15) | route change, first stage | the section from link 172->402, 4.5 s after firing | the section from link 172->412 |
| Airport Terminal | `229f5931` (14, 27) | route change, second stage (the same power play fired again) | the section from link 100->101, 3.2 s after firing | the section from link 172->402 again |

A route change stays changed for the rest of the race. In the race where the
player fired nothing, no section changed: AI cars fired 17 power plays on
Downtown Central, never `0cbdebba`. Takedowns by a route change's collapse
name it and come about 6 s after it was fired. The overlay reads the sections
every 2 s, so its times are only that close.

The race traffic carries the power play, never the sections: a game that knows
which sections each ID opens (the table above, or the game's own data) can
follow the track's state from the events alone. The server could do the same
from its replays.

### Takedown (kind `0x68`, 36 bytes)

| Offset | Size | Field | Status |
|---|---|---|---|
| 20 | 1 | car that caused the wreck | Confirmed |
| 21 | 1 | car that was wrecked | Confirmed |
| 22 | 2 | 0, 2 or 4; with 4, offset 28 holds the power play's two indexes | |
| 24 | 4 | the power play responsible, as in its own message | Confirmed |
| 28 | 8 | `ff ff 00 00 ff ff 00 00`, or the power play's words at its offsets 24 and 28 | Confirmed |

In 46 of 46 captured, the car at offset 20 had fired a power play with the same
ID in the 15 seconds before, and in 45 the car at offset 21 reported a wreck
within a second. A power play wrecking two cars sends two. Wrecks from hitting
the scenery send none.

### Race progress (kind `0x6f`, 21 bytes)

**Confirmed.** One byte at offset 20 rising in steps (75, 81, 88, …) to 100
during load, then held at 100 about every 5 seconds (43 captures,
2026-12-13).

## Other messages

### Which object each message is about

**Confirmed** on 2026-12-08 from the running game: every type `0x02` message
starts with a 4-byte object handle and a dataset number. The top 10 bits of
the handle are the object's class, and the live objects of each class (found
by their vtables, `game-internals.md`) hold these handles:

| Class (`handle >> 22`) | Handles | Object | Messages |
|---|---|---|---|
| 0 | station in bits 16-21, index in bits 0-7 | station-connection registration objects (C++ class not pinned: no live instances found in a heap scan of the host process, 2026-12-13 - likely transient; `_DO_RootDO` by role) | subtype-3 create of the joiner's station registration and subtype-1 create of the sender's (in the `0x01` bundle) |
| 3 | `0x00C0000N` | `Quazal::_DO_Station`, one per game | dataset 1: station URLs (`m_dsConnectionInfo`); dataset 4: `[3, 0]` |
| 4 | `0x01000002` | `Quazal::_DO_Session`, one per game | session attributes: a `KEY=value\|...` text blob |
| 5 | `0x01400xxx` | `Quazal::_DO_IDGenerator`, twenty-one per established station | dataset 1 (`m_oMasterRange`), 8 bytes, sent as the answer to a kind-`0x00` event (method 4, its `RequestIDRangeFromMaster` - **likely**) |
| 6 | `0x01800001` | `Quazal::_DO_PromotionReferee`, one per game | empty stream |
| 18 | `0x04800003` | `Quazal::_DO_SessionClock`, one per game | methods: AdjustTime 11, SyncRequest 12, SyncResponse 13 (clock pulses, above) |
| 19 | `0x04C00xxx` | `Quazal::_DO_cLiveDOStation`, one per game | 37-byte create blob: two clock stamps |
| 20 | `0x05000006` | `Quazal::_DO_cLiveDORoom`, one per game | 2-byte stream |
| 22 | `0x05800xxx` | `Quazal::_DO_cNetChatParticipant`, one per game | 13-byte stream: two stamps |
| 23 | `0x05C00004` | `Quazal::_DO_cDOMessages`, one per game | method `ProcessMessage` 15 (race events, below); empty stream |
| 24 | `0x06000005` | `cATVNetDOGameSetup`, one, the host's | `0x02`, 9 bytes: difficulty, mode and track (`02 05 00 00 06 01 <difficulty << 4 \| flag> <mode> <track>`; below) |
| 25 | `0x0640xxxx` | `cATVNetDOPlayerSetup`, one per game | `0x02`, 41 bytes (dataset 1, player data with the name) and 42 bytes (dataset 2, vehicle data: car model and `KEY=value` settings) |
| 26 | `0x0680xxxx` | `cATVNetDOPlayerDOHandles`, one per car slot | `0x04`, 5 bytes, names one |
| 27 | `0x06C00007` | `cATVNetDORoomState`, one, the host's | `0x02`, 103 bytes: the AI seed, every slot's object handles, a `deadbeef` marker and a counter (below) |
| 28 | `0x0700xxxx` | `cATVNetDOPeerGameState`, one per game | `0x02`, 7 bytes: one byte that counts up (2, 3, 4, 6, 7, 8, 9, 10, 11 seen; 12 at a load abort, below) |
| 29 | `0x0740xxxx` | `cATVNetDOPlayerUpdater`, one per car | `0x02`, 29 bytes: the car update above |
| 30 | `0x0780xxxx` | `cATVNetDOPhysicsObjectUpdater`, one in a race | 27-byte create at race setup (host, peer state 3) |
| 31 | `0x07C0xxxx` | `cATVNetDONemesisTruckUpdater`, eight in a Race-mode race | listed in the room state |
| 33 | `0x0840xxxx` | `cATVNetDOGameModeUpdater`, one per car | `0x02`, 22 bytes: below |

The 14-byte `0x02` message (class 5) is none of the game's classes: an
IDGenerator. The framework class names and IDs above were pinned
2026-12-13 by scanning the running host game: for each candidate class
from the retail executable's RTTI/DDL strings (`_DO_Station`,
`_DO_Session`, `_DO_IDGenerator`, `_DO_PromotionReferee`,
`_DO_SessionClock`, `_DO_cLiveDOStation`, `_DO_cLiveDORoom`,
`_DO_cNetChatParticipant`, `_DO_cDOMessages`), resolve its vtable
(TypeDescriptor -> Complete Object Locator -> vtable), find instances in
memory and read the handle at `+0x3C` (master station at `+0x14`): the
class is `handle >> 22`. That confirms 3, 4, 5, 6, 18, 19, 20, 22 and 23
above; `_DO_DefaultCell` has a vtable but no live instances in the host
process (not a race-tunnel class in a lobby), and class 0's objects have
no instances with a handle at `+0x3C` in the DO heap - likely transient
registration objects, C++ class unpinned. Message type `0x0b`'s state bytes are not decoded; handle numbering
(the low 22 bits: station mid byte plus a per-owner index from
IDGenerator ranges) is as read in the class table above.

### Game mode data (type `0x02`, 22 bytes, class 33)

The dataset `cATVNetDSGameModeData` declares one field, `mDataBuffer`, bytes:
the game packs it itself, so NetZ's declarations say nothing of its layout.
Sent by the car's owner, rarely (5 to 11 changes a car in a race), so it is
not the power meter. Its 16 bytes (offset 6 on):

| Bytes | Field | Status |
|---|---|---|
| bits 4–35 | the race time in seconds, a 32-bit float, written at the start, each lap and the finish (equal to the results screen to the hundredth, 2026-12-22) | Confirmed |
| 8, bit 4 | set in the record a car without a finish gets as the race ends (two DNFs, one race) | Likely |
| 4–7 | changes when a car crosses the line; the same in all eight cars at the finish (`f4e4d661`, seen 2026-12-08). The low nibble of byte 4 went from 3 to 4 for every car at the end of lap 1, so the fields are packed in bits, not bytes | |
| 8, bits 5–7 | the car's takedowns: three pairs of takedowns matched three pairs of steps, gaps within 0.5 s; in a second race one car went 3, 5, 6, 7 with its takedown events (2026-12-08), the 7th a takedown event of kind 0 rather than 2 or 4 | Confirmed |
| 8, bits 0–4 | 3 or 4 | |
| 9 | a second small counter: became 2 at that kind-0 takedown | |

Joining a race also sends player names, car model names, lobby settings as
`KEY=value` text and station addresses.

### Player data (type `0x02`, 41 bytes, class 25, dataset 1)

**Confirmed** 2026-12-08 against the lobby screen of two games. Offsets in
the message:

| Offset | Field |
|---|---|
| 6 | 8 bytes, unknown (`ff ff ff ff ff ff 00 00` from one game, `00 1c 00 00 00 42 00 00` from the other) |
| 14 | `57 4d ba 68` |
| 18 | the player's name, 16 bytes with its NUL |
| 34 | unknown (`00` and `08` seen) |
| 35 | the racing number shown in the lobby, one byte (90 to 99 seen; it changes) |
| 36 | `00` or `02`, changing with the number |
| 37 | the credits shown in the lobby, one byte (0, 2, 8 and 10 seen; bytes 38 to 40 are always zero) |

### Player slot (type `0x02`, 41 bytes, class 26)

**Confirmed** 2026-12-08 in every recording with it. `02 <slot handle> 01
<game mode handle> <local> <name, NUL-terminated> ... <car handle> <human>`:
the car handle (class 29, the car update's object) at offset 36, the last
byte at 40. `local` is 1 only from the game whose own player drives that car;
the other game relays the slot with it clear, so it names the driver
(`replay.rs`). `human` is 1 for a player's car and 0 for an AI car in every
copy, relayed or not. An AI slot's name is empty, followed by leftover memory
(`de ad be ef` fill, scraps of other messages). In the lobby only the
players' slots exist, with no car handle; the AI slots are created at the
launch. In a rematch the host sends no slots for its own cars.

### Room state (type `0x02`, 103 bytes, class 27)

**Confirmed** 2026-12-08. The `u32` at offset 6 is the seed of the AI drivers'
pick (`game-internals.md`, AI drivers): the host's clock in milliseconds since
the lobby opened, stamped when the lobby opens, when a race starts, at the
finish and when the players return to the lobby. The race-start stamp comes
30 to 51 ms before the first car update, after the drivers were picked, so
a race's seed is the stamp before it (`racetunnel.rs` records it as the
match's `ai_seed`). Then a `u32` (zero), the eight slot handles at offset
14 (class 26, in car-number order), the eight truck handles at offset 46
(class 31), and at the end a counter and an 8-byte value that change with
every send. In the lobby before the first race the handles are zero; after
it they stay set. The 124-byte reliable message that creates the object
(`10 <counter u32> 02 00 00 00 <handle> 01 00 c0 00 02 66 00 00 00 62 00 00
00 01 <stamp u32> ...`) carries the stamp at offset 27, and is the only
copy of the lobby's first stamp when the guest was in the lobby as it
opened.

### Event setup (type `0x02`, 9 bytes, class 24)

**Confirmed** 2026-12-08 in match 16, the host stepping through every
difficulty and three tracks with notes kept: `02 05 00 00 06 01 <b6> <mode>
<track>`. The high nibble of `<b6>` is the AI difficulty, 0 easy, 1 medium,
2 hard, the same index as the game's `[R+0x9A8]`. Its low bit was 1
throughout that lobby and 0 in most older captures; what it means is not
known. A track and difficulty changed together arrived as two messages, the
track first.

### A third station that leaves

What a recorded leaving guest sends each other game, on its own PRUDP
sessions (race replay, two games):

1. deletes (`0x04 <handle>`) of the objects it owns: live station (class 19),
   chat participant (22), player setup (25), peer state (28);
2. `0x02 <station> 04 04 00`, marking its station as leaving;
3. DISCONNECT.

It deletes neither its lobby slot (class 26) nor its station (class 3). The
game hosting the room deals with those, which these two-game recordings do not
show.

**Verified** with the game (2026-12-22, a server stand-in leaving a lobby that
a real player had already seen it in):

- DISCONNECT alone left the station behind. A second player given the same
  station number then got nothing from the first, and both showed `SYNCING`.
- With a new number for the second player, steps 1-3 left a `SYNCING` row in
  the first player's lobby, with or without also deleting the slot.
- Deleting the slot and the station after step 2 removed the row. Whether the
  slot delete is needed as well was not tried.

A host also has to tell each guest of a later one (action `05`,
duplicate_station_message): a real guest never opened a session to the
stand-in when the host had not sent it (one run). Deleting a departed guest's station, slot, peer state and setup in
the middle of a race crashed the other game (one run).

### A host who leaves

**Seen** on 2026-12-08: when the host left a private lobby, the other game
created a new lobby at once (attributes `[2,0,0,0,0,0xDEADBEEF,1,0,0,0xDEADBEEF]`
instead of `[2,0,0,0,0,0,1,0,0,0]`), invited the player who left, and hosted
the next race, but never called `LaunchSession`. The server opens a match row
(and its replay) on that call, so the race went unrecorded. Since then the
server also opens it when a second player joins a game lobby that has none. In the new host's
race the even cars were its own.

The station that hosts is `0x00C00001` and the other `0x00C00002`, whichever
machine hosts (both ways seen). A station's player car has the game mode
handle `0x08400001`; its AI cars `0x084001xx`, not in car order.

Not found yet: the power play meter, and lap and finish times. A complete race
was searched for the times on its results screen, and no server call was seen in
the 20 seconds after it.

Probably not sent at all (2026-12-07, every datagram in eight in-game captures,
74,701 sent by one machine, searched; not yet checked from the game's code):

- **AI driver names**: none appears as text, ASCII or UTF-16, while player
  names do (in the 41-byte type `0x02` message). They are not shared at all:
  each game picks the same drivers from the room state's seed (Room state,
  above).
- **The power play meter**: every byte of the car update is accounted for, and
  the power play event's fields depend on the power play, not on who fired it
  or how full their meter was. The only frequent message is the car update, so
  a meter that changes all the time is not streamed; a rare message carrying
  it is not ruled out.

## What the game's own code does (clock, join, leave)

**Read** 2026-12-22 from the retail executable: its code dumped from a
running game (the file on disk is encrypted) and decompiled with Ghidra
9.2.2. Addresses are offsets from `SplitSecond.exe`'s base. "Read" means
it is what the code says; where a game was also seen doing it, that is
noted.

### SessionClock

A station object (class 18) with three methods; handlers at `+0x6f6760`
(SyncRequest) and `+0x6f6b50` (SyncResponse).

* **One current clock per game.** A global (`+0x99b140`) points at it. The
  constructor (`+0x6f6880` region, store at `+0x6f69a4`) always writes
  itself there, so **the newest clock object wins**. The destructor
  (`+0x6f6e00`) writes null there whichever object is destroyed.
* **A new clock has no time.** Until its first answer it reads as 1.
* **Only a copy asks.** When the object is added, a game that does not own
  it starts a job (`+0x6f6da0`) that sends SyncRequest on the *current*
  clock. The owner never asks.
* **How often:** every 20 ms while fewer than 10 answers have been counted,
  then every 2000 ms (matches the captures: a burst, then one per 2 s).
* **The request carries the asker's raw local time**, not its session time.
  So two games' request values differing says nothing about whether either
  took up the session clock.
* **The owner answers** only if it owns the object, with the echo, its
  session time and a 4-byte value.
* **The asker** estimates the owner's time plus half the round trip, smooths
  the offset from its local time, and counts the answer. After 10 the clock
  is marked synced; before that the "is the time ready" test (`+0x6f69e0`)
  says no.

So a station that is not the session's host must not create a
SessionClock: the game switches to the new, unset one. **Seen:** a stand-in
that came back to a lobby offered one; the guest stopped asking the host's
clock, asked the stand-in's about 47 times a second, and its lobby
countdown stood still. **Open:** why the stand-in's answers were not
counted (their target handle and layout look like the host's).
The server's stand-ins therefore create no SessionClock; only its host
station does (not yet seen with the game).

### Joining, on the host (`JobProcessJoinRequest`)

`ReceivedRequest` -> `CheckStationState` -> (`AuthenticateRequest` ->)
`CreateStation` -> `ApproveJoinOperation` -> `InitiateConnection` ->
`CompleteConnection` -> `WelcomeStation` -> (`WaitValidURLs` ->)
`SendWelcomeMessage` -> `PublishStation` -> `MigrateStation` ->
`DuplicateOnSessionMaster` -> `WaitForParticipating` ->
`AddStationToSession` -> `JoinSuccess`.

* A game that is not in a position to accept (`CheckStationState`) goes to
  `TransitiveJoinAttempt`, which sends a message and ends the job.
* `WaitValidURLs` polls every 50 ms until each earlier station's addresses
  are known.
* After the welcome the host creates its copy of the new station and
  migrates that station object.

### Joining, on the joiner (`JobJoinSession`)

`InitiateConnection` -> `SendGetParticipantsRequest` -> `SendJoinRequest`
-> `WaitForResponse` (answer: welcome, disconnect, denied, test the
connection, or failed; else a timeout) -> `ProcessWelcome` ->
`WaitForJoinTermination` -> `JoinSuccess`.

`WaitForJoinTermination` repeats every 50 ms until the session is in the
joined state **and every participating station is known here**. A station
the joiner is told about but never gets would hold the join there
(inferred; not tried).

### Leaving (`JobDisconnectStation`)

`WaitForLastReference` / `QueueEOS` / `WaitForEOS` ->
`InitiateDisconnection` -> `CompleteDisconnection`, with
`DeleteMainReference` and `ReleaseSystemReferences` before them. These
close the connection and drop references to the station. They do not show
which lobby objects are deleted; for that, see "A third station that
leaves", which is from a recording. `JobProcessFault` (a crashed station)
was not located.

## Joining, starting and finishing (station to station)

**Confirmed** from the tunnel captures, in order. A *joiner* is the second
game to enter a lobby; the host created the lobby. (A third station joining
follows the joiner's part towards both existing stations; see the stand-in
notes below.)

1. The joiner initiates a PRUDP session to the host (above), then sends,
   reliably and alone, its `0x14` station URL announce. A `0x51` probe
   datagram (24 bytes: `51 51`, type 5, a direction byte, the sender's PID,
   a token from the matchmaking probe call, zeros, and the key-0 checksum
   as the last byte) goes to the host's station address around the same
   time; the host answers with the direction byte set, echoing the token.
   Probes may be appended to a `DATA` datagram after its last packet.
2. The host answers `0x15`, initiates its own session back (CONNECT options
   carrying both station handles), and sends a reliable bundle: `0x01`, a
   subtype-3 create of the joiner's station object (its URLs as the host
   received them) and a subtype-1 create of the host's station object.
3. The joiner answers with a bundle: `0x0d` and two `0x08`s.
4. The host sends the lobby objects, reliably, in large bundles (fragmented
   if needed): its own Station object (subtype 2, handle `0x00C00001`, URL
   list blob), the Session object (handle class 4, a `KEY=value|...` text
   blob with the room attributes), twenty-one IDGenerators (class 5),
   and one each of PromotionReferee (6), SessionClock (18), cLiveDORoom
   (20), cDOMessages (23), the game setup (24) and the room state (27).
   The host is duplication master of all of them.
5. The joiner sends an event (bundle, kind `0x00`) to each of the twenty-one
   IDGenerators. The host answers each with a `0x02` update of that
   object (dataset 1, 8-byte stream) and a `0x0b`.
6. The joiner sends its station object's datasets (`0x02`, datasets 1 and
   4: URL list and a status byte), then creates its own objects, mastered
   by its station: peer game state (28), its cLiveDOStation (19) and
   cNetChatParticipant (22) (timestamps in their blobs), player setup
   (25) and its player slot (26); then
   updates the slot and peer state. Player setup dataset 1 (player data)
   and dataset 2 (vehicle data) follow in the same bundle.
7. The host creates its own classes 19, 22, 25, 26 and 28 the same way.
   Both sides stay in the lobby state (peer state byte 2), exchanging the
   clock packet every 2 s and pings every 1 s.

Race setup (peer state byte 3 on both, host first):

8. At peer state 3 each side first refreshes its player setup datasets
   (player data and vehicle data). The host then creates, per car slot,
   the car updater (29) and game mode updater (33) — including the
   guests' cars, mastered by the host — plus the AI slot objects
   (26), one physics object updater (30) and eight truck updaters (31).
   The host finalizes one slot at a time with the long (50-byte) car
   create and a slot update on its own class-26 object naming that
   slot's handles. The guest answers in one bundle: it creates its
   OWN game mode (43 bytes, sixteen zero stream bytes) and car
   (50 bytes, the parked grid stream) with the next indices of its
   own handle allocator, updates its own slot (26, dataset 1) naming
   those handles, and steps its peer state straight to 6 (match 268,
   both directions recorded; at a rematch the same steps use the
   next indices, match 279). At a rematch the host has recreated its
   own slot object under a new index (public lobby: index 2;
   match 279: index 8), but the owner still publishes on its own
   join-time slot object (index 1). Publishing the host's handle copies
   instead does not register the slot: the host then loops
   3 -> 4 -> 2 until its timeout (the stand-in failures of matches
   220-262, fixed by sending the owner's bundle).
9. Slot updates (`0x02` class 26) name each slot's car and game mode
   handles; the side that masters a car relays its slot with the player
   byte clear.
10. AI updaters are migrated between stations to balance the load
    (`HostMigrateAIUpdatersLoadBalanced`): with two stations the AI cars
    alternate, the joiner taking slots 2, 4, 6. The receiving side answers
    each subtype-1 registration with a `0x08` whose counter is the created
    object's handle index (match 268: handles ...0021-0029 acked 33-41).
    Peer state steps 4, then 6, then 7 on both sides.

Start (peer state 8, then 9):

11. The host sends the room state stamp, reliable. First car updates
    follow within a millisecond or two: each station sends its four cars
    (its player and its AI) unreliably every 233 ms, starting stationary
    on the grid. The race-progress event (kind `0x6f`) starts at 1 and is
    sent by the host alone about every 5 s. The owner of each car sends
    its car-state event (kind `0x67`, state 3, placed) and game mode data.
Toward a guest the stand-in mirrors the placed event, a race-progress
event and the kind-`0x69` countdown stage at peer state 7, plus parked
car updates from the owner bundle onward (combined lobbies,
2026-12-13; effectiveness at the guest gather still being verified).

Finish (peer state 10, then 11, then 2):

12. Slot updates and class-0 registrations are sent again as the DOs are
    reset for the lobby; car updates stop. A guest answers the slot
    updates by echoing each twice with the local byte clear, and the
    class-0 registrations with `0x08` (counter = handle index, as in
    step 10): **Confirmed** (match 279 race-1 end; a stand-in that
    acked but never echoed left the host's next setup timing out every
    attempt, 2026-12-12). No destroy message type was seen: objects
    are abandoned and recreated for the next race (the host recreates
    its own slot object at the step back to peer state 2; the owner's
    stays index 1, step 8). Back in the lobby the clock packet and
    pings continue.

Leaving the lobby tears both sessions down with `DISCONNECT` (above); no
NetZ farewell message was seen.

Peer state (`cATVNetDSPeerStateData`, one byte, **Confirmed** values;
meaning **Likely**): 2 lobby, 3 race setup, 4 setup, 6 setup, 7 ready,
8 countdown, 9 racing, 10 finishing, 11 results counted, back to 2. 12
is **Likely** aborted/disconnected: seen only when a load gather times
out (both real peers step 8 -> 12 and return to the main menu with
`network connection lost` - three-station combined tests, lobbies 36-38,
2026-12-13). 0, 1 and 5 have not been seen on the wire. The host steps
first each time by a few tens of milliseconds.

### What a stand-in station must do

For the server to stand in as a real third station (not just a lobby
listing), it must, per real station:

- hold a real PID whose station URL (from `Register`/`RequestURLs`, in
  tunnel mode a tunnel port) reaches it, and answer `0x51` probes with the
  response form;
- run both PRUDP sessions (answer the peer's initiated session; initiate
  its own back after its `0x14`), with reliable resend, fragmentation,
  1 s pings and the 2 s clock packet (adopting the session clock the host
  sends; the flags are the call role, `0x043C` SyncRequest and `0x083C`
  SyncResponse, the method ID comes from the class (11/12/13), and the
  target's mid byte stays `(station - 1) << 8` - live-verified, a
  hardcoded mid-0 handle made a real guest drop every clock packet);
- play the joiner's part: `0x14` announce, answer `0x01` with `0x0d` and
  `0x08`s, kind-`0x00` events to the host's twenty-one class-5 objects
  (exact contents **Likely** copied from a captured join; each event's
  `0x0b` RESPONSE carries the block granted to this station, while the
  dataset-1 `0x02` UPDATE is a broadcast that can name another
  station's block - vote only on the responses), create its
  classes 19, 22, 25, 26, 28 and send their datasets, and answer the
  host's equivalent creates;
- at race setup, first refresh its player data at peer state 3; then,
  once the host has finalized its slot (the long car create and the
  host's slot broadcast) and peer state 4 has been echoed, send the
  owner's bundle of step 8 in its own handles, with fresh handle
  indices each race in the lobby. At peer state 8, after the owner bundle,
  it also sends its car-state placed event (kind `0x67`, state 3) for its
  slot: a real guest processes this session's queued messages in bursts
  flushed at load, so the placement must queue after our car/gamemode
  creates — before them it aborts 8 -> 12 at load (lobby 7), and with none
  at all the guest stalls at 7 (lobbies 36-38). Echoing the host's handles back
  loops the host's setup until its timeout. At race end echo each
  host slot update twice with the local byte clear (step 12) as well
  as acking the migrations: without the echoes the next race's setup
  times out every attempt. Second and third races in a stand-in's
  lobby verified with the game (2026-12-12).
- when it leaves its last lobby, drop its peer sessions (the ports
  stay open answering probes), so the next lobby starts a fresh
  handshake; keeping the old state made a returning stand-in believe
  a session was live and stay silent in the new lobby (2026-12-12).
- mirror each peer's vehicle data: capture its class-25 dataset 2
  and create-blob vehicle segment verbatim and send those as its
  own, so a stand-in always carries the host's car, and resend
  dataset 2 when the peer's vehicle data changes — except inside
  the start window (peer state 7 or later, the last seconds
  before racing), where car changes are blocked and the
  stand-in's car stays frozen for the match (2026-12-12);
- at peer state 9 (race loaded), in the default mode, quit the *race*,
  not the room (with `SPLITSECPC_STANDIN_AI=1` it stays in the race and
  follows the host's car, see below):
  park its car under the track, step its peer state back to 2
  (lobby), delete its car and game-mode objects (`0x04`, its own
  and the host's copies for the slot), and stay connected with
  its slot object kept. Disconnecting alone leaves the host's
  human slot car frozen on the grid as an obstacle (seen
  2026-12-12), deleting the objects does not move the rendered
  mesh either, and far-off parked position updates were ignored
  or rejected by the game, so from the owner bundle onward (and
  in a burst at peer state 9, before the delete) the stand-in
  sends car updates on its own car handle with node 0 and a
  moderate drop (y −300 m relative to that node) — whether the
  game accepts that drop for a human slot is being verified
  live. A `DISCONNECT` at load (tried until 2026-12-12) read to
  the host as leaving the room entirely: it purged the
  stand-in's lobby row ("… HAS LEFT THE ROOM" — the same room
  wording a late real joiner's "… JOINED THE ROOM" uses), the
  lobby dropped below the countdown count after the race, and
  no rematch could form; a real guest (ThinkPad, live
  2026-12-12) kept its row through quit-race-to-lobby on both
  sides. Staying connected keeps the match-279 lifecycle: the
  host steps the session 10 -> 11 -> 2 at race end (the
  stand-in echoes its slot updates as before) and a rematch
  runs setup on the live session — the owner's bundle re-send
  on the host's peer-state-6 create retries (see
  `maybe_send_own_setup`) guards the gather there. With
  `SPLITSECPC_STANDIN_AI=1` (off by default) the
  stand-in instead publishes the per-race picked AI driver's own car
  under its static pool surname. The pick is recomputed from the
  room's seed and difficulty (preferring the room host's session,
  otherwise whichever peer has them) and the latest captured car
  model of **every** peer - not only the host's - so any
  participant's car change re-rolls it, and the new class-25 dataset
  2 is sent to every established peer session, frozen at peer state
  7. The predicted driver's surname is logged only. Handing the slot
  itself to the host's AI was tried by clearing the slot's human byte
  (`mIsHumanPlayer`, the last byte of its class-26 dataset) from the
  peer-state-3 refresh onward and again at peer state 7 - the update
  a host relays when a player quits and the slot is remapped onto an
  AI driver, `mStartedAsHuman` staying set. The host ignored the
  flips because it latches `mStartedAsHumanPlayer` when it copies the
  slot (default livery human car, parked at the grid), while a real
  guest applied the cleared byte and aborted 8 -> 12 at load in
  combined lobbies; the flips were removed on 2026-12-13 (lobbies
  3-10). Merely staying silent in the session at race load was also
  tried: the slot stayed human and parked, and the next rematch looped
  at the host's gather.
  In the default mode the stand-in quits the race at load (step 7 of
  the gather above / `start_race`). In AI mode it stays in the race
  like a real player: at peer state 9 it keeps its slot, car and
  game-mode objects and publishes its own class-29 dataset-1 car
  updates under its own car handle and clock. Its car model stays the
  picked AI driver's, frozen at peer state 7. When the track has a
  compiled recorded driving profile (`road_drive_profiles`, built from
  our road maps and replays by `splitsecpclive drive rebuild`), the
  stand-in drives its own car with the closed-loop model in
  `docs/standin-driving.md` (`src/standin_drive.rs`): the track comes
  from the host's class-24 GameSetup message (`<difficulty nibble>
  <mode> <track>`), the profile supplies per-sector geometry and
  recorded speed percentiles (by car model), and each update packs
  consistent position, velocity, yaw rate, orientation and steering.
  Without a profile (not migrated/built, unreadable, or restored
  mid-race before GameSetup) it falls back to replaying the room
  host's own car state (handle from the host's local=1 slot update)
  with the stand-in's own handle and clock, lagged 600 ms + 600 ms per
  station slot so two stand-ins trail the host at different offsets
  and holding the oldest sample until the lag elapses. Live 2026-12-17
  (ThinkPad host idle, solo host + two stand-ins): the host loaded to
  9, both stand-ins stayed (`racing in AI mode`) and sent
  host-following car updates under their own handles for the running
  race (moving-host follow also observed on PC); the recorded-profile
  path is unit-tested only (`closed_loop_drive_stays_on_the_road_and_sends_plausible_states`,
  `a_recorded_profile_drives_the_standin_without_host_following`) and
  has not been live-tested yet. The lagged replay is covered by
  `ai_car_follows_the_hosts_state_with_its_own_clock`.
  Its name is a static surname from
  the full AI pool (pool order, one per stand-in,
  `aidrivers::pool_driver_name`), published by the server
  everywhere at once - pool display name (participant lists,
  join notifications, the host's "player left" toast, cached
  at join), player data and slot - so lobby list, records and
  toast cannot desync (two server names for one stand-in,
  account vs. per-race picked, desynced exactly there; the
  literal `AI` tried in between was synced but nameless).
  Seed, difficulty and car model are captured from the host's
  join-time creates (room-state stamp at create-stream
  offset 0) only to predict the pick for the car; the
  predicted surname itself is logged, not published - the
  published car is the picked driver's, under the stand-in's
  static surname.
  Its published vehicle data is the picked driver's own car
  (the captured host stream with the model token swapped; all
  table models are 11 chars), recomputed whenever a car
  change re-rolls the pick, so host mirroring cannot override
  the AI selection in this mode. Its racing number byte is
  always 99 - not 255, which plates as 55 (mod 100) on the
  car and reads as -1 in signed fields;
- accept migrated AI updaters (`0x08` answers, counter = the created
  object's handle index) — sending parked updates for them is
  acceptable to the other games (**Likely**, not yet tried).

### Seat-warmer host station

The server can also run a fake **host** station (`FakeStation::new_seat_warmer`)
to pre-host a public lobby with a map it chooses. It answers as station 1
(`0x00C00001`) and the real guest as station 2 (`0x00C00002`): on the guest's
`0x14` announce it answers `0x15`; on its `0x00` join request it opens its own
PRUDP session back; after its CONNECT is acknowledged it sends the ver-01
mapping, class-0 subtype-3/1 registrations in the captured layouts, its
Station and Session objects, the 21 IDGenerators, the singletons including
GameSetup (class 24) and RoomState (class 27), and finally its own player
objects once the guest's slot create arrives.

The captured layouts it reproduces (capture 064849, and checked by a unit
test):

- **class-0 subtype-3** (137 bytes for a 44-char URL): `10 <counter> 03 00 00
  00 <handle 0x00020001> c0 00 <master 0x00C00001> 02`, then two u32s equal
  to `total_len - 28` and `total_len - 32`, then `01 00 <u16 url_len> <url
  NUL> <60-byte fixed tail>`. The URL is the host's view of the joiner's
  tunnel URL (`announce_url + ";sid=1"`), one URL, not the joiner's three
  announced interfaces. Subtype-1 is 28 bytes: `10 <counter> 01 00 00 00
  <handle 0x00010001> c0 00 <master 0x00C00002> 02 00 c0 00 03 00 00 00 00`.
- **Station** (class 3, dataset 1): `01 <u16 url_len> <url NUL> <55-byte
  tail>` with one URL; tail bytes 48..51 are the station IPv4 address stored
  little-endian (`03 03 a8 c0` = 192.168.3.3 in the capture), patched from
  the announce URL. The bundles stay unfragmented and under ~1 KiB: Station
  alone, then the filled Session (class 4: length-prefixed
  `BlockPlayersFromJoining=0|...|GameName=<host>|...|NumPlayers=8|` text and
  the 17-byte tail) with the first 15 IDGenerators, then the remaining 6
  IDGenerators plus the 6 singleton creates.
- **GameSetup** (class 24): three stream bytes `[difficulty << 4, mode,
  track]`; the low bit seen in some captures is 0 in this host's capture.
- **RoomState** (class 27): 97-byte create stream with the lobby stamp at 0,
  `0xDEADBEEF` at 72, counter byte 1 at 88 and the stamp repeated at 89..92.
- **Kind-0 answers**: for each unique guest IDGenerator request one class-5
  UPDATE dataset 1 (`[b0, b1, 0, 0, FE FF 3F 00]`, the captured grant table)
  and one `0x0b` reply, byte-identical to the host capture. Retransmitted
  requests for a target already answered are ignored (bitmask in the fake's
  peer state); answers are flushed as one bundle per inbound bundle. A
  reliable sequence older than `reliable_in_next` is ACKed but never
  re-delivered (the old resync code pulled `reliable_in_next` backwards and
  replayed bundles forever), and sequences ahead of `reliable_in_next` wait
  in `ahead` until the missing one is retransmitted (no skipping ahead; see
  reliable order above).
- **Host player objects** (sent only after the guest's own objects, as in the
  capture): classes 19 and 22 carry elapsed/stamp fields (37-byte and
  13-byte streams), class 25 is 35-byte host player data + byte 1 + the
  36-byte captured vehicle segment, class 26 is the 35-byte slot with zero
  game-mode/car handles and the host's class-28/class-25 handles, class 28
  is `[2]`. All are block-0 handles.

After the guest has sent its slot and stayed `grace` (default 4 s), the
server sends it a PRUDP DISCONNECT from the fake host and removes the lobby
with a `NOTIFY_GONE` notification (`kind 109000`, `[1, 0]` observed live), so
the guest game creates its own lobby/host as when a real host leaves. The
former host's station is retired completely rather than reused in the guest's
next lobby (the guest game still has that PID cached and does not probe a new
station URL for it, so behind a relay that stand-in's tunnel port never learns
the guest's address; every other stand-in would still sync). The server then
waits up to 20 s for the guest's own lobby: when the guest registers a public
lobby it skips the 12 s `standin_delay` for that lobby, so once the guest
joins the new lobby two fresh AI stand-ins are added at once (three
participants) and the server spaces their `NAT` 2 probe requests 400 ms apart
so both are probed. They leave as real players join, with none once three
real players are in. If the guest registers a non-public lobby or no public
lobby appears within the wait, a fresh pre-hosted lobby for that mode may be
armed again, but only when no real public lobby of that mode is open. With
`SPLITSECPC_SEAT_WARMER` on the server runs one seat warmer per game mode by
default (`race`, `elimination`, `survival`; `SPLITSECPC_SEAT_WARMER_MODE`
restricts it to one), arms missing seat-warmer lobbies only when no real
public lobby of that mode is open (retrying a failed creation after 5 s), and
with no fixed `SPLITSECPC_SEAT_WARMER_TRACK` picks the track of its mode
with the fewest folded non-skipped `road_matches` (so tracks with no built
`road_maps` row or little data come first), preferring one no other active
seat warmer hosts (race/elimination 0-10, survival 11-14), and re-checks an
idle pre-hosted lobby every 5 s, retiring and re-arming it on another track
when that track needs road-map data more (never a lobby with a real guest);
a fixed track overrides the choice when valid for the mode. Changing a real
player's car in the lobby
needs no stand-in name or player-setup update: the name stays the static
published pool name, the slot and handles stay, and the stand-in resends only
its class-25 dataset 2 (the followed host car, or the re-picked AI driver's
car with `SPLITSECPC_STANDIN_AI=1`), frozen at peer state 7.

**Verified live against the retail game** (ThinkPad guest, local server,
2026-12-16/17): the guest joined, requested all 21 IDGenerators, created its
own objects and slot, synced in ~0.2 s, stayed through the 4 s grace; the
seat-warmer retired and the guest created its own public lobby ~8 s later,
which then got the normal delayed stand-in top-up and auto-started a match.
Watch: the retail guest needed a freshly launched game in these tests (a
long-running ThinkPad instance processed the same bursts in 35 s/20 s jumps
and left the quickmatch lobby); this is a game-side stall, not a host wire
change. The conversion/rejoin no-delay top-up, multi-mode and track
preference are unit-tested; the profile has only been live-tested with one
real guest before this flow, and the second-guest `ERROR_SESSION_FULL` path
is unit-tested.

The AI pool's surnames are reserved account names (`accounts::valid_name`:
all 92 in `data/ai-drivers.tsv`, plus `AI` and `Stand-in`/`Stand-in N`;
the game's own registration, the website's game accounts and the
`account` command refuse them for new accounts). That keeps the name a
signal: a real player can never look like an AI car or a stand-in, so in
a replay or in a full lobby every pool-named car is a stand-in.

Now **confirmed** from a lobby with real third and fourth stations (TP
hosting, two VM guests, 2026-12-14; capture window 125623-157750):

- Station numbers are the host's join-order slots, `0x00C0000N`, and the
  ver-01 mapping names the joiner's own (A) plus the sender's (B). After
  A and B the mapping lists the room's other stations: `u16 count`, then
  per station `u32 handle`, `u32 URL count` and each URL as `u16 length`
  (including the NUL) plus text. The four-station join (125649) carries
  two entries (stations 2 and 3, three and two URLs). A stand-in must
  read the list, not a single "third station": with two real guests the
  second guest is only in the list.
- The clock packet's Flags are the RMC call role, not a station bit:
  `0x043C` SyncRequest, `0x083C` SyncResponse, from every station
  (stations 2, 3 and 4 all asked with `0x043C`; the host answered with
  `0x083C`). The method ID (11/12/13) is fixed by the class.
- Object-ID blocks are granted, not derived from the station number:
  the host's 21 IDGenerator (class 5) objects answer each joiner's
  kind-0 events with a dataset-1 UPDATE `0x02` (`m_oMasterRange`:
  `start u32`, `size 0x3FFFFE`) and a method RESPONSE `0x0b` (15 bytes,
  new `start` at offset 11, `[b0, b1, 0, 0]`), and `start >> 8` is the
  0x100 slice the station owns for all its classes. In that capture
  station 3 held block 1 while station 4 held block 3; `(station - 1)`
  would have said 2 and 3. The per-class answers differ in their low
  bytes. The UPDATE is broadcast to every peer and names **every**
  station's allocation; the RESPONSE is delivered only to the station
  whose kind-0 event it answers. Live 2026-12-17: two stand-ins in a
  solo host's lobby requested in the same host tick, both received the
  other's block-1 UPDATE before their own answer, so counting UPDATEs
  froze both at block 1 and the host's gather looped 4 -> 2 every 5 s.
  The grant for a station is the majority of the method RESPONSEs to its
  own kind-0 events; freeze it once eight agree so handles already sent
  never move, and send the station's objects once all 21 responses are
  in. Do not override it with the station number or with UPDATE
  broadcasts. Under that rule the solo host's station 2 got block 1 and
  station 3 block 2, and the gather ran 0 -> 3 -> 4 -> 6 -> 7 -> 8 -> 9
  to the grid both in the default mode and with `SPLITSECPC_STANDIN_AI=1`
  (ThinkPad host, live 2026-12-17). Live 2026-12-16, a station-3 stand-in
  in a 2-real + 1-stand-in lobby got 15 block-2 and 6 block-3 answers;
  block 2 was the host's allocation, and the station-number override made
  the guest abort 8 -> 12 at load. Keep the clock target's mid byte at
  `(station - 1)`, which is what a real guest accepted live.
- Sessions: the joiner SYNs the host, the host CONNECTs back and opens
  its own session, sends the mapping and T05 introductions plus the
  existing stations' URLs, and each existing guest then opens its
  session to the newcomer. The stand-in's 4 s wait toward non-host
  peers covers that order.

The whole 2-real + 1-stand-in flow ran end to end with the game on
2026-12-14 (VM host, VM guest, lobby 138): the server added the stand-in
once the second real player joined, the stand-in read the host's mapping
(station 3, block from the IDGenerator answers), was listed in the
lobby and gathered through the host's peer states 3 -> 4 -> 6 -> 7 -> 8
-> 9 with its owner bundle accepted, the elimination race (track 8)
started with the two real games racing while the stand-in left the race
at load by design, the results returned to the lobby, a second race
started, and the stand-in was removed again when one real player left.
It ran again on 2026-12-16 (ThinkPad host, VM1 guest, public race) once
the stand-in's block was the response majority (block 2 for station 3)
instead of the station number. Live 2026-12-17, a solo ThinkPad host with
two peer stand-ins (host-idle race) gathered and loaded with blocks 1 and
2 under the response rule; in the default mode both stand-ins quit the
race at load as before, and with `SPLITSECPC_STANDIN_AI=1` both logged
`racing in AI mode`, stayed at peer state 9, followed the host's own car
updates and sent their own car updates for the running race.

**Blocks are per class** (2026-12-22, retail host, two stand-ins), which replaces the
single majority block above for objects whose class the host holds nothing of. The
IDGenerator's handle index is the class it serves, and the RESPONSE holds the granted range
start at offset 7 (offset 11 is the generator's new start). The host already held block 0 of
classes 3, 5, 19, 22, 25, 26 and 28, so the first joiner got block 1 of those, but block 0 of
the others, cars (29) and game modes (33) included; the second got 2 and 1. The host then
took block 2 for its own car (`0x07400201`) and game mode (`0x08400201`). A stand-in using
the majority block for them created the host's own handles, which is also what put one
stand-in on the results screen; numbered correctly, neither is listed. The stand-in now numbers each class from its own grant.

Still not known (needs the library code): how AI updaters split across
three or more stations (rotation `0x879190`). A stand-in only has to
accept the migrations the host sends it (`0x08` answers, counter = the
created object's handle index) whatever their number. The countdown
condition itself is decompiled: see `game-internals.md` ("Countdown and
slot management"). A solo host with two stand-ins ran to the grid on
2026-12-14 as well; `game-internals.md` ("A public lobby from the first
join to race start") lists the block and pairing rules that run needed
and the unknowns that remain.

### Virtual Stand-in friend (private lobby invite)

**Live-tested with the retail game (2026-12-17).** With
`SPLITSECPC_STANDIN_INVITES=1` (plus `SPLITSECPC_STANDIN_PEER=1` and a race
tunnel) the server adds one virtual entry to `GetDetailedList` (`0x14/10`,
relationship type 1, not pending type 2): PID `0x00FFFFFE`, name `Stand-in`,
status `Online`. It is not an account or station, and is not added to
`stations`/`names`; `GetPID("Stand-in")` (`0x0a/4`) resolves to it and
`GetStatus` (`0x19/18`) answers `Online`. Fake stations (pool stand-ins and
seat warmers) are excluded from `GetDetailedList` for both relationship types
and `AcceptFriendship` (`0x14/3`) refuses them, so only real signed-in
players and the virtual entry appear in friends lists. Because they are not
friends, selecting a stand-in in the lobby player list offers "Add to
Friends" (`0x14/1`) instead of Remove Friend: `GetPID(<published stand-in
name>)` resolves ARMSTRONG/SMITH/etc. to that stand-in's station PID (its
account name is `Stand-in N`), and `AddFriend`/`RemoveFriend` on that PID
ejects that exact stand-in if (and only if) the caller hosts the private
lobby containing it; non-hosts and public lobbies change nothing, no block
or friendship is stored, and the virtual friend stays listed. Inviting the
virtual entry with `InviteParticipants` (`0x15/5`) has the server act as its
accepting client: only for a private `ATVGameSession` lobby with room and one
free or newly allocated pooled stand-in, it appends that stand-in (the normal
pool account/AI surname, e.g. `ARMSTRONG`) and sends the same `NOTIFY_JOIN`
notification and probe flow public top-ups use, returning success; public
lobbies and refusals answer false. Each invite adds one stand-in; the game
then syncs with the stand-in station over the race tunnel as with any pooled
stand-in. Removing the entry with `0x14/7` (ClearRelationship) leaves the virtual entry
listed (nothing is written to `blocks` or `server_state`, and the reply stays
the game's error) and, only when the private lobby's host does it, ejects
that lobby's most recently added stand-in (one per removal; a guest's removal
changes no lobby); inviting it again afterwards works without re-adding it. The game's add-friend-by-nickname flow on `Stand-in` sends
`GetPID` + `GetStatus`, then `0x14/1` and an invitation, which also works
while it is already listed. Settings/flags are not saved; restart restores
the pool and stand-in lanes, and private-lobby stand-ins are then treated as
added by their lobby owner. `SPLITSECPC_STANDIN_INVITES=1` with
`SPLITSECPC_STANDIN_AI` off still uses the default non-AI stand-in race
behaviour (park and quit the race at load). Live run: friends list showed
only `Stand-in` while an invited `ARMSTRONG` was in the private lobby; the
host started and raced on Downtown A with it; Remove Friend ejected it from
the lobby while `Stand-in` stayed listed; another invite added a stand-in
again. A 20-char test display name `ARMSTRONG (Stand-in)` rendered as
`ARMSTRONG (Stand` (16 chars) in both the lobby row and the race HUD.

## Watching in the race tunnel

The race tunnel forwards race data as it is. Because it is not encrypted,
`src/raceprotocol.rs` also reads it, drops nothing, and counts:

- power plays, wrecks and takedowns, once each however often they are sent
  (`splitsecpc_race_events_total`);
- anomalies, also logged (`splitsecpc_race_anomalies_total`): a datagram that is
  not PRUDP packets with good checksums, a bundle that overruns, an event whose
  body length does not match, a car number above 7, or a steering byte that is
  not one of the 15 levels.

The eight captures this was written from, replayed through it, raise no
anomaly. It has not run against a live game.

Counts include AI cars and are only what the games claim. They are not kept per
player: which car number is a person's has only been seen on the host.

Anything dropped later should first have stayed quiet for many real races. Not
checked yet: whether a sender claims another's car, and how often power plays
can happen. Datagrams of 24 bytes starting `51 51` are also sent through the
tunnel and are not decoded.

## Capturing

Record UDP to and from the server with a tool such as `pktmon`, and a video of
the game beside it. Change one input at a time. Captures hold sign-in traffic,
player names and addresses: keep them out of the repository and do not share
them.
