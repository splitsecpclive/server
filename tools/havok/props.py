"""Read the rigid bodies a prop pack carries, with their world transforms.

A level ark splits its collision into mesh packs (`hkpExtendedMeshShape`: the
world, road and walls) and prop packs (`hkpRigidBody` plus `hkpBoxShape`,
`hkpConvexVerticesShape`, `hkpSphereShape`). This module reads the prop packs.

Havok 5.5 layout, derived from the data and checked on Downtown's 583.dat:

* `hkpRigidBody` is 0x200 bytes. `hkpWorldObject::m_collidable` starts at
  +0x10, so `m_collidable.m_shape` is the first pointer, at body + 0x10.
* the body stores its `hkpMotion` inline at +0xd0; `hkpMotion::m_motionState`
  is inline at motion + 0x10, so the `hkpMotionState::m_transform` (an
  `hkTransform`) starts at body + 0xe0: three 4-float basis rows, then the
  translation at +0x110 (x, y, z, 1).
* `hkpBvShape` wraps a bounding volume at +0x10; `childShape` (+0x14) is empty
  in these packs, so a body with a box shape reaches it through the wrapper.
* a box's `halfExtents` (`hkVector4`) is at shape + 0x20; a convex shape's
  `aabbHalfExtents` is at +0x20 and its `aabbCenter` at +0x30; a sphere's
  radius is at +0x10.

Some bodies are animated templates: their transform is not rigid (the rotation
rows are not orthonormal) or is zeroed. `read_props` keeps them by default and
flags them, so callers can decide whether a template belongs in an inventory.
"""
from __future__ import annotations

import math
import struct
import sys
from dataclasses import dataclass, replace

from .packfile import Packfile
from .reflection import SectionView

BODY_SIZE = 0x200
BODY_SHAPE = 0x10
BODY_TRANSFORM = 0xE0
BODY_TRANSLATION = 0x110
BV_BOUNDING_VOLUME = 0x10
BOX_HALF_EXTENTS = 0x20
CONVEX_HALF_EXTENTS = 0x20
CONVEX_CENTRE = 0x30
SPHERE_RADIUS = 0x10

BOX = "hkpBoxShape"
CONVEX = "hkpConvexVerticesShape"
SPHERE = "hkpSphereShape"
MOPP = "hkpMoppBvTreeShape"
BV = "hkpBvShape"


@dataclass(frozen=True)
class Transform:
    """An `hkTransform`: basis rows plus a translation."""

    basis: tuple[tuple[float, float, float], ...]
    translation: tuple[float, float, float]

    def apply(self, point: tuple[float, float, float]) -> tuple[float, float, float]:
        x, y, z = point
        return (
            self.translation[0] + self.basis[0][0] * x + self.basis[0][1] * y + self.basis[0][2] * z,
            self.translation[1] + self.basis[1][0] * x + self.basis[1][1] * y + self.basis[1][2] * z,
            self.translation[2] + self.basis[2][0] * x + self.basis[2][1] * y + self.basis[2][2] * z,
        )

    def is_rigid(self, tolerance: float = 1e-3) -> bool:
        """True when the basis is orthonormal and the translation is finite."""
        if not all(math.isfinite(value) for value in self.translation):
            return False
        for row in self.basis:
            if abs(math.sqrt(sum(value * value for value in row)) - 1) > tolerance:
                return False
        for i in range(3):
            for j in range(i + 1, 3):
                dot = sum(self.basis[i][k] * self.basis[j][k] for k in range(3))
                if abs(dot) > tolerance:
                    return False
        return True


@dataclass(frozen=True)
class Prop:
    """One rigid body and the shape it collides with."""

    klass: str
    transform: Transform
    transform_valid: bool
    half_extents: tuple[float, float, float] | None = None
    centre: tuple[float, float, float] | None = None
    radius: float | None = None

    @property
    def is_box(self) -> bool:
        return self.klass == BOX

    def world_centre(self) -> tuple[float, float, float] | None:
        """The shape's centre in world space, or None when it has no offset."""
        if self.centre is None:
            return self.transform.translation
        return self.transform.apply(self.centre)


