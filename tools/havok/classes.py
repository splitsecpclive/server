"""Dump one class from a packfile's own type table.

    python -m tools.havok.classes <pack>.dat hkpExtendedMeshShape
"""
from __future__ import annotations

import sys

from .packfile import Packfile
from .reflection import classes_of


def main() -> None:
    path = sys.argv[1]
    wanted = sys.argv[2] if len(sys.argv) > 2 else "hkpExtendedMeshShape"
    with open(path, "rb") as handle:
        pack = Packfile(handle.read())
    table = classes_of(pack)
    print(f"{len(table)} classes")
    klass = table.get(wanted)
    if klass is None:
        print(f"no {wanted}; have: {', '.join(sorted(table)[:40])}")
        return
    print(f"{klass.name}: size {klass.size}")
    for member in klass.all_members():
        print(f"  +0x{member.offset:02x}  type {member.type}/{member.subtype}  array {member.array_size}  {member.name}")


if __name__ == "__main__":
    main()
