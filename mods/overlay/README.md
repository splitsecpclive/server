# In-game overlay

`overlay.dll` draws a HUD into Split/Second itself, only while a race is
running. It hides in menus and while loading (the race's frame counter
stops), in the pause menu (the byte at `0xD8B104`; online the race goes on
behind it) and on the results screen (you have finished: your laps reach
the race's lap count, taken from any car with a valid one, as the local
player's own can read `0xDEADBEEF`):

- **Top left: the race.** Lap (laps completed + 1, of the lap count at
  `cLaps+0x8C`; both match the game's own HUD), race time, a bar with
  every car's progress along the lap, and the live standings with each car's
  gap to the leader (metres, or laps).
- **Bottom left: a map**, a zoomed-out chase view from behind and above your
  car (smoothed, not the game camera), with no panel behind it and faded out
  towards its sides: the reconstructed road where the game's track is open,
  the other cars (grey AI, pink players) and you as a chevron.
- **Bottom right: a rev gauge** in the style of the game's power bar:
  engine RPM as glowing radial stripes with rounded corners, cyan up to the
  red line and red from there to the rev limiter (the gauge's end), a faint
  dot where a stripe is unlit, a thin frame, notches every 1000 rpm without
  numbers, and red stripes past the end that flash at the shift point. In the middle the gear (N standing, R rolling
  backwards; the top gear's loops counted on, as the engine sound shifts)
  and the speed (km/h, or mph with F7). Before the
  start (no car's race timer running yet) the car is held: 0 in N, the
  stripes following the throttle as the engine revs; while wrecked (handling
  block `+0xF60` is 2, until the respawn) it reads 0 in N too. The game's
  power bar already shows drifts, so the gauge does not. Gear and RPM
  are the engine sound's own (`docs/game-internals.md`, "Gear and engine
  RPM").

The debug layer (F10, off by default) adds the full-screen projection (the
road, the game's AI line, every car's bounding box and name in the game
camera's own projection), the AI line, your trail and the cars' names on the map,
and steering, slip and RPM readouts.

Everything comes from the game's memory, with the addresses in
`docs/game-internals.md`.

## Build and run

Needs Visual Studio with the x86 C++ tools (`build.cmd` calls `VsDevCmd.bat`
from `D:\VS2026`; set `VSDEVCMD` to its path elsewhere), Python 3 with Pillow
and NumPy, and the website repository checked out next to this one
(`../web`, for the Downtown model; `make_data.py --model` points elsewhere).
The game, and so the DLL, is 32-bit.

1. Build the injector once: `..\telemetry-log\build.cmd` (writes
   `..\telemetry-log\build\x86\inject_pid.exe`).
2. Build the overlay: `build.cmd`, writing `build\x86\overlay.dll`,
   `eject.exe`, `overlay-font.bin` and `overlay-track.bin`.
3. Start the game, find its process id (Task Manager, or
   `tasklist /fi "imagename eq SplitSecond.exe"`), and load the overlay:

```
..\telemetry-log\build\x86\inject_pid.exe <pid> build\x86\overlay.dll
build\x86\eject.exe <pid>                   unloads it; do this before rebuilding,
                                            the game holds the DLL open
```

For local use only; do not load it in public online play.

`build.cmd` also runs `make_data.py`, which writes `overlay-font.bin` (the
game's HUD font) and `overlay-track.bin` next to the DLL: the website's whole
Downtown reconstruction in game coordinates: above all the road graph
(`downtownRoads.ts`, from the website's `scripts/derive_roads.py`), one road
node per game track node with its two edges from where cars drove there, and
the driven links between them. The tile key is the game's node index, so each
road link is drawn exactly while the game's matching link is open: a route
change shows once it is switched to, and roads side by side (a split
carriageway) stay apart. The file also carries the older single-loop model,
the branch and every solved tile, used only when there is no road graph. Without the file only the
game's AI line and the cars show.

The AI line only covers open track sections reachable from the rest: a
route change that has not been taken is hidden, and every section's opening or
closing is logged to `build\x86\overlay.log` ("track section N ... is now
OPEN").

Keys, while the game has focus: **F7** switches the speed between km/h and
mph (kept in `overlay.ini` as `units`); **F8** shows or hides the HUD; **F9**
zooms the map (60, 150, 300, 600, 1200 m of road in view; 300 by default); **F10**
turns the debug layer on and off; **F11** (debug only) switches how the
camera's two angles are read as the field of view. **Ctrl+V** pastes the
clipboard into a focused text field as typed keys, outside a race only
(the login movie takes no `WM_PASTE`; printable ASCII, at most 32 chars,
for the active layout including AltGr characters, sent as one burst of
key events in a single frame once the Ctrl+V chord is released — the
game buffers keyboard events, so the string lands instantly). On the
login screen the same keys are shown in the game's own bottom prompt
row — the prompt bar is reused, not drawn (`docs/game-internals.md`,
"The prompt bar"): `[Backspace] Delete`, `[Tab] Switch field`,
`[Ctrl+V] Paste` appear left of the game's `ESC BACK` / `Enter SELECT`.
It logs to `build\x86\overlay.log`.

Settings, in `build\x86\overlay.ini` (read every 30 frames):

```
[overlay]
lead=0.033        seconds to move cars along their velocity (they trail the picture)
width_scale=0.5   each road edge is the node width times this from the centre
```

Creating `build\x86\capture.request` makes the overlay save the next finished
frame (with the overlay) to `build\x86\capture.bmp`, which works while the
game is in exclusive fullscreen.

The text uses the game's own HUD font, PositecBold-Italic, read from the
game's memory: the DLL finds the font object the game loaded
(`docs/game-internals.md`, "Fonts"), decodes the outlines of its ASCII
glyphs and draws them into an atlas itself, on its own thread at injection
(and again at a race's start if the game had not loaded it yet). No game
file is read or shipped. Until then, `overlay-font.bin` stands in if present
(`make_data.py --gfx` draws it from a Scaleform font library; by default the
Hungarian translation's copy in `D:/Git/WentTheFox/SplitSecondMagyaritas/res`);
without either there is no text.

## How it hooks

A throwaway Direct3D 9 device gives the address of `Present` (in exclusive
fullscreen the HAL device fails with `D3DERR_DEVICELOST`; the null-reference
device works). That function is hot-patched (its `mov edi, edi` and the five
bytes of padding before it) so the game's own device calls the hook; if the
prologue is already taken, the vtable entry is replaced instead. The hook
saves the device's state in a state block, draws pre-transformed triangles to
the back buffer, and restores everything before calling the real `Present`.
Unloading restores all seven bytes and waits for calls in flight.

Tried on 2026-12-07 with the game in 2560×1440 exclusive fullscreen.