def _pointer(view: SectionView, slot: int) -> int | None:
    return view.glob.get(slot, view.local.get(slot))


def _floats(view: SectionView, offset: int, count: int) -> tuple[float, ...]:
    return struct.unpack_from(f"<{count}f", view.data, view.base + offset)


def _transform_at(view: SectionView, body: int) -> Transform:
    rotation = _floats(view, body + BODY_TRANSFORM, 12)
    translation = _floats(view, body + BODY_TRANSLATION, 4)
    return Transform(
        basis=(
            rotation[0:3],
            rotation[4:7],
            rotation[8:11],
        ),
        translation=(translation[0], translation[1], translation[2]),
    )


def _unwrap(view: SectionView, by_offset: dict[int, str], shape: int | None) -> tuple[int | None, str]:
    """Follow an hkpBvShape wrapper to its bounding volume shape."""
    for _ in range(4):
        if shape is None:
            return None, ""
        klass = by_offset.get(shape, "")
        if klass != BV:
            return shape, klass
        shape = _pointer(view, shape + BV_BOUNDING_VOLUME)
    return None, ""


def _shape_of(view: SectionView, by_offset: dict[int, str], body: int) -> Prop | None:
    shape, klass = _unwrap(view, by_offset, _pointer(view, body + BODY_SHAPE))
    if shape is None or klass not in (BOX, CONVEX, SPHERE):
        return None
    transform = _transform_at(view, body)
    prop = Prop(klass=klass, transform=transform, transform_valid=transform.is_rigid())
    if klass == BOX:
        half = tuple(abs(value) for value in _floats(view, shape + BOX_HALF_EXTENTS, 3))
        return replace(prop, half_extents=half)
    if klass == CONVEX:
        half = tuple(abs(value) for value in _floats(view, shape + CONVEX_HALF_EXTENTS, 3))
        centre = _floats(view, shape + CONVEX_CENTRE, 3)
        return replace(prop, half_extents=half, centre=centre)
    radius = abs(_floats(view, shape + SPHERE_RADIUS, 1)[0])
    return replace(prop, radius=radius)


def read_props(pack: Packfile) -> list[Prop]:
    """Every rigid body in the pack whose shape chain ends in a known shape."""
    view = SectionView(pack, pack.sections[2])
    by_offset = {offset: klass for offset, klass in view.objects}
    props = []
    for body, klass in view.objects:
        if klass != "hkpRigidBody":
            continue
        prop = _shape_of(view, by_offset, body)
        if prop is not None:
            props.append(prop)
    return props


def prop_key(prop: Prop) -> tuple:
    """A key that collapses the same prop repeated across sector packs."""
    half = tuple(round(value, 1) for value in prop.half_extents or ())
    centre = tuple(round(value, 1) for value in (prop.centre or ()))
    translation = tuple(round(value, 1) for value in prop.transform.translation)
    return (prop.klass, translation, half, centre, round(prop.radius or 0.0, 1))


def unique_props(props: list[Prop]) -> list[Prop]:
    seen = {}
    for prop in props:
        seen.setdefault(prop_key(prop), prop)
    return list(seen.values())


def main() -> None:
    path = sys.argv[1]
    with open(path, "rb") as handle:
        pack = Packfile(handle.read())
    props = read_props(pack)
    counts: dict[str, int] = {}
    for prop in props:
        counts[prop.klass] = counts.get(prop.klass, 0) + 1
    valid = sum(1 for prop in props if prop.transform_valid)
    print(f"{path}: {len(props)} placed props ({valid} with a rigid transform)")
    for klass, count in sorted(counts.items()):
        print(f"  {count:5d}  {klass}")
    boxes = [prop for prop in unique_props(props) if prop.is_box and prop.transform_valid]
    if boxes:
        boxes.sort(key=lambda prop: -(prop.half_extents or (0, 0, 0))[0])
        print("largest unique boxes:")
        for prop in boxes[:10]:
            x, y, z = prop.transform.translation
            hx, hy, hz = prop.half_extents or (0, 0, 0)
            print(f"  ({x:8.1f},{y:7.1f},{z:8.1f}) half ({hx:6.1f},{hy:5.1f},{hz:6.1f})")


if __name__ == "__main__":
    main()
