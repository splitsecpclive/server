# Local game state

The relay already records every datagram, and a car update only carries a
**tile-local** position (`docs/race-protocol.md`: three half floats plus the
tile's `place` and `extra`, wrapping within a cell). The absolute position is

    world = tile_origin(place, extra) + (x, y, z)

so anything derived from packets inherits the tile chain's disagreements. This
tool reads the car state out of the game process instead: raw floats, before
they are quantised to half precision, on the same performance counter as the
logger. That is the reference to check the telemetry model against.

It is two pieces:

| Piece | Role |
|---|---|
| `../telemetry-log` | Injected DLL; writes every synchronous `WSASendTo`/`WSARecvFrom` datagram to a binary log, with a QPC timestamp and the caller's RVA. |
| `scanner/` | `memscan`, a small Rust reader (`ReadProcessMemory` + `VirtualQueryEx`) that scans a 700 MB process for float triples in about half a second. |
| `probe.py` | Tails the logger, decodes the car updates, predicts absolute positions, asks `memscan` to find them, locks the surviving address, and streams its raw floats to CSV. |
| `carstate.py` | Decodes the 23-byte car state as the game does: velocity, angular velocity, pedals, quaternion (`docs/race-protocol.md`). |
| `carmem.py` | Reads every car (local by default, `--all` for the rest) straight from the game's vehicle objects through the pointer chain in `docs/game-internals.md`. Verified in a race. |
| `viz.py` | Topmost debug window: track map with packet trails and every car's position from memory, and your speedometer from memory (speed graph, pedals, steering, state, packet speed for comparison). |
| `sentinel.py` | Watches a race (telemetry log + memory) for places where the website's track model disagrees with the game, using the game's AI track graph as the truth; logs each mismatch (xz, elevation, road outline, missing tiles) with the tile that would fix it, and writes a corrected tile for every node. |
| `find_state.py` | Two-freeze displacement locator (superseded by `carmem.py`). |

The value scans in `probe.py` and `find_state.py` never locked onto the car:
hits near the car were render/staging buffers that became unreadable within a
second, and road vertices sit within centimetres of it. `carmem.py` needs no
scan.

Reading memory needs no agent: `memscan` opens the process with
`PROCESS_VM_READ` and reads it in 4 MB chunks. It also means the samples are
timestamped by `QueryPerformanceCounter`, which is system-wide, so they compare
directly with the DLL's timestamps.

## Build

```powershell
cd scanner
cargo build --release
```

## Run

1. Start the game through the logger's injector, so the DLL is loaded:

   ```powershell
   ..\telemetry-log\build\x86\inject.exe "C:\...\SplitSecond.exe" ..\telemetry-log\build\x86\telemetry-log.dll
   ```

   The log is `telemetry-<pid>.bin` next to the DLL (`SPLITSEC_LOG` overrides
   the path).

2. Start the probe with the game's pid, the log and a track model:

   ```powershell
   python probe.py --pid 1234 `
       --log ..\telemetry-log\build\x86\telemetry-1234.bin `
       --model ..\..\..\web\resources\js\lib\tracks\downtown.ts `
       --out state.csv --dump state.dump
   ```

   `--model` accepts the generated `.ts` track or the analysis `.json`; it needs
   the `{ place, extra, tx, tz, ty }` tiles and the centreline.

3. Sign in and start a race. When the game sends its first car updates the probe
   scans for the position triple, prints each surviving candidate, and after
   three agreeing datagrams prints `locked <address> as car object <id>` and
   starts sampling at 50 Hz.

To inject into a game that is already running, use `inject_pid.exe <pid>
telemetry-log.dll`. The other tools:

```powershell
python carmem.py --pid 1234 --log ..\telemetry-log\build\x86\telemetry-1234.bin
python viz.py --pid 1234 --log ..\telemetry-log\build\x86\telemetry-1234.bin --model ...\downtown.ts
```

`carmem.py` should show state `0x1d` while driving and a speed within 1–2% of
the packet speed.

`--from-start` replays the whole log instead of starting at its end. `--race
<file>.race` checks the same tile/frame reconstruction offline against a server
replay, with no game and no scanner.

## What it finds

A 32-bit game keeps its state in the low 4 GB. A locked address printed as
`SplitSecond+0x...` is inside the executable's image (base `0x400000`, from the
log header), which is where the interesting statics live; a bare address is
heap. `--dump` writes 256 bytes around each locked address as hex, floats and
u32s, which is how the neighbouring fields (velocity, orientation, the tick)
are identified.

The CSV has one row per sample:

| Column | Meaning |
|---|---|
| `qpc`, `seconds` | the shared performance counter |
| `address`, `object` | the locked triple and the car object it matched |
| `x`, `y`, `z` | the game's own floats |
| `pred_x`, `pred_y`, `pred_z` | the same position reconstructed from the last car update |
| `pred_place`, `pred_extra`, `pred_clock` | the tile and tick that update carried |

`x - pred_x` is the quantisation plus any tile-origin disagreement, measured
while the car is moving, which is what the model needs.

## Limits

- The absolute position needs the model's tile origins and the model-to-game
  transform. Downtown's are the defaults (`1.25`, `-1477.24`, `+4.00`,
  `+313.66`); another track needs its own `--scale/--dx/--dy/--dz` and model.
- One initial scan reads every readable byte of the process (about 700 MB), so
  it is rate-limited to one every 0.4 s and stops after eight. It is only used
  to find the address; sampling afterwards is three 12-byte reads.
- Overlapped receives are not in the log (see `../telemetry-log/README.md`).
- Packet positions and velocities are in the game's unscaled world units. Do
  not multiply a local position delta by the model scale.
- Never derive motion from absolute reconstructed positions: tile changes jump
  10–40 m. Use the local `x/z` delta or the decoded velocity.
- Memory `y` is not the packet `y` (2–5 m apart); match on `x/z`.
- Never scan the tile-local frame with a wide tolerance: it returns tens of
  millions of hits. `max_hits` exists for that.
- `freeze` suspends the game for up to a second; not mid-corner at speed.
- `memscan.exe` is locked while a scanner runs; stop probe/viz before
  `cargo build`.
- Background shells report the wrapper's PID; stop a visualizer by its command
  line. `viz.py` holds a named mutex, so a stale instance blocks a new one.
- Alt-tabbing out of exclusive fullscreen crashes the game; use windowed.
- Logs and `.race` files are private and stay out of git.
- This is for local debugging. Do not run it against public online play.

## Tests

```powershell
python -m unittest test_probe
```
