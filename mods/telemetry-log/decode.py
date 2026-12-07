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
from datetime import datetime

LOG_MAGIC = 0x4D4C5453
HEADER_V1 = struct.Struct("<IHHQII")
HEADER_V2 = struct.Struct("<IHHQIII")
HEADER_V3 = struct.Struct("<IHHQIIIQQ")  # then a FILETIME and the qpc read with it
FILETIME_UNIX = 11644473600  # seconds from 1601 to 1970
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
    wall: float | None = None  # Unix time, from version 3

    @property
    def digest(self) -> bytes:
        return hashlib.sha256(self.payload).digest()

    def clock(self) -> str:
        """Local time of day as the overlay's log writes it, or the log's own seconds."""
        if self.wall is None:
            return f"{self.time:10.3f}s"
        moment = datetime.fromtimestamp(self.wall)
        return moment.strftime("%H:%M:%S.") + f"{moment.microsecond // 1000:03d}"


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
    if version not in (1, 2, 3):
        raise ValueError(f"{path}: unsupported log version {version}")
    header = {1: HEADER_V1, 2: HEADER_V2, 3: HEADER_V3}[version]
    record = RECORD_V1 if version == 1 else RECORD_V2
    fields = header.unpack_from(data, 0)
    header_size, frequency = fields[2], fields[3]
    anchor = None
    if version >= 3:
        wall_clock, wall_qpc = fields[7], fields[8]
        anchor = (wall_clock / 1e7 - FILETIME_UNIX, wall_qpc)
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
                wall=anchor[0] + (qpc - anchor[1]) / frequency if anchor else None,
            )
        )
    return entries


# Race events, as the server's src/raceprotocol.rs reads them: PRUDP packets
# between games (ports 0x11 0x11, checksum keyed with 0), whose whole data
# payloads are bundles of messages; an event is 20 bytes of header (byte 0
# 0x0a, kind at 17, body length at 18) and its body.
EVENT_NAMES = {0x64: "power play", 0x67: "car state", 0x68: "takedown", 0x6F: "0x6f"}


def checksum(data: bytes) -> int:
    whole = len(data) // 4 * 4
    total = sum(struct.unpack_from(f"<{whole // 4}I", data)) & 0xFFFFFFFF
    return (sum(data[whole:]) + sum(struct.pack("<I", total))) & 0xFF


def packets(datagram: bytes):
    """The whole data payloads of the packets in one datagram."""
    rest = datagram
    while len(rest) >= 10 and rest[:2] == b"\x11\x11":
        start = len(datagram) - len(rest)
        kind, flags = rest[2] & 7, rest[2] >> 3
        at = 10
        fragment = 0
        if kind in (0, 1):
            at += 4
        elif kind == 2:
            fragment = rest[at]
            at += 1
        if flags & 0x8:
            (size,) = struct.unpack_from("<H", rest, at)
            at += 2
        else:
            size = len(rest) - at - 1
        if size < 0 or at + size + 1 > len(rest):
            return
        payload = rest[at : at + size]
        length = at + size
        if checksum(datagram[start : start + length]) != rest[length]:
            return
        if kind == 2 and not flags & 0x1 and fragment == 0:
            yield payload
        rest = rest[length + 1 :]


def events(payload: bytes):
    """(kind, header, body) for each event message in one bundle."""
    if len(payload) < 5:
        return
    (size,) = struct.unpack_from("<I", payload)
    if size + 5 != len(payload) or payload[4] != 0x0F:
        return
    at = 5
    while at + 4 <= len(payload):
        (length,) = struct.unpack_from("<I", payload, at)
        at += 4
        if length == 0 or at + length > len(payload):
            return
        message = payload[at : at + length]
        at += length
        if len(message) >= 20 and message[0] == 0x0A:
            header, body = message[:20], message[20:]
            if struct.unpack_from("<H", header, 18)[0] == len(body):
                yield header[17], header, body


def overlay_lines(path: str, wanted: tuple[str, ...]) -> list[tuple[str, str]]:
    """(time of day, text) of the overlay log's lines that mention any of `wanted`."""
    out = []
    for line in open(path, encoding="utf-8", errors="replace"):
        time, _, text = line.rstrip("\n").partition(" ")
        if len(time) == 12 and time[2] == ":" and any(word in text for word in wanted):
            out.append((time, text))
    return out


def print_events(entries: list[LogEntry], overlay: str | None) -> None:
    """Every race event the game sent, once each, beside the overlay's track
    section changes, by local time of day."""
    rows: list[tuple[str, str]] = []
    seen: set[bytes] = set()
    for entry in entries:
        if entry.direction != 0:
            continue
        for payload in packets(entry.payload):
            for kind, header, body in events(payload):
                key = bytes([kind]) + body
                if key in seen:  # games resend events; the header differs per copy
                    continue
                seen.add(key)
                words = " ".join(f"{w:08x}" for w in struct.unpack_from(f"<{len(body) // 4}I", body))
                name = EVENT_NAMES.get(kind, f"0x{kind:02x}")
                rows.append((entry.clock(), f"{name:10} {words}  rva 0x{entry.caller:08x}"))
    if overlay:
        rows += [(time, f"overlay    {text}") for time, text in overlay_lines(overlay, ("track section", "race "))]
    for time, text in sorted(rows):
        print(time, text)


def read_race(path: str) -> list[RaceEntry]:
    data = open(path, "rb").read()
    if not data.startswith(RACE_MAGIC):
        raise ValueError(f"{path}: not a race file")
    # Then u32 version (1), u32 match id, u32 player count and a u32 PID each,
    # as src/racetunnel.rs writes them.
    version, _match_id, players = struct.unpack_from("<III", data, len(RACE_MAGIC))
    if version != 1:
        raise ValueError(f"{path}: unsupported race file version {version}")
    offset = len(RACE_MAGIC) + 12 + 4 * players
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
    parser.add_argument("--events", action="store_true",
                        help="list the race events the game sent (power plays, wrecks, takedowns)")
    parser.add_argument("--overlay", help="with --events: the overlay's overlay.log, for its track section changes")
    args = parser.parse_args()

    entries = read_log(args.log)
    if args.events:
        print_events(entries, args.overlay)
        return 0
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
