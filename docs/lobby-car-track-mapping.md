# Lobby cars and tracks

What the games put in their lobby traffic, and how to check it. This is for the
server's packet validation and for anything that later wants to show a lobby's
mode, map or cars. It was worked out from two vanilla games whose direct
game-to-game UDP 9103 traffic was blocked, so everything went through this
server's race tunnel, and from the PC game files.

Each statement is marked:

- **Confirmed**: seen in the game's traffic, or in a deliberate test.
- **Likely**: fits the data, but has had no test that could disprove it.
- **Guess**: an idea to test.

Numbers are little-endian. Offsets count bytes from 0.

## Where the values live

The secure server's `Gathering` tail only carries what the host chose when the
lobby was created. Changing the event in the lobby ("change event") does **not**
send an `UpdateGathering` call; the new mode and track travel between the games
over the race tunnel. The same is true of a player's car.

So there are two sources:

| Source | What it has | When it changes |
|---|---|---|
| `RegisterGathering`/`UpdateGathering` tail | public/private, mode chosen at creation | only when the host creates or updates the gathering |
| Race-tunnel messages | current mode, track, car model | whenever the host changes the event or a player changes car |

The tunnel is only complete when both games are forced through it. If direct
UDP 9103 is allowed, some lobby updates go directly between the games and never
reach the server. For validation runs, block UDP 9103 on both machines.

Set `SPLITSECPC_CAPTURE_RACE=<path>` on the server to append every datagram the
race tunnel sees, as `<sender> <length> <hex>`. It is a debugging aid and holds
player traffic, so keep the file private. Without it, `SPLITSECPC_LOG=debug`
logs the same traffic as packets.

## Gathering tail

**Confirmed.** For `ATVGameSession`, the ten trailing u32 in the gathering body
are:

| Index | Meaning | Values seen |
|---:|---|---|
| 0 | visibility | `1` public, `2` private |
| 1 | mode | `0` Race, `3` Elimination, `7` Survival |
| 2-5 | unknown | `0` in every capture |
| 6 | unknown | `1` in every capture |
| 7-8 | unknown | `0` in every capture |
| 9 | unknown | `0` or `0xDEADBEEF` (3735928559) |

The mode numbers `0` and `7` were confirmed with public and private Race and
Survival lobbies. `3` for Elimination comes from the secure server's event
number; the race-tunnel mode byte for Elimination has not been captured.

The tail has ten u32 for a game lobby. Keep the existing tolerance for other
gathering types, but for `ATVGameSession` a tail shorter than 8 bytes cannot be
classified.

## Mode and track message

**Confirmed** in the race tunnel. It is a nine-byte message inside the normal
race-protocol bundle:

```
02 05 00 00 06 01 <b6> <mode> <track>
                 ^^
                 also seen as 01, 20 and 21
```

| Offset | Size | Field |
|---:|---:|---|
| 0 | 1 | `0x02` |
| 1 | 1 | `0x05` |
| 2-3 | 2 | `0x0000` |
| 4 | 1 | `0x06` |
| 5 | 1 | `0x01` |
| 6 | 1 | `0x00`, `0x01`, `0x20` or `0x21` |
| 7 | 1 | mode |
| 8 | 1 | track |

The last two bytes are the useful ones; byte 6 changes with when the host sent
the message and says nothing about the race. All four values are in our own
recordings: `00` in the older captures, `01` in matches 82 and 86, `20`/`21` in
match 30. Earlier code accepted only `20`/`21`, which is why most stored matches
had no track.

The host sends this message when it changes the event in the lobby **and when a
player joins**, so a race that goes through the tunnel always carries it; no
separate lobby record is needed. The secure server sees nothing.

## Track IDs

The `track` byte in the message above, mapped to the name the lobby shows. The
names are from the race/survival track select screens; the internal level and
subtrack names are from `data/.../3222.dat` in the PC game.

### Race and Elimination

