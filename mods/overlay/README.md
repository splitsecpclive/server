# In-game overlay

`overlay.dll` draws a projection over the screen and three panels into Split/Second itself:

- **Top left: the race.** Lap (laps completed + 1, of the lap count at
  `cLaps+0x8C`; both match the game's own HUD), race time, a bar with
  every car's progress along the lap, and the live standings with each car's
  gap to the leader (metres, or laps).
- **Whole screen: the projection.** The road from the website's Downtown
  model (cyan edges: where cars drive, which is the real road), the game's AI
  line through the drivable sections (thin white; the game's own node width is
  the AI's corridor, not the road's edge), your trail (orange where the game
  flags a drift), every car's bounding box as a wireframe (front edges green)
  with the driver's name, drawn in the game camera's own projection (its
  position, axes and field of view), so they sit on the real road and cars if
  the projection is exact.
- **Bottom left: a top-down map** centred on you, turned so the camera's
  heading is up: the road and the AI line as above, your trail, the game camera (cyan), other cars
  (grey AI, pink humans) with names, and you as your car's box seen from
  above (white, orange while drifting, the nose edge green).
- **Right: a speedometer.** km/h, a DRIFT badge, 10 s of speed, and
  throttle, brake, steering and signed slip angle.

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

Keys, while the game has focus: **F8** shows or hides everything; **F9**
zooms the map (60, 150, 300, 600, 1200 m across); **F10** turns the full-screen
projection off and on; **F11** switches how the camera's two angles are read
as the field of view (shown in the map's corner), to find the reading where
the projection lines up. It logs to `build\x86\overlay.log`.

Settings, in `build\x86\overlay.ini` (read every 30 frames):

```
[overlay]
lead=0.033        seconds to move cars along their velocity (they trail the picture)
width_scale=0.5   each road edge is the node width times this from the centre
```

Creating `build\x86\capture.request` makes the overlay save the next finished
frame (with the overlay) to `build\x86\capture.bmp`, which works while the
game is in exclusive fullscreen.

The text uses the game's own HUD font, PositecBold-Italic, read from a
Scaleform font library (`make_data.py --gfx`; by default the Hungarian
translation's copy in `D:/Git/WentTheFox/SplitSecondMagyaritas/res`, the
originals being in `data/resident.ark`).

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
