"""Read the collision mesh a sector's Havok pack carries.

`hkpExtendedMeshShape` names its subparts in the packfile's own type table, so
the counts are trustworthy; the subpart *structure* is not in that table, so its
layout is derived from the data and checked before it is used:

* the shape's `trianglesSubparts` array holds 0x40-byte entries whose +0x10 is
  the triangle count and whose +0x1c is the vertex count; a pack with an empty
  array uses the shape's own `embeddedTrianglesSubpart` instead;
* each subpart's geometry is a block of `[0x40 header][u32 indices, 3 per
  triangle][pad to 16][vertices, 16 bytes each]`, and the blocks follow each
  other in subpart order;
* the header repeats the counts: at +0x24 `3 * triangles`, at +0x30 vertices.
  Those two words are common enough to appear by accident, so the blocks are
  not searched for one at a time: a candidate for the first block is chained
  through every subpart's known size, and only a chain that lands on all of
  them is used.

The triangles are only read to fit and validate our own track model: widths,
elevation and obstacle positions. Nothing here is served or shipped.
"""
from __future__ import annotations

import math
import struct
import sys
from dataclasses import dataclass

from .packfile import Packfile
from .reflection import SectionView, classes_of

HEADER = 0x40
TRIANGLES_OFFSET = 0x10
VERTICES_OFFSET = 0x1C
COUNT_OFFSET = 0x24
VERTEX_COUNT_OFFSET = 0x30
VERTEX_SIZE = 16
INDEX_SIZE = 12


@dataclass
class Subpart:
    triangles: list[tuple[int, int, int]]
    vertices: list[tuple[float, float, float]]

    def normal(self, triangle: tuple[int, int, int]) -> tuple[float, float, float]:
        ax, ay, az = self.vertices[triangle[0]]
        bx, by, bz = self.vertices[triangle[1]]
        cx, cy, cz = self.vertices[triangle[2]]
        ux, uy, uz = bx - ax, by - ay, bz - az
        vx, vy, vz = cx - ax, cy - ay, cz - az
        nx, ny, nz = uy * vz - uz * vy, uz * vx - ux * vz, ux * vy - uy * vx
        length = math.sqrt(nx * nx + ny * ny + nz * nz)
        if length == 0:
            return (0.0, 0.0, 0.0)
        return (nx / length, ny / length, nz / length)

    def horizontal(self, triangle: tuple[int, int, int], limit: float = 0.7) -> bool:
        """A floor or roof: the game winds its collision triangles clockwise."""
        return abs(self.normal(triangle)[1]) > limit

    def bounds(self) -> tuple[tuple[float, float, float], tuple[float, float, float]]:
        xs = [vertex[0] for vertex in self.vertices]
        ys = [vertex[1] for vertex in self.vertices]
        zs = [vertex[2] for vertex in self.vertices]
        return (min(xs), min(ys), min(zs)), (max(xs), max(ys), max(zs))


def _u32(view: SectionView, offset: int) -> int:
    return struct.unpack_from("<I", view.data, view.base + offset)[0]


def counts(view: SectionView, table: dict[str, object]) -> list[tuple[int, int]]:
    """(triangles, vertices) for each subpart the shape declares."""
    shape = next(
        (offset for offset, name in view.objects if name == "hkpExtendedMeshShape"),
        None,
    )
    if shape is None:
        return []
    klass = table.get("hkpExtendedMeshShape")
    if klass is not None:
        array = klass.member("trianglesSubparts")
        embedded = klass.member("embeddedTrianglesSubpart")
        array_offset = array.offset if array else 0x50
        embedded_offset = embedded.offset if embedded else 0x70
    else:
        # Some packs name the shape without carrying its class in __types__.
        # These are the Havok 5.5 offsets, verified on the packs that do.
        array_offset, embedded_offset = 0x50, 0x70
    target, count = view.array(shape + array_offset)
    if target is not None and count:
        return [
            (_u32(view, target + i * HEADER + TRIANGLES_OFFSET),
             _u32(view, target + i * HEADER + VERTICES_OFFSET))
            for i in range(count)
        ]
    embedded_at = shape + embedded_offset
    triangles = _u32(view, embedded_at + TRIANGLES_OFFSET)
    vertices = _u32(view, embedded_at + VERTICES_OFFSET)
    # An unused embedded subpart keeps its 0x30 / 0x09 fill.
    if not (0 < triangles <= 5_000_000 and 0 < vertices <= 5_000_000):
        return []
    return [(triangles, vertices)]


