"""Read a Havok 5.5 binary packfile far enough to count its objects.

The section headers, class names and fixup tables are documented (HKX2,
havok_formats): a 0x40-byte header, then 48-byte section headers, then the
sections. Each section's local/global/virtual fixup tables turn stored offsets
into pointers, and a virtual fixup names the class of the object it points at.
"""
from __future__ import annotations

import struct
import sys
from dataclasses import dataclass


@dataclass
class Section:
    tag: str
    start: int  # absolute offset of the section's object data
    local: int
    glob: int
    virtual: int
    exports: int
    imports: int
    end: int


class Packfile:
    def __init__(self, data: bytes):
        self.data = data
        magic, magic2 = struct.unpack_from("<II", data, 0)
        if (magic, magic2) != (0x57E0E057, 0x10C0C010):
            raise ValueError("not a Havok packfile")
        self.user_tag, self.version = struct.unpack_from("<II", data, 8)
        self.pointer_size, self.endian, self.padding, self.base = struct.unpack_from("<BBBB", data, 0x10)
        (self.section_count,) = struct.unpack_from("<I", data, 0x14)
        self.contents_index, self.contents_offset, self.classnames_index, self.classnames_offset = struct.unpack_from(
            "<IIII", data, 0x18
        )
        self.contents_version = data[0x28:0x38].split(b"\0")[0].decode("ascii", "replace")

        self.sections: list[Section] = []
        offset = 0x40
        for _ in range(self.section_count):
            tag = data[offset : offset + 19].split(b"\0")[0].decode("ascii", "replace")
            start, local, glob, virtual, exports, imports, end = struct.unpack_from("<7I", data, offset + 20)
            self.sections.append(Section(tag, start, local, glob, virtual, exports, imports, end))
            offset += 48

        self.classnames = self._read_classnames()
        self.objects = self._read_objects()

    def _read_classnames(self) -> dict[int, str]:
        section = self.sections[self.classnames_index]
        names: dict[int, str] = {}
        at = section.start
        end = section.start + section.end
        while at + 5 < end:
            (signature,) = struct.unpack_from("<I", self.data, at)
            if signature == 0xFFFFFFFF:
                break
            # u32 signature, a 0x09 tag, then the NUL-terminated name; the next
            # entry follows immediately.
            if self.data[at + 4] != 0x09:
                break
            stop = self.data.find(b"\0", at + 5)
            if stop < 0:
                break
            names[at + 5 - section.start] = self.data[at + 5 : stop].decode("ascii", "replace")
            at = stop + 1
        return names

    def _read_objects(self) -> list[tuple[int, str]]:
        """Every object the virtual fixups name, as (data-section offset, class)."""
        data_section = self.sections[self.contents_index]
        base = data_section.start
        at = base + data_section.virtual
        # The virtual fixup table ends at the exports/imports offset; it has no
        # 0xFFFFFFFF terminator of its own (only two padding words).
        limit = base + data_section.exports
        objects = []
        while at + 12 <= limit:
            src, _section, name_offset = struct.unpack_from("<III", self.data, at)
            if src == 0xFFFFFFFF:
                break
            class_name = self.classnames.get(name_offset, f"?{name_offset:x}")
            objects.append((src, class_name))
            at += 12
        return objects


def main() -> None:
    path = sys.argv[1]
    with open(path, "rb") as handle:
        data = handle.read()
    pack = Packfile(data)
    print(f"{path}: version {pack.version}, {pack.contents_version}, {pack.section_count} sections")
    for section in pack.sections:
        print(f"  {section.tag:<16} at 0x{section.start:x}, size 0x{section.end:x}")
    print(f"class names: {len(pack.classnames)}")
    print(f"objects: {len(pack.objects)}")
    counts: dict[str, int] = {}
    for _, name in pack.objects:
        counts[name] = counts.get(name, 0) + 1
    for name, count in sorted(counts.items(), key=lambda item: -item[1])[:25]:
        print(f"  {count:6}  {name}")


if __name__ == "__main__":
    main()
