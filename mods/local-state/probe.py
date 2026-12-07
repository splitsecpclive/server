"""Capture the game's own car state from memory, not from packets.

The relay already records every datagram. This tool reads the game process
instead, so the telemetry model can be checked against the numbers the game
itself works with, before anything is quantised into a 29-byte car update.

How it finds the state
----------------------

A car update carries a tile-local position: three half floats plus the tile's
`place` and `extra`. The absolute world position is

    world = tile_origin(place, extra) + (x, y, z)

in the track model's frame. Known tiles come from a track model (`--model`,
either the generated `downtown.ts` or the JSON used while building it) and the
model-to-game transform comes from the collision-mesh alignment
(`--scale/--dx/--dy/--dz`). The tool tails the telemetry logger's binary file
for the game's own datagrams, decodes each car update, and asks `memscan` to
find a float triple at that absolute position in the game's memory. A candidate
that keeps matching the same car object across several datagrams is the car's
state struct; from then on its raw floats are sampled at a high rate on the
shared performance counter, so they line up with the datagrams exactly.

    python probe.py --race match-87.race --model downtown.ts      # offline check
    python probe.py --pid 1234 --log telemetry-1234.bin --model downtown.ts --out state.csv

The offline mode needs no game and no scanner; it decodes a server replay and
prints how far the reconstructed positions sit from the model's centreline.

Reading memory needs no injected agent: `memscan` calls `ReadProcessMemory`,
which is also why the scan is fast enough to be useful over a 700 MB process.
The telemetry logger only has to be loaded; see `../telemetry-log`.
"""

from __future__ import annotations

import argparse
import collections
import csv
import math
import os
import re
import struct
import subprocess
import sys
import time

import carstate

# ---------------------------------------------------------------------------
# Track model and frame

NUMBER = r"-?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?"

TILE_FIELDS = {"place", "extra", "tx", "ty", "tz"}
POINT_FIELDS = {"x", "y", "z", "width"}
ENTRY_RE = re.compile(r"\{([^{}]*)\}")
FIELD_RE = re.compile(r'"?([A-Za-z_]\w*)"?\s*:\s*(-?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)')


def load_model(path: str):
    """Tiles by (place, extra) and the centreline, from a .ts or .json model.

    Field order differs between the generated files (`tx, tz, ty` in the base
    model, `tx, ty, tz` in the extras), so the fields are parsed by name.
    """
    text = open(path, encoding="utf-8").read()
    tiles = {}
    centreline = []
    for block in ENTRY_RE.findall(text):
        fields = {key: float(value) for key, value in FIELD_RE.findall(block)}
        if TILE_FIELDS <= fields.keys():
            tiles[(int(fields["place"]), int(fields["extra"]))] = (
                fields["tx"], fields["ty"], fields["tz"])
        elif POINT_FIELDS <= fields.keys():
            centreline.append((fields["x"], fields["y"], fields["z"], fields["width"]))
    return tiles, centreline

# Downtown: the website's model is in the game's own frame up to a shift,
# since derive_tiles.py solves the tiles with each car's motion (before that
# the model was shrunk and needed a scale of 1.25). Packets only measure
# differences, so the shift was taken once from the game's track nodes
# (median over 283 tiles, 0.3 m residual).
DOWNTOWN = {"scale": 1.0, "dx": -1506.70, "dy": 8.89, "dz": 332.08}


class Frame:
    """The model-to-game transform."""

    def __init__(self, scale: float, dx: float, dy: float, dz: float):
        self.scale = scale
        self.dx = dx
        self.dy = dy
        self.dz = dz

    def game(self, model_xyz):
        mx, my, mz = model_xyz
        return (
            self.scale * mx + self.dx,
            self.scale * my + self.dy,
            self.scale * mz + self.dz,
        )

    def model(self, game_xyz):
        gx, gy, gz = game_xyz
        return (
            (gx - self.dx) / self.scale,
            (gy - self.dy) / self.scale,
            (gz - self.dz) / self.scale,
        )


def default_extras(model_path: str):
    """The generated extras file next to a model, when it exists."""
    candidate = os.path.join(os.path.dirname(os.path.abspath(model_path)),
                             "downtownExtras.ts")
    return candidate if os.path.exists(candidate) else None


def load_tiles(model_path: str, extras_path: str | None = None):
    tiles, centreline = load_model(model_path)
    if extras_path:
        extra_tiles, _ = load_model(extras_path)
        tiles.update(extra_tiles)
    return tiles, centreline


