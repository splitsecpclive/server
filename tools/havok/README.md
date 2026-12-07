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
  Local fixups are `(src, dst)` pairs, sorted by src, both relative to the
  section start.

## State

`packfile.py` reads the container, the class names and the object table. On
`337.dat` (5.6 MB, the biggest Downtown pack) it reports 38 objects, including
one `hkpExtendedMeshShape`, one `hkpMoppBvTreeShape`/`hkpMoppCode`, one
`hkpRigidBody`, 15 `HavokMaterialExport` and 15 mesh materials.

Next: parse the `__types__` section (it is not empty in these files) as its own
packfile of `hkClass` / `hkClassMember` objects to get exact member offsets,
then read the extended mesh's vertices (`hkArray<hkVector4>`) and triangle
subparts by pointer chasing through the local fixups.

## Use

```
python server/tools/havok/packfile.py <pack>.dat
```

Extract the level ark first with `Split_Second_ARK_Tool.exe -e <level>.ark <dir>`
(the members come out by numeric id; the classes above are how you tell them
apart).
