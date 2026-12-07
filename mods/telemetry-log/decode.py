"""Decode the binary telemetry log written by telemetry-log.dll.

    python decode.py telemetry-1234.bin
    python decode.py telemetry-1234.bin --hex
    python decode.py telemetry-1234.bin --race <match>.race

`--race` matches the send records against a server replay file (magic
`SSRACE1\\0`, then u32 time_ms, u32 sender, u16 length, bytes per datagram) and
reports which datagrams reached the server, their order, and the timing
difference. The game-side log is taken before the network, so a datagram in the
log but not in the race file was lost on the way to the server.
"""
from __future__ import annotations

import argparse
import hashlib
import socket
import struct
import sys
from dataclasses import dataclass

LOG_MAGIC = 0x4D4C5453
HEADER_V1 = struct.Struct("<IHHQII")
HEADER_V2 = struct.Struct("<IHHQIII")
RECORD_V1 = struct.Struct("<QiIIBBH4I")
RECORD_V2 = struct.Struct("<QiIIBBH4II")
RACE_MAGIC = b"SSRACE1\0"


@dataclass
class LogEntry:
    time: float
    direction: int
    family: int
    port: int
    address: str
    result: int
    total: int
    payload: bytes
    caller: int = 0

    @property
    def digest(self) -> bytes:
        return hashlib.sha256(self.payload).digest()


@dataclass
class RaceEntry:
    time_ms: int
    sender: int
    payload: bytes

    @property
    def digest(self) -> bytes:
        return hashlib.sha256(self.payload).digest()


def format_address(family: int, words: tuple[int, int, int, int], port: int) -> str:
    if family == socket.AF_INET:
        packed = struct.pack("<I", words[0])
        return f"{socket.inet_ntop(socket.AF_INET, packed)}:{port}"
    if family == socket.AF_INET6:
        packed = b"".join(struct.pack("<I", word) for word in words)
        return f"[{socket.inet_ntop(socket.AF_INET6, packed)}]:{port}"
    return f"family {family} port {port}"


def read_log(path: str) -> list[LogEntry]:
    data = open(path, "rb").read()
    magic, version = struct.unpack_from("<IH", data, 0)
    if magic != LOG_MAGIC:
        raise ValueError(f"{path}: not a telemetry log")
    if version not in (1, 2):
        raise ValueError(f"{path}: unsupported log version {version}")
    header = HEADER_V1 if version == 1 else HEADER_V2
    record = RECORD_V1 if version == 1 else RECORD_V2
    magic, _version, header_size, frequency, _pid, _max_payload = header.unpack_from(data, 0)
    entries = []
    offset = header_size
    while offset + record.size <= len(data):
        fields = record.unpack_from(data, offset)
        qpc, result, length, total, direction, family, port = fields[:7]
        words = fields[7:11]
        caller = fields[11] if version >= 2 else 0
        offset += record.size
        payload = data[offset : offset + length]
        offset += length
        entries.append(
            LogEntry(
                time=qpc / frequency,
                direction=direction,
                family=family,
                port=port,
                address=format_address(family, tuple(words), port),
                result=result,
                total=total,
                payload=payload,
                caller=caller,
            )
        )
    return entries


def read_race(path: str) -> list[RaceEntry]:
    data = open(path, "rb").read()
    if not data.startswith(RACE_MAGIC):
        raise ValueError(f"{path}: not a race file")
    offset = len(RACE_MAGIC)
    entries = []
    while offset + 10 <= len(data):
        time_ms, sender, length = struct.unpack_from("<IIH", data, offset)
        offset += 10
        payload = data[offset : offset + length]
        offset += length
        entries.append(RaceEntry(time_ms=time_ms, sender=sender, payload=payload))
    return entries


def compare(log: list[LogEntry], race: list[RaceEntry]) -> int:
    sends = [entry for entry in log if entry.direction == 0 and entry.payload]
    by_digest: dict[bytes, list[int]] = {}
    for index, entry in enumerate(sends):
        by_digest.setdefault(entry.digest, []).append(index)

    used: set[int] = set()
    matches = []
    missing = 0
    for entry in race:
        candidates = [index for index in by_digest.get(entry.digest, []) if index not in used]
        if not candidates:
            missing += 1
            continue
        index = candidates[0]
        used.add(index)
        matches.append((entry, sends[index]))

    print(f"server datagrams: {len(race)}")
    print(f"game sends:       {len(sends)} (matched {len(matches)}, unmatched {len(sends) - len(matches)})")
    print(f"server datagrams with no game send: {missing}")

    if matches:
        base_race = matches[0][0].time_ms
        base_game = matches[0][1].time
        deltas = []
        backwards = 0
        previous = -1
        for race_entry, log_entry in matches:
            expected = race_entry.time_ms - base_race
            actual = (log_entry.time - base_game) * 1000
            deltas.append(actual - expected)
            if race_entry.time_ms < previous:
                backwards += 1
            previous = race_entry.time_ms
        ordered = sorted(deltas)
        print(f"timing difference (game clock - server clock): median {ordered[len(ordered)//2]:+.1f} ms, "
              f"p10 {ordered[len(ordered)//10]:+.1f}, p90 {ordered[9*len(ordered)//10]:+.1f}")
        if backwards:
            print(f"server order went backwards {backwards} time(s)")
        lost = [entry for index, entry in enumerate(sends) if index not in used]
        if lost:
            print(f"first game sends the server did not record: {len(lost)}")
            for entry in lost[:5]:
                print(f"  t={entry.time:.3f}s {entry.address} {entry.payload[:32].hex()}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", help="telemetry-<pid>.bin written by the DLL")
    parser.add_argument("--hex", action="store_true", help="print payload bytes")
    parser.add_argument("--race", help="server .race file to compare against")
    args = parser.parse_args()

    entries = read_log(args.log)
    for entry in entries:
        direction = "send" if entry.direction == 0 else "recv"
        caller = f" rva 0x{entry.caller:08x}" if entry.caller else ""
        print(f"{entry.time:10.3f}s {direction} {entry.address:24} result {entry.result:3d} {entry.total:4d} bytes{caller}")
        if args.hex and entry.payload:
            print(f"    {entry.payload.hex()}")

    if args.race:
        print()
        return compare(entries, read_race(args.race))
    return 0


if __name__ == "__main__":
    sys.exit(main())
