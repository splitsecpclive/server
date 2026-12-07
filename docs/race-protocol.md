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

## Message bundles

**Confirmed** for payloads whose fifth byte is `0x0f`. Car updates and power
plays travel in these.

| Bytes | Field |
|---|---|
| 4 | size: the payload length minus 5 |
| 1 | `0x0f` |
| 4 + n | a message length, then the message; repeated |
| 4 | `0`, ending the list |
| 1 | unknown |

Car updates are sent unreliably (PRUDP flags `0x08`), power plays and other
one-off messages reliably (`0x0e`).

Some unreliable payloads have `0x0a` as their fifth byte (30 and 42 bytes long)
and are not decoded.

## Car update (29 bytes, type `0x02`)

**Likely.** Each machine sends four cars, its player's and three AI cars, about
every 233 ms.

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | `0x02` |
| 1 | 4 | object ID of the car |
| 5 | 1 | `0x01` in car updates; unknown |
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
| 1 | 16 | partly constant, not decoded |
| 17 | 1 | kind of event |
| 18 | 2 | body length: the message length minus 20 |
| 20 | n | body |

Kinds seen: `0x64` power play, `0x67` car state, `0x68` takedown and `0x6f`
race progress, below, and the undecoded `0x00` and `0x69`.

### Car state (kind `0x67`, 32 bytes)

| Offset | Size | Field | Status |
|---|---|---|---|
| 20 | 4 | car, 0–7 | Confirmed |
| 24 | 4 | state | |
| 28 | 4 | millisecond timestamp | Likely |

| State | Meaning | Status |
|---|---|---|
| 1 | wrecked | Confirmed: four filmed wrecks |
| 2, then 3 | back on the track, about 3.4 s after the wreck | Confirmed |
| 3 alone | placed on the track at the start, every car | Likely |
| 4, 5 | sent around the end of a race | Guess |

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

The ID looks like a hash of a name, not an index. One ID, `d94c76f5` on
Downtown Central, came with 11, 12 or 15 at offset 28 (car 7 sent both 11
and 15), so that word may name which of several trigger points was used.

With two machines, each sends the power plays of the cars it owns (its player
and its AI cars): confirmed on 2026-12-07 against the server's recording of
both senders, one machine sending only even car numbers and the other only
odd ones. How cars are shared out among more players is unknown.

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
| Race 3's track (track byte not read) | `1fd321e6` (2, 3) | route change, fired by the player | the sections from links 21->367 and 99->375, 7.0 s after firing | the sections from links 99->270 and 21->309 |
| Race 3's track | `18056958` (1, 1) | shortcut, fired by the player and AI cars alike | the section from link 129->380, within 2 s, for about 4 s | the same section again |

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

**Likely.** One byte at offset 20 rising from 0 to 100, about every 5 seconds,
matching the lobby's "in progress" percentage.

## Other messages

Seen but not decoded: 22-byte type `0x02` messages naming a car object, other
kinds of event, and types `0x08`, `0x0b` and `0x10`. Joining a race also sends
player names, car model names, lobby settings as `KEY=value` text and station
addresses.

Not found yet: the power play meter, and lap and finish times. A complete race
was searched for the times on its results screen, and no server call was seen in
the 20 seconds after it.

Probably not sent at all (2026-12-07, every datagram in eight in-game captures,
74,701 sent by one machine, searched; not yet checked from the game's code):

- **AI driver names**: none appears as text, ASCII or UTF-16, while player
  names do (in the 41-byte type `0x02` message). If they are shared, it is as
  a number, in a message not decoded yet.
- **The power play meter**: every byte of the car update is accounted for, and
  the power play event's fields depend on the power play, not on who fired it
  or how full their meter was. The only frequent message is the car update, so
  a meter that changes all the time is not streamed; a rare message carrying
  it is not ruled out.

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
