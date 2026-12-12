#!/usr/bin/env python3
"""Rename pre-UUID replay files to their post-migration names.

Part of deploying migration 0007_match_uuid.sql: the migration rewrites
`matches.replay_file` to `match-<legacy-uuid>.race`, where the legacy UUID
is derived deterministically from the old sequential ID
(00000000-0000-4000-8000-<id as 12 hex digits>). The files on disk still
carry their old names until this runs. Deploy drained, with backups:

    python3 tools/rename_replays_uuid.py <replay_dir>           # the plan
    python3 tools/rename_replays_uuid.py <replay_dir> --apply   # rename

Files already carrying a UUID name, and anything else, are left alone, so
the script is idempotent and safe to re-run after a partial failure.
"""

import re
import sys
from pathlib import Path

OLD = re.compile(r"^match-(\d+)\.race$")


def legacy_uuid(number: int) -> str:
    return f"00000000-0000-4000-8000-{number:012x}"


def main() -> int:
    args = [arg for arg in sys.argv[1:] if arg != "--apply"]
    apply = len(args) != len(sys.argv[1:])
    if len(args) != 1:
        print(__doc__)
        return 2
    directory = Path(args[0])
    if not directory.is_dir():
        print(f"{directory} is not a directory")
        return 2
    renamed = skipped = 0
    for path in sorted(directory.glob("match-*.race")):
        match = OLD.match(path.name)
        if not match:
            skipped += 1
            continue
        target_name = f"match-{legacy_uuid(int(match.group(1)))}.race"
        target = directory / target_name
        if target.exists():
            print(f"SKIP {path.name}: {target_name} already exists")
            skipped += 1
            continue
        print(f"{'rename' if apply else 'would rename'} {path.name} -> {target_name}")
        if apply:
            path.rename(target)
        renamed += 1
    print(
        f"{renamed} file(s) {'renamed' if apply else 'to rename'}, {skipped} left alone"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
