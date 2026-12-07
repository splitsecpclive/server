# Havok level collision

Reading the game's collision packs, only to **constrain our own track model**:
widths, elevation and obstacle positions. The geometry itself stays in the game
files; nothing extracted here is shipped or served.

## What is in the install

| File | What |
|---|---|
| `data/environments/levels/<level>.ark` | textures, shaders, metadata, 13 Havok binary collision packs, 1–2 XML Havok packs, and three `Track` files |
| `data/environments/levels/<level>/sectors/<level>.static.ark` | the render meshes, 1,348 members, a uniform container |
| `data/environments/levels/<level>/sectors/<level>.stream.ark` | streamed sector data |

`Track` is not the sector layout: it is the respot/checkpoint graph (`Crash
zone`, `Can respot`, `DropZone`, `Respot Speed Overwrite`), 211–310 nodes in
runs of 1–22, spaced median 22–26 m.

## Packfile format (Havok 5.5.0-r1, as shipped here)

- Header, 0x40 bytes: magic `57 E0 E0 57 10 C0 C0 10`, user tag, file version
  (5 here), pointer size (4), endian (1), padding/base, section count,
  contents section index and offset, class-name section index and offset,
  contents version string at 0x28.
- Section headers, 48 bytes each: a 19-byte tag, `0xFF`, then seven `u32`:
  absolute data start, local fixups, global fixups, virtual fixups, exports,
  imports, end. The fixup offsets are **relative to the section start**; the
  virtual table ends at the exports offset and has no `0xFFFFFFFF` terminator of
  its own.
- `__classnames__`: `u32 signature`, `0x09`, NUL-terminated class name, next
  entry immediately after. A virtual fixup names a class by the offset of the
  **name string**, not of the entry.
- `__data__`: objects, each named by a virtual fixup `(src, section, name)`.
- Local fixups are `(src, dst)` pairs, sorted by src, both relative to the
  section start.
- The local and global fixup tables have **no terminator**: each ends where the
  next table starts (local → global → virtual). Reading past that boundary
  misinterprets the next table's words as pairs of the wrong width and invents
  pointers. The virtual table ends at the exports offset.

## Collision mesh

An `hkpExtendedMeshShape` names its subparts in the packfile's own `__types__`
section, so the counts are exact:

| Class member | Offset | Meaning |
|---|---|---|
| `trianglesSubparts` | +0x50 | `hkArray` of 0x40-byte triangle subparts |
| `shapesSubparts` | +0x58 | the same, for convex sub-shapes; empty in these packs |
| `weldingInfo` | +0x60 | `hkArray`, one entry per triangle |
| `embeddedTrianglesSubpart` | +0x70 | the single subpart of an array-less shape |

The subpart struct is **not** in the type table, so its layout is derived and
verified against the data:

- +0x10 triangles, +0x1c vertices, +0x18 vertex striding (16), +0x34 index
  striding (12), +0x3c cumulative triangle offset (each subpart's place in
  `weldingInfo`).