# ---------------------------------------------------------------------------
# Packet decoding (same shape as docs/race-protocol.md and race_to_csv.py)

REPLAY_MAGIC = b"SSRACE1\0"


def split_packet(rest: bytes):
    if len(rest) < 10 or rest[:2] != b"\x11\x11":
        return None
    head = rest[:10]
    rest = rest[10:]
    kind = head[2] & 7
    flags = head[2] >> 3
    fragment = 0
    if kind in (0, 1):
        if len(rest) < 4:
            return None
        rest = rest[4:]
    elif kind == 2:
        if len(rest) < 1:
            return None
        fragment = rest[0]
        rest = rest[1:]
    else:
        return None
    if flags & 0x8:
        if len(rest) < 2:
            return None
        size = struct.unpack_from("<H", rest, 0)[0]
        rest = rest[2:]
    else:
        size = len(rest) - 1
    if len(rest) < size + 1:
        return None
    payload = rest[:size]
    rest = rest[size + 1:]
    complete = kind == 2 and (flags & 1) == 0 and fragment == 0
    return (payload if complete else None), rest


def messages(payload: bytes):
    if len(payload) < 5:
        return
    size = struct.unpack_from("<I", payload, 0)[0]
    if size + 5 != len(payload) or payload[4] != 0x0F:
        return
    data = payload[5:]
    while len(data) >= 4:
        length = struct.unpack_from("<I", data, 0)[0]
        if length == 0 or length > len(data) - 4:
            return
        yield data[4:4 + length]
        data = data[4 + length:]


def datagram_frames(datagram: bytes):
    """Every complete car update in one UDP datagram."""
    out = []
    rest = datagram
    while rest:
        split = split_packet(rest)
        if not split:
            break
        payload, rest = split
        if payload is None:
            continue
        for message in messages(payload):
            if len(message) >= 29 and message[0] == 0x02 and message[5] == 0x01:
                state = message[6:29]
                x, y, z = (struct.unpack_from("<e", state, offset)[0] for offset in (0, 2, 4))
                decoded = carstate.decode(state)
                out.append(
                    {
                        "object": struct.unpack_from("<I", message, 1)[0],
                        "x": x,
                        "y": y,
                        "z": z,
                        "clock": struct.unpack_from("<H", state, 18)[0],
                        "steering": state[20],
                        "place": state[21],
                        "extra": state[22],
                        "velocity": decoded["velocity"],
                        "angular_velocity": decoded["angular_velocity"],
                        "speed": decoded["speed"],
                        "orientation": decoded["orientation"],
                        "accelerate": decoded["accelerate"],
                        "brake": decoded["brake"],
                    }
                )
    return out


def race_datagrams(path: str):
    data = open(path, "rb").read()
    if len(data) < 20 or data[:8] != REPLAY_MAGIC:
        raise SystemExit(f"{path}: not a replay file")
    version, match, count = struct.unpack_from("<III", data, 8)
    if version != 1:
        raise SystemExit(f"{path}: unsupported replay version {version}")
    position = 20 + 4 * count
    while position + 10 <= len(data):
        time_ms, sender, length = struct.unpack_from("<IIH", data, position)
        end = position + 10 + length
        if end > len(data):
            break
        yield time_ms, sender, data[position + 10:end]
        position = end


# ---------------------------------------------------------------------------
# The telemetry logger's binary log

LOG_MAGIC = 0x4D4C5453
LOG_HEADER_V1 = struct.Struct("<IHHQII")
LOG_HEADER_V2 = struct.Struct("<IHHQIII")
LOG_RECORD_V1 = struct.Struct("<QiIIBBH4I")
LOG_RECORD_V2 = struct.Struct("<QiIIBBH4II")