| ID | Lobby name | Internal level | SubTrack | Confidence |
|---:|---|---|---|---|
| 0 | Airport Terminal | `airport_test_03` | A | Confirmed with the game |
| 1 | Dry Docks | `docks` | A | Likely (internal name Freight Harbour) |
| 2 | Ferry Wharf | `docks` | B | Likely (internal name Ferry Quay) |
| 3 | Port Bridge | `docks` | C | Likely (internal name Shipyards) |
| 4 | Downtown Central | `downtown` | A | Confirmed with the game |
| 5 | Expressway | `downtown` | B | Confirmed with the game |
| 6 | Construction Site | `downtown` | C | Confirmed with the game |
| 7 | Power Plant | `powerplant` | A | Confirmed with the game |
| 8 | Storm Drain | `powerplant` | B | Confirmed with the game |
| 9 | Canyon | `graveyard` | A | Likely (internal name Desert Canyon) |
| 10 | Airplane Graveyard | `graveyard` | B | Likely (internal name Aircraft Boneyard) |

### Survival

| ID | Lobby name | Internal level | SubTrack | Confidence |
|---:|---|---|---|---|
| 11 | Downtown Circuit | `nem_downtown` | A | Likely |
| 12 | Storm Drain Speedway | `nem_storm` | A | Likely |
| 13 | Warehouse Strip | `nem_warehouse` | A | Likely |
| 14 | Desert Run | `nem_graveyard` | A | Likely |

Survival uses the same `mode = 7` byte for all four tracks. Race and Elimination
use the same eleven tracks; only the mode byte differs.

## Car model message

**Confirmed.** A player's car model travels as a plain, null-terminated ASCII
string in a player-data message. Examples seen in the tunnel:

```
Musclecar_01
Supercar_04
Truck_03
Unique_02
```

The message is not the nine-byte setup message above. The string can be found
inside the bundle payloads; a simple parser is enough for validation:

1. Split the datagram into PRUDP packets and bundles as `raceprotocol.rs` does.
2. For each message, search for a printable run matching
   `(Musclecar|Supercar|Truck|Unique)_[0-9A-Za-z_]+`.
3. The first match is the car model. A suffix after the NUL (for example
   `_04`, `_07`, `01`) is part of the variant/colour data and does not change
   the car name.

The model string is the same value the game uses for the car's `ModelFile` and
`AudioFile`; the display name is a localization lookup.

## Cars

The car IDs below are the strings in the player-data message. `CarSelectOrder`
is from the game's car XML; `-1` is a special/unlockable car that has no normal
select order.

### Base game

| Order | ID | Name | Region |
|---:|---|---|---|
| 1 | `Musclecar_01` | Ryback Brawler | US |
| 2 | `Supercar_04` | Cobretti 455 GT | Euro |
| 3 | `Truck_03` | Ryback Tornado | US |
| 4 | `Musclecar_03` | Cobretti Iridium | Euro |
| 5 | `Supercar_03` | Hanzo Indus V8R | Jap |
| 6 | `Musclecar_04` | Ryback Mohawk | US |
| 7 | `Truck_04` | Ryback Bandit | US |
| 8 | `Supercar_06` | Cobretti GT RS | Euro |
| 9 | `Musclecar_02` | Cobretti Nero GT400 | Euro |
| 10 | `Supercar_02` | Cobretti Vortex | Euro |
| 11 | `Musclecar_08` | Hanzo GT | Jap |
| 12 | `Supercar_09` | Hanzo Bayonet R | Jap |
| 13 | `Musclecar_05` | Cobretti GT500 | Euro |
| 14 | `Unique_02` | Elite S510 | |
| 15 | `Truck_02` | Ryback Thunder | US |
| 16 | `Musclecar_07` | Ryback Coyote | US |
| 17 | `Supercar_07` | Cobretti Slipstream | Euro |
| 18 | `Unique_01` | Elite 440 Special | |
| 19 | `Musclecar_10` | Cobretti Cascade | Euro |
| 20 | `Supercar_05` | Cobretti 530 GTS | Euro |
| 21 | `Musclecar_06` | Cobretti Pursuit | Euro |
| 22 | `Unique_03` | Elite Goliath | |
| 23 | `Supercar_01` | Ryback Cyclone RS | US |
| 24 | `Truck_01` | Ryback Titan | US |
| 25 | `Supercar_08` | Hanzo FX350 | Jap |
| 26 | `Musclecar_09` | Ryback Firestorm | US |
| 27 | `Unique_04` | Elite GT12 | |

