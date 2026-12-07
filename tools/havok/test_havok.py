"""Tests for the Havok readers.

Geometry tests use synthetic data. The pack tests run only when
`SPLITSECP_HAVOK_DIR` points at an extracted level directory (the game files
are not part of the repository):

    $env:SPLITSECP_HAVOK_DIR = '...\\levels\\downtown'
    python -m unittest tools.havok.test_havok
"""
from __future__ import annotations

import os
import unittest

from .mesh import Subpart
from .packfile import Packfile
from .props import Prop, Transform, prop_key, read_props, unique_props
from .reflection import SectionView
from .surface import Floor, FloorIndex, area, bounds, floors_of, projected_area

DATA = os.environ.get("SPLITSECP_HAVOK_DIR")


class MeshTest(unittest.TestCase):
    def test_normal_and_horizontal(self):
        part = Subpart(
            triangles=[(0, 1, 2)],
            vertices=[(0, 0, 0), (10, 0, 0), (0, 0, 10)],
        )
        self.assertEqual(part.normal((0, 1, 2)), (0.0, -1.0, 0.0))
        self.assertTrue(part.horizontal((0, 1, 2)))

        wall = Subpart(
            triangles=[(0, 1, 2)],
            vertices=[(0, 0, 0), (10, 0, 0), (0, 10, 0)],
        )
        self.assertFalse(wall.horizontal((0, 1, 2)))

    def test_bounds(self):
        part = Subpart(
            triangles=[],
            vertices=[(1, 2, 3), (-4, 5, -6)],
        )
        self.assertEqual(part.bounds(), ((-4, 2, -6), (1, 5, 3)))


class SurfaceTest(unittest.TestCase):
    def floor(self, y: float) -> Floor:
        return Floor(a=(0, y, 0), b=(10, y, 0), c=(0, y, 10), normal=(0.0, -1.0, 0.0))

    def test_area_and_projection(self):
        flat = self.floor(2)
        self.assertAlmostEqual(flat.area, 50)
        self.assertAlmostEqual(flat.projected_area, 50)

        sloping = Floor(a=(0, 0, 0), b=(10, 0, 0), c=(0, 5, 10), normal=(0, -1, 0))
        self.assertGreater(sloping.area, sloping.projected_area)

    def test_index_finds_every_deck(self):
        index = FloorIndex([self.floor(2), self.floor(12)], cell=4)
        self.assertEqual(sorted(index.heights_at(2, 2)), [2, 12])
        self.assertIsNone(index.nearest_height(2, 2, reference=6, tolerance=1))
        self.assertEqual(index.nearest_height(2, 2, reference=11, tolerance=3), 12)
        self.assertEqual(index.heights_at(100, 100), [])

    def test_bounds_and_totals(self):
        floors = [self.floor(2), self.floor(12)]
        self.assertEqual(bounds(floors), ((0, 2, 0), (10, 12, 10)))
        self.assertAlmostEqual(area(floors), 100)
        self.assertAlmostEqual(projected_area(floors), 100)


class TransformTest(unittest.TestCase):
    def test_identity_and_rotation(self):
        identity = Transform(basis=((1, 0, 0), (0, 1, 0), (0, 0, 1)), translation=(1, 2, 3))
        self.assertEqual(identity.apply((4, 5, 6)), (5, 7, 9))
        self.assertTrue(identity.is_rigid())

        # 90 degrees about y: +x becomes -z.
        rotation = Transform(basis=((0, 0, 1), (0, 1, 0), (-1, 0, 0)), translation=(0, 0, 0))
        self.assertEqual(rotation.apply((1, 0, 0)), (0, 0, -1))
        self.assertTrue(rotation.is_rigid())

    def test_rejects_skew_and_bad_translation(self):
        skew = Transform(basis=((1, 0, 0), (0, 1, 0), (0, 0, 2)), translation=(0, 0, 0))
        self.assertFalse(skew.is_rigid())
        infinite = Transform(basis=((1, 0, 0), (0, 1, 0), (0, 0, 1)), translation=(float("nan"), 0, 0))
        self.assertFalse(infinite.is_rigid())


class PropTest(unittest.TestCase):
    def prop(self, x: float) -> Prop:
        return Prop(
            klass="hkpBoxShape",
            transform=Transform(basis=((1, 0, 0), (0, 1, 0), (0, 0, 1)), translation=(x, 0, 0)),
            transform_valid=True,
            half_extents=(2, 3, 4),
        )

    def test_key_collapses_repeated_props(self):
        self.assertEqual(prop_key(self.prop(1)), prop_key(self.prop(1)))
        self.assertNotEqual(prop_key(self.prop(1)), prop_key(self.prop(2)))
        self.assertEqual(len(unique_props([self.prop(1), self.prop(1), self.prop(2)])), 2)


@unittest.skipUnless(DATA, "set SPLITSECP_HAVOK_DIR to the extracted level directory")
class DowntownPackTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.paths = {}
        for name in ("337.dat", "583.dat"):
            path = os.path.join(DATA, name)
            with open(path, "rb") as handle:
                cls.paths[name] = Packfile(handle.read())

    def test_fixup_tables_end_where_the_next_begins(self):
        pack = self.paths["583.dat"]
        section = pack.sections[2]
        view = SectionView(pack, section)
        self.assertEqual(len(view.local), (section.glob - section.local) // 8)
        # The global table may end with one terminator word.
        expected_glob = (section.virtual - section.glob) // 12
        self.assertIn(len(view.glob), (expected_glob, expected_glob - 1))
        self.assertLess(max(view.local), section.glob)

    def test_world_mesh(self):
        floors = floors_of(self.paths["337.dat"])
        self.assertEqual(len(floors), 100057)
        self.assertTrue(2.3e6 < area(floors) < 2.4e6)

    def test_props(self):
        props = read_props(self.paths["583.dat"])
        counts = {}
        for prop in props:
            counts[prop.klass] = counts.get(prop.klass, 0) + 1
        self.assertEqual(counts.get("hkpBoxShape"), 54)
        self.assertEqual(counts.get("hkpConvexVerticesShape"), 159)
        self.assertEqual(counts.get("hkpSphereShape"), 56)
        self.assertTrue(all(prop.transform_valid for prop in props))
        boxes = [prop for prop in props if prop.is_box]
        self.assertTrue(all(len(prop.half_extents) == 3 for prop in boxes))


if __name__ == "__main__":
    unittest.main()
