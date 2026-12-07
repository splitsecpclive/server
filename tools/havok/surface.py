"""Read the drivable part of a level's collision mesh.

The world mesh pack (e.g. Downtown's 337.dat) mixes terrain, road, walls and
buildings. A floor triangle is an upward-facing one: the game winds collision
triangles clockwise, so a floor's normal has a strongly negative y. This module
keeps those triangles and answers the two questions the track comparison needs:
where is the floor under a point, and how much floor is there.

Nothing here is served or shipped; it only constrains the telemetry-derived
track model.
"""
from __future__ import annotations

import math
import sys
from dataclasses import dataclass

from .mesh import read_mesh
from .packfile import Packfile

Point = tuple[float, float, float]


@dataclass(frozen=True)
class Floor:
    """One upward-facing collision triangle."""

    a: Point
    b: Point
    c: Point
    normal: Point

    @property
    def area(self) -> float:
        ux, uy, uz = self.b[0] - self.a[0], self.b[1] - self.a[1], self.b[2] - self.a[2]
        vx, vy, vz = self.c[0] - self.a[0], self.c[1] - self.a[1], self.c[2] - self.a[2]
        nx = uy * vz - uz * vy
        ny = uz * vx - ux * vz
        nz = ux * vy - uy * vx
        return 0.5 * math.sqrt(nx * nx + ny * ny + nz * nz)

    @property
    def projected_area(self) -> float:
        """Area seen from above, which is what a map consumes."""
        return 0.5 * abs(
            (self.b[0] - self.a[0]) * (self.c[2] - self.a[2])
            - (self.c[0] - self.a[0]) * (self.b[2] - self.a[2])
        )


def floors_of(pack: Packfile, limit: float = 0.7) -> list[Floor]:
    """Every upward-facing triangle in the pack's mesh subparts."""
    floors = []
    for part in read_mesh(pack):
        vertices = part.vertices
        for triangle in part.triangles:
            nx, ny, nz = part.normal(triangle)
            if ny > -limit:
                continue
            floors.append(
                Floor(
                    a=vertices[triangle[0]],
                    b=vertices[triangle[1]],
                    c=vertices[triangle[2]],
                    normal=(nx, ny, nz),
                )
            )
    return floors


def bounds(floors: list[Floor]) -> tuple[Point, Point]:
    if not floors:
        return (0.0, 0.0, 0.0), (0.0, 0.0, 0.0)
    xs = [value for floor in floors for value in (floor.a[0], floor.b[0], floor.c[0])]
    ys = [value for floor in floors for value in (floor.a[1], floor.b[1], floor.c[1])]
    zs = [value for floor in floors for value in (floor.a[2], floor.b[2], floor.c[2])]
    return (min(xs), min(ys), min(zs)), (max(xs), max(ys), max(zs))


def area(floors: list[Floor]) -> float:
    return sum(floor.area for floor in floors)


def projected_area(floors: list[Floor]) -> float:
    return sum(floor.projected_area for floor in floors)


def _inside(floor: Floor, x: float, z: float) -> bool:
    def side(px: float, pz: float, qx: float, qz: float, rx: float, rz: float) -> float:
        return (px - rx) * (qz - rz) - (qx - rx) * (pz - rz)

    d1 = side(x, z, floor.a[0], floor.a[2], floor.b[0], floor.b[2])
    d2 = side(x, z, floor.b[0], floor.b[2], floor.c[0], floor.c[2])
    d3 = side(x, z, floor.c[0], floor.c[2], floor.a[0], floor.a[2])
    return not ((d1 < 0 or d2 < 0 or d3 < 0) and (d1 > 0 or d2 > 0 or d3 > 0))


def _height(floor: Floor, x: float, z: float) -> float | None:
    ax, ay, az = floor.a
    bx, by, bz = floor.b
    cx, cy, cz = floor.c
    ux, uy, uz = bx - ax, by - ay, bz - az
    vx, vy, vz = cx - ax, cy - ay, cz - az
    denom = ux * vz - uz * vx
    if abs(denom) < 1e-9:
        return None
    # y = ay + grad_x * (x - ax) + grad_z * (z - az), from the plane through
    # the three vertices.
    grad_x = (uy * vz - uz * vy) / denom
    grad_z = (ux * vy - uy * vx) / denom
    return ay + grad_x * (x - ax) + grad_z * (z - az)


class FloorIndex:
    """A spatial grid over floors, for repeated point queries."""

    def __init__(self, floors: list[Floor], cell: float = 8.0):
        self.floors = floors
        self.cell = cell
        self.cells: dict[tuple[int, int], list[int]] = {}
        for index, floor in enumerate(floors):
            xs = (floor.a[0], floor.b[0], floor.c[0])
            zs = (floor.a[2], floor.b[2], floor.c[2])
            x0, x1 = math.floor(min(xs) / cell), math.floor(max(xs) / cell)
            z0, z1 = math.floor(min(zs) / cell), math.floor(max(zs) / cell)
            if (x1 - x0 + 1) * (z1 - z0 + 1) > 20000:
                continue
            for gx in range(x0, x1 + 1):
                for gz in range(z0, z1 + 1):
                    self.cells.setdefault((gx, gz), []).append(index)

    def heights_at(self, x: float, z: float) -> list[float]:
        """Every floor height under (x, z); more than one at overpasses."""
        key = (math.floor(x / self.cell), math.floor(z / self.cell))
        heights = []
        for index in self.cells.get(key, ()):
            floor = self.floors[index]
            if not _inside(floor, x, z):
                continue
            value = _height(floor, x, z)
            if value is not None:
                heights.append(value)
        return heights

    def nearest_height(self, x: float, z: float, reference: float, tolerance: float = 3.0) -> float | None:
        """The floor nearest `reference` within `tolerance`, or None."""
        best = None
        for value in self.heights_at(x, z):
            if abs(value - reference) <= tolerance and (best is None or abs(value - reference) < abs(best - reference)):
                best = value
        return best


def main() -> None:
    path = sys.argv[1]
    with open(path, "rb") as handle:
        pack = Packfile(handle.read())
    floors = floors_of(pack)
    low, high = bounds(floors)
    print(f"{path}: {len(floors)} floor triangles, {area(floors):,.0f} m^2 ({projected_area(floors):,.0f} m^2 from above)")
    print(f"  bounds x {low[0]:.0f}..{high[0]:.0f} y {low[1]:.0f}..{high[1]:.0f} z {low[2]:.0f}..{high[2]:.0f}")


if __name__ == "__main__":
    main()