def _candidates(view: SectionView, triangles: int, vertices: int) -> list[int]:
    """Every offset whose count words match this subpart."""
    found = []
    at = 0
    end = view.section.end - VERTEX_COUNT_OFFSET - 4
    while at <= end:
        if (
            _u32(view, at + COUNT_OFFSET) == triangles * 3
            and _u32(view, at + VERTEX_COUNT_OFFSET) == vertices
        ):
            found.append(at)
        at += 4
    return found


def _chain(view: SectionView, counts: list[tuple[int, int]], start: int) -> list[int] | None:
    """Follow the block sizes; None if the chain does not land on every subpart."""
    offsets = []
    at = start
    end = view.section.end
    for triangles, vertices in counts:
        if at + HEADER > end:
            return None
        if (
            _u32(view, at + COUNT_OFFSET) != triangles * 3
            or _u32(view, at + VERTEX_COUNT_OFFSET) != vertices
        ):
            return None
        offsets.append(at)
        at += HEADER + triangles * INDEX_SIZE
        at += (-at) % VERTEX_SIZE
        at += vertices * VERTEX_SIZE
    return offsets


def blocks(view: SectionView, counts: list[tuple[int, int]]) -> list[int]:
    if not counts:
        return []
    for start in _candidates(view, *counts[0]):
        offsets = _chain(view, counts, start)
        if offsets is not None:
            return offsets
    raise ValueError(
        f"no consistent block layout for {len(counts)} subparts starting at "
        f"{counts[0][0]} triangles and {counts[0][1]} vertices"
    )


def read_subpart(view: SectionView, header: int, triangles: int, vertices: int) -> Subpart:
    indices_at = header + HEADER
    indices = list(
        struct.unpack_from(f"<{triangles * 3}I", view.data, view.base + indices_at)
    )
    at = indices_at + triangles * INDEX_SIZE
    at += (-at) % VERTEX_SIZE
    points = [
        struct.unpack_from("<3f", view.data, view.base + at + i * VERTEX_SIZE)
        for i in range(vertices)
    ]
    if indices and max(indices) >= vertices:
        raise ValueError(f"index {max(indices)} past {vertices} vertices")
    return Subpart(
        triangles=[tuple(indices[i : i + 3]) for i in range(0, len(indices), 3)],
        vertices=points,
    )


def read_mesh(pack: Packfile) -> list[Subpart]:
    view = SectionView(pack, pack.sections[2])
    table = classes_of(pack)
    found = counts(view, table)
    return [
        read_subpart(view, header, triangles, vertices)
        for header, (triangles, vertices) in zip(blocks(view, found), found)
    ]


def main() -> None:
    path = sys.argv[1]
    with open(path, "rb") as handle:
        pack = Packfile(handle.read())
    parts = read_mesh(pack)
    total_triangles = sum(len(part.triangles) for part in parts)
    total_vertices = sum(len(part.vertices) for part in parts)
    print(f"{path}: {len(parts)} subparts, {total_triangles} triangles, {total_vertices} vertices")
    if not parts:
        return
    horizontal = 0
    low = [math.inf] * 3
    high = [-math.inf] * 3
    for index, part in enumerate(parts):
        (minx, miny, minz), (maxx, maxy, maxz) = part.bounds()
        low = [min(low[0], minx), min(low[1], miny), min(low[2], minz)]
        high = [max(high[0], maxx), max(high[1], maxy), max(high[2], maxz)]
        part_flat = sum(1 for triangle in part.triangles if part.horizontal(triangle))
        horizontal += part_flat
        print(
            f"  {index:2d}: {len(part.triangles):6d} triangles {len(part.vertices):6d} vertices"
            f"  flat {part_flat:6d}"
            f"  x {minx:8.1f}..{maxx:8.1f} y {miny:7.1f}..{maxy:7.1f} z {minz:8.1f}..{maxz:8.1f}"
        )
    print(f"horizontal: {horizontal} of {total_triangles} ({horizontal * 100 // total_triangles}%)")
    print(
        f"bounds: x {low[0]:.1f}..{high[0]:.1f}"
        f" y {low[1]:.1f}..{high[1]:.1f}"
        f" z {low[2]:.1f}..{high[2]:.1f}"
    )


if __name__ == "__main__":
    main()
