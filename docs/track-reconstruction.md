# Track reconstruction from race replays

Status: Downtown Central rebuilt 2026-12-07 from every recorded race at once,
with each car's motion between updates (next section). The survey method
further down produced the earlier tables; its tile chain was wrong (it left
out the motion) and shrank the track by about a quarter.

## Display frame

The table and the telemetry are in the raw game frame `(x, y, z)`. A map or
overlay must draw it as `(-x, y, -z)` in 3D, or `(x_screen, y_screen) = (-x, -z)`
on a 2D canvas whose y grows downwards. Both horizontal axes are negated: that
is a 180° rotation about the vertical axis, not a mirror. Negating only one
axis mirrors the track, and that mistake has recurred in every visualisation so
far (the replay viewer, the matplotlib overlays and the local-state window).

Display only. Never apply it to the tile table, the centreline, the collision
alignment or the decoded positions; the Havok mesh, the Track nodes and the
telemetry all share the raw frame. The website repository's
`docs/replay-viewer.md` ("Display frame") has the same rule with the viewer's
implementations to copy.

## 2026-12-07 rebuild from all races (current table)

`web/scripts/derive_tiles.py` with `web/scripts/solve_tiles.py`, over the CSV
of every recorded Downtown race (`splitsecpclive replay`, 76 replay files) and
the telemetry logger's captures (`mods/local-state/log_to_csv.py`, 7 logs).

A car update's position is relative to a tile, the game's track node `place |
extra << 8` (`race-protocol.md`). Two consecutive updates of one car that
cross from tile `a` to tile `b` measure

```
T[b] - T[a] = p_a - p_b + k * (v_a + v_b) / 2 * dt
```

