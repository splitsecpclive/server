"""Read the class table a packfile carries in its `__types__` section.

The types section is a packfile of its own: the same fixup tables, its own
objects, and class names taken from the file's `__classnames__` section. Each
object is an `hkClass` (a name, a size and a list of `hkClassMember`s), so the
member offsets we need for `hkpExtendedMeshShape` are in the file itself.
"""
from __future__ import annotations

import struct
from dataclasses import dataclass, field

from .packfile import Packfile, Section


@dataclass
class Member:
    name: str
    offset: int
    type: int
    subtype: int
    array_size: int
    flags: int


@dataclass
class Class:
    name: str
    size: int
    parent_offset: int | None
    members: list[Member] = field(default_factory=list)
    parent: "Class | None" = None

    def all_members(self, seen: set[str] | None = None) -> list[Member]:
        """Members in declaration order, ancestors first."""
        seen = seen or set()
        if self.name in seen:
            return []
        seen.add(self.name)
        inherited = self.parent.all_members(seen) if self.parent else []
        return inherited + self.members

    def member(self, name: str) -> Member | None:
        for member in self.all_members():
            if member.name == name:
                return member
        return None


class SectionView:
    """One section read as a packfile: its objects and its fixup tables."""

    def __init__(self, pack: Packfile, section: Section):
        self.pack = pack
        self.data = pack.data
        self.section = section
        self.base = section.start
        self.limit = section.start + section.exports
        self.local = self._read_fixups(section.local, 8, section.glob)
        self.glob = self._read_fixups(section.glob, 12, section.virtual)
        self.objects = self._read_objects()

    def _read_fixups(self, offset: int, stride: int, end_offset: int) -> dict[int, int]:
        result: dict[int, int] = {}
        at = self.base + offset
        # The tables have no terminator of their own: each ends where the next
        # one starts. Reading past that boundary turns the next table's words
        # into pairs of the wrong width and invents pointers.
        end = self.base + end_offset
        while at + stride <= end:
            if stride == 8:
                src, dst = struct.unpack_from("<II", self.data, at)
                if src == 0xFFFFFFFF:
                    break
                result[src] = dst
            else:
                src, section, dst = struct.unpack_from("<III", self.data, at)
                if src == 0xFFFFFFFF:
                    break
                result[src] = dst
            at += stride
        return result

    def _read_objects(self) -> list[tuple[int, str]]:
        at = self.base + self.section.virtual
        names = self.pack.classnames
        objects = []
        while at + 12 <= self.limit:
            src, _section, name_offset = struct.unpack_from("<III", self.data, at)
            if src == 0xFFFFFFFF:
                break
            objects.append((src, names.get(name_offset, f"?{name_offset:x}")))
            at += 12
        return objects

    def offset(self, address: int) -> int:
        """Absolute file offset of a data-section address."""
        return self.base + address

    def u32(self, address: int) -> int:
        return struct.unpack_from("<I", self.data, self.base + address)[0]

    def pointer(self, address: int) -> int | None:
        """Resolve a pointer slot through the local fixups."""
        return self.local.get(address)

    def string(self, address: int) -> str:
        target = self.pointer(address)
        if target is None:
            return ""
        at = self.base + target
        stop = self.data.find(b"\0", at)
        return self.data[at:stop].decode("ascii", "replace")

    def array(self, address: int) -> tuple[int | None, int]:
        """(target offset of the elements, element count) of an hkArray."""
        target = self.pointer(address)
        size = self.u32(address + 4)
        return target, size

    def read_member(self, address: int) -> Member:
        return Member(
            name=self.string(address),
            offset=struct.unpack_from("<H", self.data, self.base + address + 0x12)[0],
            type=self.data[self.base + address + 0x0C],
            subtype=self.data[self.base + address + 0x0D],
            array_size=struct.unpack_from("<H", self.data, self.base + address + 0x0E)[0],
            flags=struct.unpack_from("<H", self.data, self.base + address + 0x10)[0],
        )

    def classes(self) -> dict[int, Class]:
        table: dict[int, Class] = {}
        for offset, class_name in self.objects:
            if class_name != "hkClass":
                continue
            name = self.string(offset)
            size = self.u32(offset + 0x08)
            members_target, members_count = self.array(offset + 0x18)
            members = []
            if members_target is not None:
                for index in range(members_count):
                    members.append(self.read_member(members_target + index * 24))
            parent = self.pointer(offset + 0x04)
            table[offset] = Class(name=name, size=size, parent_offset=parent, members=members)
        for klass in table.values():
            if klass.parent_offset is not None:
                klass.parent = table.get(klass.parent_offset)
        return table


def types_view(pack: Packfile) -> SectionView:
    section = next(section for section in pack.sections if section.tag == "__types__")
    return SectionView(pack, section)


def classes_of(pack: Packfile) -> dict[str, Class]:
    view = types_view(pack)
    return {klass.name: klass for klass in view.classes().values()}