- Each subpart's geometry is a block of `[0x40 header][u32 indices, 3 per
  triangle][pad to 16][vertices, 16 bytes each]`, and the blocks follow each
  other in subpart order.
- The header repeats both counts: +0x24 `3 × triangles`, +0x30 vertices. Those
  words are common enough to appear by accident, so `mesh.py` chains a candidate
  first block through every declared subpart's size and only accepts a chain
  that lands on all of them.
- Vertices are `x, y, z, 0` floats. Winding is clockwise, so a floor's normal
  has `ny ≈ -1`; `Subpart::horizontal` tests `abs(ny) > 0.7`.

A level ark splits its collision into **mesh packs** (`hkpExtendedMeshShape`:
the world, road, walls) and **prop packs** (`hkpRigidBody` plus `hkpBoxShape` /
`hkpConvexVerticesShape` / `hkpSphereShape`: street furniture, buildings,
vehicles). Downtown, for example, has seven packs with a shape, four of which
carry a mesh (337: 15 subparts, 153,902 triangles, 74,071 vertices, 66% of them
horizontal), while 120, 28 and 583 are animation and prop packs with no mesh.

## Drivable surface

A floor triangle faces up: the game winds collision triangles clockwise, so its
normal's y is strongly negative. `surface.py` keeps those (upward only, so
`ny < -0.7`) and indexes them by x/z:

| Question | Call |
|---|---|
| floor heights under a point, every deck | `FloorIndex.heights_at(x, z)` |
| the deck nearest a reference height | `FloorIndex.nearest_height(x, z, y, tolerance)` |
| total and projected area | `area(floors)`, `projected_area(floors)` |

Downtown's 337.dat has 100,057 floor triangles and 2.34 km² of surface
(2.34 km² seen from above), bounds x −1784..215, y −26..200, z −1183..1056.
337 is the world; 585 (226 floors), 331 (226) and 63 (136) are walls and
furniture.

The level's `Track` files give respot nodes in the same world frame. 308 of 310
Downtown nodes have a floor triangle under their xz, and the floor is within
0.5 m of the node's y for 126 of them (median −0.5 m). That makes the nodes a
reliable route reference for the telemetry model, which lives in an anchored
frame: it lines up with the route at x/z ×1.25, translation
(−1477.24, +313.66) and +4.00 m in y.

## Prop packs

`props.py` reads every `hkpRigidBody` and the shape it collides with. Derived
layout:

* body shape pointer at +0x10; `hkpBvShape` wraps its bounding volume at +0x10;
* the motion is inline at +0xd0 and its transform at +0xe0: three basis rows,
  translation at +0x110;
* box half extents +0x20; convex AABB half extents +0x20 and centre +0x30;
  sphere radius +0x10.

Downtown 583.dat: 269 placed props (54 boxes, 159 convex, 56 spheres), all with
a rigid transform. 583, 120 and 28 repeat the same props per sector, so dedupe
with `unique_props`. The boxes are large (unique longest side median 63 m); 71
of 162 unique boxes contain a respot node, so they are trigger/animated volumes
rather than solid road walls. The drivable boundary is the floor mesh, not the
boxes.

## Tests

```
python -m unittest tools.havok.test_havok
```

The pack tests are skipped unless `SPLITSECP_HAVOK_DIR` points at an extracted
level directory; the geometry tests use synthetic triangles.

## State

`packfile.py` reads the container, class names and object table; `reflection.py`
parses `__types__` as a packfile of `hkClass`/`hkClassMember`; `classes.py` dumps
one class's member offsets; `mesh.py` reads every subpart's indices and
vertices; `surface.py` reduces a mesh to up-facing floor triangles and a height
index; `props.py` reads rigid bodies, boxes, convex shapes and spheres with
their world transforms.

Verified on Downtown: 337.dat parses as 15 subparts, 153,902 triangles,
74,071 vertices, bounds x −1947..215, y −43..200, z −1183..1056. Airport's
16.dat parses as 13 subparts, 100,933 triangles, 63,445 vertices.

All eleven level arks were extracted and every collision pack read with
`mesh.py`. The packs that carry triangles:

| Level | Mesh packs (triangles) |
|---|---|
| `airport_test_03` | 16 (100,933), 257 (1,266) |
| `docks` | 320 (122,416), 652 (5,958), 69 (4,682), 361 (2,953) |
| `downtown` | 337 (153,902), 585 (3,401), 331 (2,996), 63 (2,181) |
| `end_sequence` | 86 (21,196) |
| `graveyard` | 183 (92,067), 244 (936), 401 (436) |
| `nem_downtown` | 89 (25,414), 156 (280) |
| `nem_graveyard` | 28 (34,318), 238 (134) |
| `nem_storm` | 148 (38,418), 200 (120) |
| `nem_training` | 168 (26,223), 182 (354) |
| `nem_warehouse` | 127 (23,277), 162 (242) |
| `powerplant` | 391 (81,649), 231 (1,313), 417 (1,292) |

Everything else is a prop pack (`hkpRigidBody` with boxes, convex vertices,
spheres or cylinders), an animation pack, or a convex container whose
`shapesSubparts` is full but whose `trianglesSubparts` is empty (docks 388 and
441).

The next step is to use the game frame to validate the remaining telemetry
model: widths against the drivable corridor and obstacles against the prop
shapes, rather than fitting coordinates.

## Use

```
python -m tools.havok.packfile <pack>.dat
python -m tools.havok.classes <pack>.dat hkpExtendedMeshShape
python -m tools.havok.mesh <pack>.dat
python -m tools.havok.surface <pack>.dat
python -m tools.havok.props <pack>.dat
python -m unittest tools.havok.test_havok
```

Extract the level ark first with `Split_Second_ARK_Tool.exe -e <level>.ark <dir>`
(the members come out by numeric id; the classes above are how you tell them
apart).