class LogTail:
    """New datagrams from the logger's append-only file."""

    def __init__(self, path: str, at_end: bool = True):
        self.path = path
        self.at_end = at_end
        self.handle = None
        self.frequency = None
        self.image_base = 0
        self.record = None
        self.header_size = 0
        self.next_offset = 0
        self.buffer = b""

    def read_new(self):
        if not os.path.exists(self.path):
            return []
        if self.handle is None:
            self.handle = open(self.path, "rb")
            header = self.handle.read(32)
            if len(header) < LOG_HEADER_V1.size:
                return []
            magic, version, header_size, frequency, _pid, _max = LOG_HEADER_V1.unpack_from(header)
            if magic != LOG_MAGIC:
                raise SystemExit(f"{self.path}: not a telemetry log")
            if version == 2:
                header_struct = LOG_HEADER_V2
                self.record = LOG_RECORD_V2
                fields = header_struct.unpack_from(header)
                self.image_base = fields[6]
            elif version == 1:
                self.record = LOG_RECORD_V1
            else:
                raise SystemExit(f"{self.path}: unsupported log version {version}")
            self.frequency = frequency
            self.header_size = header_size
            self.next_offset = os.path.getsize(self.path) if self.at_end else header_size
        size = os.path.getsize(self.path)
        if size < self.next_offset:
            # The game restarted and recreated the file.
            self.next_offset = self.header_size
            self.buffer = b""
        if size > self.next_offset:
            self.handle.seek(self.next_offset)
            self.buffer += self.handle.read(size - self.next_offset)
            self.next_offset = size
        records = []
        while len(self.buffer) >= self.record.size:
            fields = self.record.unpack_from(self.buffer)
            length = fields[2]
            end = self.record.size + length
            if len(self.buffer) < end:
                break
            records.append(
                {
                    "qpc": fields[0],
                    "direction": fields[4],
                    "payload": self.buffer[self.record.size:end],
                }
            )
            self.buffer = self.buffer[end:]
        return records

    def close(self):
        if self.handle:
            self.handle.close()
            self.handle = None


# ---------------------------------------------------------------------------
# The native memory scanner