with `v` the velocity each update carries and `dt` the difference of the
sender's millisecond clocks. The updates are about 0.23 s apart, so a car moves
5-10 m between them; the survey's chain, `T[k+1] = T[k] + p_end(k) -
p_start(k+1)`, dropped that on every crossing. That is why its lap came out at
3.82 km and why the local tools needed a 1.25 scale to match the game.

| Step | |
|---|---|
| `k`, the velocity's scale | 1.012, from updates that stay in one tile (`p_b - p_a = k v dt`); the velocity is a 10-bit float with a 5-bit mantissa |
| Crossings | 118,800 from every car, the host's AI cars included (a car is a sender's object, not the sender), each update once although several files hold the same matches |
| Tile pairs | 501 seen; kept when crossed at least 3 times with a median spread under 1 m: 390 |
| Solve | weighted least squares over all pairs, tile 53:0 pinned where the old table had it |
| Respawns | a respawn to a fixed point repeats consistently, so pairs missing the solution by over 2 m are dropped one at a time and the solve repeated: 1 (127:0 to 129:0) |
| Result | 283 tiles; every kept pair within 2 m, median 0.01 m |

Checked once, privately, against the game's own node positions read from
memory (`game-internals.md`, "AI track graph"), allowing only a translation:
0.29 m median, 0.76 m worst, heights within 0.22 m, scale 1.0005. Without `k`
the median was 3 m; with the survey's chain, 35 m.

Node 0xFFFF (place and extra both 255) is the game's "no tile yet"; place 255
with extra 0 is node 255, a real tile, which the old readers threw away.

The centreline is the most-driven lap's tiles (from 53:0, always the most
crossed next tile), then `refit_centreline.py --apply` recentres it on the
driven lines, measures the width and takes the heights from the cars: 203
points, 4.80 km a lap (the game's own nodes joined straight along the same
tiles: 4.81 km), 0.9 m median from the game's centreline, 8 m at worst.

## 2026-12-07 survey (superseded)

Two races from one lobby (match 87), AIs off, the PC driving and the ThinkPad
left parked (DNF), so every width sample comes from two clean runs:

- **left** — race 1, lap 2 (lap 1 hit an obstacle on the left, so it is not used)
- **right** — race 3, lap 1

Results:

| Quantity | Value |
|---|---|
| Tiles | 217: the right lap's order, with the 12 tiles only the left lap visits interleaved, starting at 53:0 |
| Centreline points | 191, resampled every 20 m from 827 samples taken along the pairs |
| Lap length | 3.82 km |
| Width (centreline to centreline) | median 20.6 m, p10 11.3, p90 28.5, from 169 pairs |
| Aligned tile instances | 188 matched, 169 with a usable width (all positive) |
| Loop closure before correction | 24.6 m left (0.65 %), 36.6 m right; down from 50.4 m |
| Frame offset between the two chains | (8.8, 6.0) m, median over shared tiles |

Both laps are chained. Each tile's transform is the **average** of the two
chains where both laps visit it (after the offset), the right chain alone for
the 17 tiles only it visits and the left chain for its 12. Using one chain for
every tile put the other lap's line off by the chains' disagreement, up to 10 m,
which is what drew the trail beside the road; the average splits that error.

The centreline is sampled **along each pair**, not once per tile: a long cell
sampled once drew a chord across the curve and left the cars tens of metres off
the road. Pairs closer than 9 m are not used for the width (that is the two grid
slots, not the road's edges); their centreline still counts.

The tile order is the **right** lap's, because it visits every tile: the viewer
walks a pointer through the order, and ordering it by the left lap made the
pointer take a later instance of a repeated tile, which broke its trail in
places.

The chain starts at the line crossing, so the grid and the start/finish area sit
at the ends of the chain where the closure correction closes the loop; the
earlier table had its seam in the middle of the grid. `tiles[0]` is still 53:0,
so the viewer's helpers that key off the first tile work unchanged.

The older numbers below are kept for the method and as a comparison.

## Result (2026-12-06, match 24)

| Quantity | Value |
|---|---|
| Lap length | ~3.8 km |
| Bounds | ~1.28 x 0.80 km |
| Track width (car centreline to car centreline) | median ~21 m, p10-p90 ~11-30 m |
| Wall-to-wall width | add ~2 m for the car width |
| Loop closure before correction | 50.4 m (~1.3 %) |
| Elevation (`y`) | -0.6 .. 0.5 m, effectively flat |

## What was recorded

A private two-player race on Downtown Central, AIs off, two laps:

- **Lap 1:** hugged the left wall/edge.
- **Lap 2:** hugged the right wall/edge.
- `WentTheTest` was paused before the player gained control, which stopped it
  dead on its grid slot. It stayed at `x=-13.9, z=4.6, place=54` for the whole
  race, so it is a clean stationary reference.

The race is match 24 in the local server. Its private replay file
`match-24.race` is 788,083 bytes and holds three time clusters; the edge race
is the third:

| Cluster | Time (ms) | Length | What |
|---|---|---|---|
| 1 | 41,268 - 68,153 | 26.9 s | an earlier race in the same match |
| 2 | 147,288 - 409,232 | 261.9 s | the two-player "gap" test |
| 3 | 952,864 - 1,513,392 | 560.5 s | the left/right edge race |

Cluster 3 has 4,764 car frames in total; the host's car (`WentTheFox`, sender
1000, object 121635081) has 2,405 samples.

The human recording is
`D:\Documents\Videos\Captures\Split_Second 2026-12-06 00-07-18.mp4`.

## Reading the car state

`src/replay.rs` decodes a 29-byte car update:

| Field | Meaning |
|---|---|
| `x, y, z` | three half-precision floats |
| `place` | follows the car's place on the track; repeats each lap |
| `extra` | often 0, sometimes 1 |

Since then the game's code showed that `place` and `extra` are the low and
high bytes of one u16, the index of the track node the position is relative
to (`race-protocol.md`, `game-internals.md`).

Two important details:

- **`place` is a reusable tile/cell index, not a unique sector.** The same
  value can occur more than once in one lap. The lap must be split and the two
  laps aligned by their sequence of `place:extra` values.
- The `x/z` frame is **left-handed**. A right-handed top-down map uses
  `(x, -z)`. Without that flip the track is mirrored: the real first turn is a
  right-hander, the raw plot shows a left-hander.

The `y` value is not a usable elevation on this track: it stays within
-0.6 .. 0.5 m for the whole lap.

## Lap split

Using the start/finish tile (the car returns to `place=53`):

| Lap | Edge | Time | Samples | Duration |
|---|---|---|---|---|
| 1 | left | 965.05 - 1,227.32 s | 1,125 | 262.3 s |
| 2 | right | 1,227.55 - 1,483.52 s | 1,098 | 256.0 s |

The car is held on the grid with both cars stationary from about 954 s to
965 s, then the rolling start gives both cars ~15 m/s at 965 s. The race ends
at the third `place=53` crossing, about 1,483.5 s.

## Aligning the two laps

1. Split each lap into maximal runs of the same `(place, extra)` pair.
2. Drop runs shorter than two samples.
3. Align the two run sequences with a Needleman-Wunsch dynamic program on the
   `(place, extra)` tokens (match +2, mismatch -1, gap -1).
4. Keep pairs with the same tile key and a heading dot product above 0.9;
   drop pairs whose longitudinal offset is over 10 m or lateral offset over
   45 m.

Lap 1 has 205 runs, lap 2 has 213. The alignment matched **176 tile
instances**.

## Width

For each aligned run pair:

- Fit a principal direction to each run, oriented along the run's travel.
- Average the two directions and take the left normal.
- Project the vector between the run mean positions onto that normal.

The signed lateral separation is consistently positive (175 of 176 pairs),
which confirms the two laps really are on opposite edges. The median is
**~20 m**; the cleaned profile (outliers below 8 m or above 40 m replaced by a
local median) has a median of **21.1 m**, min 8.1 m, max 33.7 m.

The width is centreline-to-centreline. Add roughly the car width (~2 m) for a
wall-to-wall road width.

![Separation between the left-edge and right-edge laps](track/downtown-width.png)

## 2D reconstruction

Within a run, the local `x/z` coordinates are a fixed offset from the tile
origin. The tile frames **share one orientation**; only their origins shift.
So the world position of a point in tile `k` is:

```
world(x, z) = (x, z) + T[k]
```

and adjacent tiles are chained by:

```
T[k+1] = T[k] + p_end(k) - p_start(k+1)
```

where `p_end(k)` is the last sample of run `k` and `p_start(k+1)` is the first
sample of run `k+1`.

A full heading-based chain (rotating each tile) drifts to a 3.7 km closure
gap, so it is not the right model here. The translation-only chain gives:

- **50.4 m closure gap** over a ~3.8 km lap (~1.3 %)
- bounds `x -88 .. 1191`, `z -367 .. 438` (raw game frame)
- a clean closed loop once the gap is distributed linearly along the chain

![Reconstructed top-down track](track/downtown-map.png)

The map is drawn in the right-handed view frame `(x, -z)`. The arrows show the
direction of travel.

## 3D ribbon

The centreline is the midpoint of each aligned run pair, with the width from
the section above and the elevation from `y`. For the first ribbon:

- resample the centreline by arc length at 5 m spacing
- replace width outliers outside 8-40 m with a local median, then smooth
- offset each centreline point left and right by `width/2 + 2 m`
- connect consecutive cross-sections into quads

The result is 749 quads over 3,748 m. The OBJ uses the view frame
`(x, y, -z)`, so it loads with the same handedness as the map.

![Ribbon surface](track/downtown-ribbon.png)

## Recording durability

The edge race was almost lost because the replay file was only flushed when the
match ended. The file looked unchanged at 293,749 bytes while the 560 s race
was running; leaving the lobby flushed it to 788,083 bytes.

`ReplayFile::packet` now flushes each datagram to disk as it arrives. A crash,
a hung match or a race that never "ends" can no longer hide or lose the
recording. `start_match` also logs the replay file name so it is obvious where
the data is going.

The replay header and records (the match ID in the header became a UUID in
version 2, with `migrations/0007_match_uuid.sql`; the reader still takes
version 1, whose u32 sequential ID widens to the same legacy UUID):

```
"SSRACE1\0", u32 version, match_id (u32 in v1, 16-byte UUID in v2),
u32 player_count, player_count * u32 pid,
then records of u32 time_ms, u32 sender, u16 length, bytes
```

The raw files stay private and are never served. Only the decoded frames and
metadata go through the API and the website.

## Files

Committed under `docs/track/`:

| File | What |
|---|---|
| `downtown-map.png` | top-down reconstruction in `(x, -z)` |
| `downtown-width.png` | per-tile left/right separation |
| `downtown-ribbon.png` | filled ribbon surface |
| `downtown-centreline.csv` | 187 centreline points: `seq, arc_m, x, y, z, width_m` |
| `downtown-width.csv` | per aligned pair: `seq, place, extra, width_m, lateral_m, along_m` |
| `downtown-left.csv` | reconstructed left-edge path: `t_ms, x, y, z, place, extra` |
| `downtown-right.csv` | reconstructed right-edge path |
| `downtown-ribbon.obj` | 749-quad ribbon in `(x, y, -z)` |

The raw `match-24.race` is **not** committed. It holds the private race traffic.

## Cross-checking against the retail game files

The retail level `.ark` files contain the track world data and physics data
(`.track`, `.checkpoints`, `.sectorinfo`, Havok `.maincoll`/`.hkcoll`). They are
useful for **offline validation only**: the art, meshes, textures and collision
data are copyrighted and must not be committed, served or redistributed.

Use them privately to check the reconstruction — the `.track` route and
`.checkpoints` against the centreline, `.sectorinfo` against the `place` order,
and the collision mesh against the measured width. If anything derived from
them is ever rendered, keep it to coarse hitboxes/occlusion boxes, not the
original geometry. The public viewer and the files in `docs/track/` are built
only from our own race telemetry.

## Recording another track

The table covers Downtown Central only. A new track needs, in this order:

1. **Survey race** (one per track, this is match 24's recipe): two laps, AIs
   off, lap 1 hugged to the left edge and lap 2 to the right edge, no route
   change, no wrecks, and the second player parked on its grid slot for the
   whole race as a fixed world reference. That produces the tile chain, the
   width profile and the centreline.
2. **Grid race**: nobody moves for the first ~5 s, once with a full AI field
   and once with none, then finish. It gives every grid slot's tile and local
   position, which is what the viewer's start has to reproduce.
3. **Order race** (optional per track): AIs on, the player finishes **last**.
   That is the decisive test for whether the transmitted AI positions can carry
   the classification.

Video of the same races is the ground truth: grid order, HUD places and the
results screen. The survey needs two laps because the left and right runs have
to be compared pair by pair; a one-lap race cannot do it.

## Caveats and next steps

- The driver did not touch the exact wall in every corner, so the width has
  corner noise. More edge laps would average the driver's line out.
- The closure gaps above came from chaining without the car's motion. The
  current table is a least-squares solve with it and has no seam.
- `y` is the offset from the tile's height, and the tiles carry the height
  (-24 to +9 m on Downtown).
- The tile/cell size is still a guess. The 512 in `replay.rs` is not what
  these positions use; the chain works from the per-tile origin shifts, not
  from a fixed wrap size.
- The viewer now picks a track model per match (`web/resources/js/lib/tracks/
  index.ts`) and falls back to the raw start grid and events for tracks with
  none, so a new survey only has to add its model to that registry.
- Tracks 4, 5 and 6 share the internal level `downtown`. Surveying Expressway
  (5) or Construction Site (6) first tells us whether the tile ids are scoped
  per level or per subtrack, which decides how much of each table can be
  shared.