The Hanzo base group also includes **Hanzo GT** (`Musclecar_08`); it sits
between Hanzo Bayonet R and Cobretti GT500 in `CarSelectOrder`. It was easy to
miss in a manual pass because it does not use a `Supercar_*` ID.

### Special cars

`CarSelectOrder = -1`. BBX = Best Buy, FSX = Future Shop, XDX = Disney XD.

| ID | Name |
|---|---|
| `Musclecar_11` | Cobretti Iridium BBX |
| `Musclecar_12` | Ryback Brawler GSX |
| `Musclecar_13` | Ryback Mohawk XDX |
| `Musclecar_14` | Ryback Coyote AMX |
| `Musclecar_15` | Ryback Mohawk FSX |
| `Musclecar_16` | Ryback Mohawk XL |
| `Supercar_10` | Cobretti 455 GT BBX |
| `Supercar_11` | Cobretti Slipstream FSX |
| `Supercar_12` | Cobretti Vortex GX |
| `Supercar_13` | Hanzo Indus GSX |
| `Supercar_14` | Hanzo Bayonet MX |
| `Supercar_15` | Hanzo FX350 CX |
| `Supercar_16` | Cobretti Slipstream XL |
| `Truck_05` | Ryback Tornado BBX |
| `Truck_06` | Ryback Titan WMX |
| `Truck_07` | Ryback Bandit FSX |
| `Truck_08` | Ryback Bandit XL |

The XML also has unused placeholders (`Unique_05`…`Unique_20`,
`Placeholder_01`…`Placeholder_15`) and internal cars (`Musclecar_Ghost`,
`Musclecar_Drone`, `Truck_Demolition`). They have no normal lobby name.

## Where the mapping comes from

The PC game's `data/resident.ark` was extracted with:

```powershell
Split_Second_ARK_Tool.exe -e "resident.ark" "<output>"
```

The extracted members have numeric names. The useful ones for this page are:

| File | Contents |
|---|---|
| `1815.dat` | `<Car>` XML: ID, model/physics/audio files, region, stats, `CarSelectOrder` |
| `3583.txt` | localization key list |
| `2751.txt` | English localization values, same order as the keys |
| `3222.dat` | track list: `docks A`, `downtown B`, game modes and their tracks |
| `4683.dat` | initial cars, credit unlocks, Elite unlocks, DLC |

The display name is the value of the key `text_<lowercase id>`, for example:

```
text_musclecar_01 = RYBACK BRAWLER
text_supercar_04  = COBRETTI 455 GT
text_truck_03     = RYBACK TORNADO
text_unique_02    = ELITE S510
```

The XML `Car ID` and the key are case-insensitive; the display names are
uppercase in the English localization.

## Validation checklist

For a new lobby or an update:

1. Require the gathering tail to have at least 8 bytes for `ATVGameSession`.
2. Read `visibility = attribute[0]`; accept `1` or `2`.
3. Read `mode = attribute[1]`; accept `0`, `3` or `7`. Do not count an unknown
   mode in the per-mode statistics.
4. If the full tail is present, require ten u32. Bytes beyond the tenth are not
   part of the game lobby.
5. For live mode/track, parse race-tunnel bundles for the nine-byte
   `02 05 00 00 06 01 20/21 <mode> <track>` message. Validate `mode` against
   `{0, 3, 7}` and `track` against `0..14`.
6. For a car, extract the first printable
   `(Musclecar|Supercar|Truck|Unique)_[0-9A-Za-z_]+` from the player-data
   message and look it up above. Unknown IDs are placeholders or a future car;
   keep them as unknown rather than rejecting the packet.
7. The tunnel data is peer-to-peer and client-controlled. It is useful for a
   lobby display and for detecting a mismatch, but it is not an authority: a
   modified game can send anything. Do not use it for access control or
   rewards.

## See also

- `docs/race-protocol.md`: PRUDP framing, bundles and message layout.
- `src/raceprotocol.rs`: the existing bundle splitter.
- `src/matchmaking.rs`: gathering parsing and `mode_players`.
- `protocol/src/describe.rs`: lobby tail logging.