class Scanner:
    """Line protocol to memscan (scanner/src/main.rs)."""

    def __init__(self, executable: str, pid: int):
        self.process = subprocess.Popen(
            [executable, str(pid)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        greeting = self.process.stdout.readline().strip()
        words = greeting.split()
        if len(words) != 5 or words[0] != "ok" or words[1] != "pid":
            stderr = self.process.stderr.read()
            raise SystemExit(f"memscan failed to attach: {greeting} {stderr}")
        self.frequency = int(words[4])

    def _send(self, line: str):
        self.process.stdin.write(line + "\n")
        self.process.stdin.flush()

    def _reply(self):
        lines = []
        while True:
            line = self.process.stdout.readline()
            if not line:
                raise SystemExit("memscan exited")
            line = line.strip()
            if line.startswith("ok"):
                return lines
            if line.startswith("error"):
                raise SystemExit(f"memscan: {line}")
            lines.append(line)

    def scan(self, x: float, y: float, z: float, tolerance: float, freeze: bool = False,
             max_hits: int = 4096):
        command = f"scan {x} {y} {z} {tolerance}"
        if freeze:
            command += " freeze"
        if max_hits != 4096:
            command += f" {max_hits}"
        self._send(command)
        hits = []
        for line in self._reply():
            words = line.split()
            if words[0] == "hit":
                hits.append(
                    (int(words[1], 16), float(words[2]), float(words[3]), float(words[4]))
                )
        return hits

    def read(self, addresses):
        if not addresses:
            return 0, []
        self._send("read " + ",".join(f"{address:x}" for address in addresses))
        values = []
        qpc = 0
        for line in self._reply():
            words = line.split()
            if words[0] == "val":
                qpc = int(words[5])
                values.append((int(words[1], 16), float(words[2]), float(words[3]), float(words[4])))
        return qpc, values

    def find(self, needle: bytes):
        self._send("find " + needle.hex())
        hits = []
        for line in self._reply():
            words = line.split()
            if words[0] == "at":
                hits.append(int(words[1], 16))
        return hits

    def peek(self, address: int, length: int):
        self._send(f"peek {address:x} {length}")
        data = b""
        for line in self._reply():
            words = line.split()
            if words[0] == "hex":
                data = bytes.fromhex(words[1])
        return data

    def close(self):
        try:
            self._send("quit")
        except Exception:
            pass
        try:
            self.process.wait(timeout=2)
        except Exception:
            self.process.kill()


# ---------------------------------------------------------------------------
# Live capture

class GameProbe:
    def __init__(self, pid, log_path, model_path, frame, tolerance, scan_tolerance,
                 out_path, dump_path, scanner_path, verbose, at_end=True, freeze=False,
                 extras_path=None):
        self.frame = frame
        self.tiles, _centreline = load_tiles(model_path, extras_path)
        self.tolerance = tolerance
        self.scan_tolerance = scan_tolerance
        self.out_path = out_path
        self.dump_path = dump_path
        self.verbose = verbose

        self.scanner = Scanner(scanner_path, pid)
        self.tail = LogTail(log_path, at_end=at_end)
        print(f"scanner ready; performance counter {self.scanner.frequency:,.0f} Hz; "
              f"waiting for {log_path}")

        self.candidates = {}  # address -> {"object": id, "votes": n}
        self.locked = {}      # address -> car object id
        self.latest = {}      # car object -> {"point": (x,y,z), ...}
        self.previous = {}    # car object -> (last point, last qpc)
        self.frame_point = {}
        self.frame_qpc = {}
        self.scan_seconds = 0.5
        self.freeze = freeze
        self.frames = 0
        self.samples = 0
        self.records = 0
        self.scan_budget = 6
        self.next_scan = 0.0
        self.next_sample = 0.0
        self.scan_index = 0

        self.handle = None
        self.writer = None
        if out_path:
            self.handle = open(out_path, "w", newline="")
            self.writer = csv.writer(self.handle)
            self.writer.writerow([
                "qpc", "seconds", "address", "object",
                "x", "y", "z",
                "pred_x", "pred_y", "pred_z",
                "pred_place", "pred_extra", "pred_clock",
            ])

    # -- geometry ----------------------------------------------------------

    def predicted(self, car):
        tile = self.tiles.get((car["place"], car["extra"]))
        if tile is None:
            return None
        return self.frame.game((tile[0] + car["x"], tile[1] + car["y"], tile[2] + car["z"]))

    def describe_address(self, address):
        if self.tail.image_base and self.tail.image_base <= address < self.tail.image_base + 0xE00000:
            return f"SplitSecond+0x{address - self.tail.image_base:x}"
        return hex(address)

    # -- packets -----------------------------------------------------------

    def handle_datagram(self, payload, qpc):
        frames = []
        for car in datagram_frames(payload):
            if car["place"] == 255:
                continue
            if not all(math.isfinite(car[axis]) for axis in ("x", "y", "z")):
                continue
            point = self.predicted(car)
            if point is None:
                continue
            self.frames += 1
            self.previous[car["object"]] = (
                self.frame_point.get(car["object"]),
                self.frame_qpc.get(car["object"]),
            )
            self.frame_point[car["object"]] = point
            self.frame_qpc[car["object"]] = qpc
            self.latest[car["object"]] = {
                "point": point,
                "place": car["place"],
                "extra": car["extra"],
                "clock": car["clock"],
            }
            frames.append((car, point))
        if not frames:
            return

        if self.candidates:
            self.verify(frames)
        if self.scan_budget > 0 and time.monotonic() >= self.next_scan:
            self.scan_one(frames)
            self.next_scan = time.monotonic() + 0.8

    def verify(self, frames):
        points = {car["object"]: point for car, point in frames}
        _qpc, values = self.scanner.read(list(self.candidates))
        for address, x, y, z in values:
            state = self.candidates.get(address)
            if state is None:
                continue
            point = points.get(state["object"])
            if point is None:
                continue
            # Compare x/z only: the game's y sits about 2 m above the packet's
            # predicted y, while the horizontal position is the car's identity.
            if math.hypot(x - point[0], z - point[2]) <= self.tolerance:
                state["votes"] += 1
                if state["votes"] >= 3:
                    self.lock(address, state["object"])
            else:
                state["votes"] = 0

    def scan_one(self, frames):
        car, point = frames[self.scan_index % len(frames)]
        self.scan_index += 1
        qpc = self.frame_qpc.get(car["object"], 0)
        previous = self.previous.get(car["object"])
        delay = 0.0 if self.freeze else self.scan_seconds / 2.0
        if previous is not None and previous[0] is not None and delay > 0 and self.tail.frequency:
            seconds = (qpc - previous[1]) / self.tail.frequency
            if 0.0 < seconds < 1.0:
                speed_x = (point[0] - previous[0][0]) / seconds
                speed_z = (point[2] - previous[0][2]) / seconds
                point = (point[0] + speed_x * delay, point[1], point[2] + speed_z * delay)
        try:
            # Freeze is optional: it makes the scan exact but hitches the game
            # for ~0.5 s. Without it, the target is extrapolated to the middle
            # of the scan using the last two updates.
            started = time.monotonic()
            hits = self.scanner.scan(point[0], point[1], point[2],
                                     self.scan_tolerance, freeze=self.freeze)
            self.scan_seconds = 0.7 * self.scan_seconds + 0.3 * (time.monotonic() - started)
        except SystemExit:
            raise
        except Exception as error:
            print("scan failed:", error, file=sys.stderr)
            self.scan_budget = 0
            return
        self.scan_budget -= 1
        # Keep only the nearest hits. A wide box finds thousands, and reading
        # all of them back on every datagram would stall verification.
        hits.sort(key=lambda hit: math.hypot(hit[1] - point[0], hit[3] - point[2]))
        hits = hits[:256]
        if self.verbose or hits:
            print(f"scan {point[0]:9.1f} {point[1]:7.1f} {point[2]:9.1f} "
                  f"({car['place']}:{car['extra']}): {len(hits)} near hit(s)")
        for address, x, y, z in hits:
            if address not in self.locked:
                self.candidates.setdefault(address, {"object": car["object"], "votes": 0})
        if len(self.candidates) > 1500:
            for address, state in list(self.candidates.items()):
                if state["votes"] == 0:
                    del self.candidates[address]
                if len(self.candidates) <= 1000:
                    break

    def lock(self, address, car_object):
        self.locked[address] = car_object
        del self.candidates[address]
        where = self.describe_address(address)
        print(f"locked {where} as car object {car_object}")
        if self.dump_path:
            self.dump(address)

    # -- sampling ----------------------------------------------------------

    def sample(self):
        if not self.locked:
            return
        qpc, values = self.scanner.read(list(self.locked))
        if not values:
            return
        seconds = qpc / self.scanner.frequency
        for address, x, y, z in values:
            car_object = self.locked[address]
            latest = self.latest.get(car_object)
            row = [qpc, f"{seconds:.6f}", hex(address), car_object, x, y, z]
            if latest:
                row += [f"{latest['point'][0]:.3f}", f"{latest['point'][1]:.3f}",
                        f"{latest['point'][2]:.3f}", latest["place"], latest["extra"],
                        latest["clock"]]
            else:
                row += ["", "", "", "", "", ""]
            self.writer.writerow(row)
            self.samples += 1

    def dump(self, address):
        data = self.scanner.peek(address, 256)
        if not data:
            return
        with open(self.dump_path, "a", encoding="utf-8") as handle:
            handle.write(f"# {address:#x} 256 bytes around the position triple\n")
            handle.write("hex: " + data.hex() + "\n")
            handle.write("offset  float            uint\n")
            for offset in range(0, len(data) - 3, 4):
                value = struct.unpack_from("<f", data, offset)[0]
                integer = struct.unpack_from("<I", data, offset)[0]
                handle.write(f"{offset:6d}  {value:14.6g}  {integer:10d}\n")
        print(f"dumped {len(data)} bytes around {address:#x} to {self.dump_path}")

    # -- loop --------------------------------------------------------------

    def run(self, seconds=None):
        deadline = None if seconds is None else time.monotonic() + seconds
        last_status = time.monotonic()
        try:
            while True:
                now = time.monotonic()
                if deadline is not None and now >= deadline:
                    break
                records = self.tail.read_new()
                for record in records:
                    if record["direction"] == 0:
                        self.records += 1
                        self.handle_datagram(record["payload"], record["qpc"])
                if self.locked and now >= self.next_sample:
                    self.sample()
                    self.next_sample = now + 0.02
                if self.writer is not None:
                    self.handle.flush()
                if now - last_status >= 10.0:
                    print(f"{self.records} datagrams, {self.frames} car updates, "
                          f"{len(self.candidates)} candidates, {len(self.locked)} locked, "
                          f"{self.samples} samples")
                    last_status = now
                time.sleep(0.004)
        except KeyboardInterrupt:
            print("stopping")
        finally:
            if self.handle:
                self.handle.close()
            self.tail.close()
            self.scanner.close()


# ---------------------------------------------------------------------------
# Offline check

def segment_distance(point, start, end):
    px, py, pz = point
    ax, ay, az = start[:3]
    bx, by, bz = end[:3]
    ux, uy, uz = bx - ax, by - ay, bz - az
    length = ux * ux + uy * uy + uz * uz
    if length <= 1e-12:
        return math.dist(point, start[:3])
    t = ((px - ax) * ux + (py - ay) * uy + (pz - az) * uz) / length
    t = 0.0 if t < 0.0 else 1.0 if t > 1.0 else t
    return math.dist(point, (ax + t * ux, ay + t * uy, az + t * uz))


def polyline_distance(point, line):
    return min(
        (segment_distance(point, line[index], line[index + 1]) for index in range(len(line) - 1)),
        default=math.inf,
    )


def offline(path: str, model_path: str, extras_path=None):
    tiles, centreline = load_tiles(model_path, extras_path)
    counts = collections.Counter()
    distances = []
    unknown = collections.Counter()
    for time_ms, sender, datagram in race_datagrams(path):
        for car in datagram_frames(datagram):
            if car["place"] == 255:
                continue
            if not all(math.isfinite(car[axis]) for axis in ("x", "y", "z")):
                continue
            counts[sender] += 1
            tile = tiles.get((car["place"], car["extra"]))
            if tile is None:
                unknown[(car["place"], car["extra"])] += 1
                continue
            model_point = (tile[0] + car["x"], tile[1] + car["y"], tile[2] + car["z"])
            nearest = polyline_distance(model_point, centreline)
            if math.isfinite(nearest):
                distances.append(nearest)
    ordered = sorted(distances)
    print(f"{sum(counts.values())} car updates from {len(counts)} senders")
    print(f"tiles: {len(tiles)} known; {sum(unknown.values())} updates on unknown tiles")
    if unknown:
        print("  unknown:", ", ".join(f"{p}:{e} x{n}" for (p, e), n in unknown.most_common(8)))
    if ordered:
        print(f"distance to centreline in the model frame: median {ordered[len(ordered)//2]:.2f} m, "
              f"p10 {ordered[len(ordered)//10]:.2f}, p90 {ordered[9*len(ordered)//10]:.2f}")
        within = sum(1 for value in ordered if value <= 12.0)
        print(f"  within 12 m (a lane either side): {within}/{len(ordered)} "
              f"({100.0 * within / len(ordered):.0f}%)")


def default_scanner():
    here = os.path.dirname(os.path.abspath(__file__))
    return os.path.join(here, "scanner", "target", "release", "memscan.exe")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--race", help="replay to decode offline and check against the model")
    parser.add_argument("--pid", type=int, help="game process id to read")
    parser.add_argument("--log", help="telemetry-<pid>.bin written by the logger")
    parser.add_argument("--model", required=True, help="track model (.ts or .json)")
    parser.add_argument("--extras",
                        help="route-switch tiles to merge (default: downtownExtras.ts next to the model)")
    parser.add_argument("--out", help="CSV for the sampled local state")
    parser.add_argument("--dump", help="write 256 bytes around each locked address")
    parser.add_argument("--scanner", default=default_scanner(), help="memscan executable")
    parser.add_argument("--tolerance", type=float, default=12.0,
                        help="metres a locked triple may differ from the packet prediction")
    parser.add_argument("--scan-tolerance", type=float, default=15.0,
                        help="metres the frozen initial scan allows (covers one update of movement)")
    parser.add_argument("--seconds", type=float, help="stop after this many seconds")
    parser.add_argument("--from-start", action="store_true",
                        help="read the whole log instead of starting at its end")
    parser.add_argument("--freeze", action="store_true",
                        help="suspend the game during each initial scan (exact, but hitches)")
    parser.add_argument("--scale", type=float, default=DOWNTOWN["scale"])
    parser.add_argument("--dx", type=float, default=DOWNTOWN["dx"])
    parser.add_argument("--dy", type=float, default=DOWNTOWN["dy"])
    parser.add_argument("--dz", type=float, default=DOWNTOWN["dz"])
    parser.add_argument("--verbose", "-v", action="store_true")
    args = parser.parse_args()

    extras = args.extras or default_extras(args.model)
    if args.race:
        offline(args.race, args.model, extras)
        return 0
    if not args.pid or not args.log:
        parser.error("--pid and --log are required unless --race is used")

    frame = Frame(args.scale, args.dx, args.dy, args.dz)
    probe = GameProbe(args.pid, args.log, args.model, frame, args.tolerance,
                      args.scan_tolerance, args.out, args.dump, args.scanner,
                      args.verbose, at_end=not args.from_start, freeze=args.freeze,
                      extras_path=extras)
    probe.run(args.seconds)
    return 0


if __name__ == "__main__":
    sys.exit(main())
