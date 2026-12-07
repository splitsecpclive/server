"""Watch a race for places where the website's track model disagrees with the
game, and log what would correct them.

    python sentinel.py --pid <game pid> --log <telemetry-PID.bin>
                       [--model downtown.ts] [--out sentinel]

The truth comes from the game itself. Every car update gives a track node
index and the car's offset from that node (race-protocol.md); the game's AI
track graph gives every node's origin (game-internals.md, "AI track graph").
Node origin + offset is the car's exact world position, which the sentinel
also checks against the car's position in memory.

The website places the same update at tile[node] + offset (track-
reconstruction.md) in its model frame, which probe.DOWNTOWN maps to the game.
For every update the sentinel compares the two, and for each node it keeps
the tile that would have been right with the website's formula:

    fix_unscaled  = model(truth) - offset

Before the rebuild (web/scripts/solve_tiles.py) the model frame was scaled by
1.25, so no tile made "tile + offset" exact and the implied tile varied within
a node; with the frame now a pure shift the two fixes agree:

    fix_scaled    = model(node origin)

which is what tiles_from_game.json lists for every node.

Output, in --out (default ./sentinel):
    events.jsonl       one line per mismatch (tile_mismatch, elevation_mismatch,
                       off_model_road, missing_tile, memory_disagrees), at
                       most one per kind and node per 5 s
    corrections.json   per node seen: current tile, game origin, both fixes,
                       the spread of fix_unscaled, xz and elevation errors;
                       rewritten every 10 s and on exit
    tiles_from_game.json  every node of the game's track graph as a tile in
                       the model frame (model(node origin)), with its width
"""
import argparse
import json
import math
import os
import statistics
import struct
import time

import carmem
import probe

DEFAULT_MODEL = "D:/Git/splitsecpclive/web/resources/js/lib/tracks/downtown.ts"

TRACK_LINKS = 0x00D7083C
TRACK_NODES = 0x00D70840
NODE_VTABLE = 0x00C64E3C
LINK_VTABLE = 0x00C64E14

POSITION_TOLERANCE = 3.0  # metres, in xz, between the website's placement and the truth
ELEVATION_TOLERANCE = 2.0  # metres, in y
MEMORY_TOLERANCE = 6.0  # metres plus 0.3 s of travel, packet vs memory
EVENT_INTERVAL = 5.0


def read_graph(memory: carmem.CarMemory):
    """[(origin, width)] by node index, and [(from, to)] links; empty if none."""
    word, scanner = memory.word, memory.scanner
    base = word(TRACK_NODES)
    nodes = []
    for index in range(4096):
        entry = base + 12 * index if base else 0
        if not entry or word(entry) != NODE_VTABLE or word(entry + 8) != index:
            break
        data = scanner.peek(word(entry + 4), 0x44)
        if len(data) < 0x44:
            break
        nodes.append((struct.unpack_from("<3f", data, 0x10), struct.unpack_from("<f", data, 0x40)[0]))
    links = []
    link_base = word(TRACK_LINKS)
    for index in range(4096):
        entry = link_base + 12 * index if link_base else 0
        if not entry or word(entry) != LINK_VTABLE or word(entry + 8) != index:
            break
        data = word(entry + 4)
        a, b = word(data), word(data + 4)
        if a and b:
            links.append(((a - base) // 12, (b - base) // 12))
    return nodes, links


def nearest_on_polyline(point, line):
    """(distance in xz, index of the segment start, lateral side) to a closed line."""
    best = (math.inf, 0)
    for index, a in enumerate(line):
        b = line[(index + 1) % len(line)]
        dx, dz = b[0] - a[0], b[2] - a[2]
        length2 = dx * dx + dz * dz or 1.0
        t = max(0.0, min(1.0, ((point[0] - a[0]) * dx + (point[2] - a[2]) * dz) / length2))
        distance = math.hypot(point[0] - a[0] - t * dx, point[2] - a[2] - t * dz)
        if distance < best[0]:
            best = (distance, index)
    return best


class Sentinel:
    def __init__(self, args):
        self.args = args
        self.tiles, self.centreline = probe.load_tiles(args.model, probe.default_extras(args.model))
        d = probe.DOWNTOWN
        self.frame = probe.Frame(d["scale"], d["dx"], d["dy"], d["dz"])
        self.game_line = [self.frame.game(p[:3]) for p in self.centreline]
        self.widths = [p[3] * self.frame.scale for p in self.centreline]
        self.scanner = probe.Scanner(args.scanner, args.pid)
        self.memory = carmem.CarMemory(self.scanner)
        self.nodes, self.links = [], []
        self.graph_time = 0.0
        self.per_node = {}  # node -> {"unscaled": [...], "scaled": [...], "errors": [...]}
        self.last_event = {}
        self.counts = {"updates": 0, "matched": 0, "mismatches": 0, "off_model_road": 0,
                       "missing_tile": 0, "memory_disagrees": 0}
        os.makedirs(args.out, exist_ok=True)
        self.events = open(os.path.join(args.out, "events.jsonl"), "a", encoding="utf-8")

    def close(self):
        self.write_corrections()
        self.events.close()
        self.scanner.close()

    def event(self, kind, node, **fields):
        key = (kind, node)
        now = time.time()
        if now - self.last_event.get(key, 0.0) < EVENT_INTERVAL:
            return
        self.last_event[key] = now
        record = {"time": time.strftime("%H:%M:%S"), "kind": kind, "node": node, **fields}
        self.events.write(json.dumps(record) + "\n")
        self.events.flush()
        print(json.dumps(record))

    def refresh_graph(self):
        if time.time() - self.graph_time < 5.0:
            return
        self.graph_time = time.time()
        nodes, links = read_graph(self.memory)
        if nodes and (len(nodes) != len(self.nodes) or nodes[0] != self.nodes[0]):
            print(f"game track graph: {len(nodes)} nodes, {len(links)} links")
            if len(nodes) != 310:
                print("warning: not Downtown's 310 nodes; the model and its frame are Downtown's")
        self.nodes, self.links = nodes, links

    def check(self, car, cars_in_memory):
        node = car["place"] | car["extra"] << 8
        if node >= len(self.nodes):
            return
        self.counts["updates"] += 1
        origin, width = self.nodes[node]
        offset = (car["x"], car["y"], car["z"])
        truth = tuple(o + d for o, d in zip(origin, offset))

        # 1. The decoding: node origin + offset against the car in memory.
        speed = car["speed"] if math.isfinite(car["speed"]) else 0.0
        if cars_in_memory:
            nearest = min(math.dist(truth, p) for p in cars_in_memory)
            if nearest <= MEMORY_TOLERANCE + 0.3 * speed:
                self.counts["matched"] += 1
            else:
                self.counts["memory_disagrees"] += 1
                self.event("memory_disagrees", node, truth=truth, nearest_car_in_memory_m=round(nearest, 2),
                           speed=round(speed, 1), note="node origin + offset is not near any car in memory")

        # 2. The website's placement of the same update.
        key = (car["place"], car["extra"])
        model_truth = self.frame.model(truth)
        fix_unscaled = tuple(m - d for m, d in zip(model_truth, offset))
        fix_scaled = self.frame.model(origin)
        stats = self.per_node.setdefault(node, {"unscaled": [], "scaled": [], "errors": [], "y_errors": [],
                                                "road_y_errors": [], "key": key})
        stats["unscaled"].append(fix_unscaled)
        stats["scaled"].append(fix_scaled)
        tile = self.tiles.get(key)
        if tile is None:
            self.counts["missing_tile"] += 1
            self.event("missing_tile", node, place=key[0], extra=key[1], game_origin=origin,
                       suggested_tile_unscaled=fix_unscaled, suggested_tile_scaled=fix_scaled)
        else:
            placed = self.frame.game(tuple(t + d for t, d in zip(tile, offset)))
            error = math.dist(placed[0::2], truth[0::2])
            y_error = placed[1] - truth[1]
            stats["errors"].append(error)
            stats["y_errors"].append(y_error)
            if abs(y_error) > ELEVATION_TOLERANCE:
                self.event("elevation_mismatch", node, place=key[0], extra=key[1], y_error_m=round(y_error, 2),
                           website_y=round(placed[1], 2), truth_y=round(truth[1], 2), current_tile=tile,
                           suggested_tile_unscaled=fix_unscaled, suggested_tile_scaled=fix_scaled,
                           note="the website places this update higher (+) or lower (-) than the game")
            if error > POSITION_TOLERANCE:
                self.counts["mismatches"] += 1
                self.event("tile_mismatch", node, place=key[0], extra=key[1], error_m=round(error, 2),
                           website_places_at=placed, truth=truth, current_tile=tile,
                           suggested_tile_unscaled=fix_unscaled, suggested_tile_scaled=fix_scaled,
                           offset=offset)

        # 3. The website's road outline at the car's true position.
        distance, segment = nearest_on_polyline(truth, self.game_line)
        half = self.widths[segment] / 2
        a, b = self.game_line[segment], self.game_line[(segment + 1) % len(self.game_line)]
        dx, dz = b[0] - a[0], b[2] - a[2]
        t = max(0.0, min(1.0, ((truth[0] - a[0]) * dx + (truth[2] - a[2]) * dz) / (dx * dx + dz * dz or 1.0)))
        road_y_error = a[1] + (b[1] - a[1]) * t - truth[1]
        stats["road_y_errors"].append(road_y_error)
        if distance <= half + 2.0 and abs(road_y_error) > ELEVATION_TOLERANCE + 1.0:
            # The car's own height above the road is about a metre at most.
            self.event("road_elevation_mismatch", node, centreline_index=segment,
                       model_road_y=round(a[1] + (b[1] - a[1]) * t, 2), car_y=round(truth[1], 2),
                       y_error_m=round(road_y_error, 2), game_node_y=round(origin[1], 2),
                       suggested_centreline_y_model=round(self.frame.model(origin)[1], 3),
                       note="the model's road is higher (+) or lower (-) than the car driving on it")
        if distance > half + 2.0:
            self.counts["off_model_road"] += 1
            self.event("off_model_road", node, centreline_index=segment, distance_m=round(distance, 2),
                       model_half_width_m=round(half, 2), game_road_width_m=round(width, 2), truth=truth,
                       suggested_centreline_point=self.frame.model(origin),
                       note="the car is on the game's road but outside the model's")

    def write_corrections(self):
        out = []
        for node, stats in sorted(self.per_node.items()):
            origin, width = self.nodes[node] if node < len(self.nodes) else (None, None)

            def summary(values):
                centre = tuple(statistics.median(v[k] for v in values) for k in range(3))
                spread = statistics.median(math.dist(v, centre) for v in values)
                return [round(c, 3) for c in centre], round(spread, 3)

            unscaled, spread_unscaled = summary(stats["unscaled"])
            scaled, _ = summary(stats["scaled"])
            tile = self.tiles.get(stats["key"])
            out.append({
                "node": node, "place": stats["key"][0], "extra": stats["key"][1],
                "samples": len(stats["unscaled"]),
                "current_tile": [round(t, 3) for t in tile] if tile else None,
                "game_origin": [round(o, 3) for o in origin] if origin else None,
                "game_width_m": round(width, 2) if width else None,
                "fix_unscaled": unscaled, "spread_unscaled": spread_unscaled,
                "fix_scaled": scaled,
                "median_error_m": round(statistics.median(stats["errors"]), 2) if stats["errors"] else None,
                "median_y_error_m": round(statistics.median(stats["y_errors"]), 2) if stats["y_errors"] else None,
                "median_road_y_error_m": round(statistics.median(stats["road_y_errors"]), 2)
                if stats["road_y_errors"] else None,
            })
        summary = {"counts": self.counts, "nodes": out}
        if out:
            summary["formula_check"] = {
                "median_spread_unscaled": statistics.median(n["spread_unscaled"] for n in out),
                "note": "tile + offset cannot be exact while the offset is in game metres and the "
                        "model frame is scaled; divide the offset by the frame scale and use fix_scaled",
            }
        if self.nodes:
            tiles = [{"node": i, "place": i & 0xFF, "extra": i >> 8,
                      "model": [round(v, 3) for v in self.frame.model(origin)],
                      "game": [round(v, 3) for v in origin], "width_m": round(width, 2),
                      "website_tile": [round(v, 3) for v in self.tiles[(i & 0xFF, i >> 8)]]
                      if (i & 0xFF, i >> 8) in self.tiles else None}
                     for i, (origin, width) in enumerate(self.nodes)]
            with open(os.path.join(self.args.out, "tiles_from_game.json"), "w", encoding="utf-8") as f:
                json.dump({"frame": probe.DOWNTOWN, "links": self.links, "tiles": tiles}, f, indent=1)
        path = os.path.join(self.args.out, "corrections.json")
        with open(path + ".tmp", "w", encoding="utf-8") as f:
            json.dump(summary, f, indent=1)
        os.replace(path + ".tmp", path)

    def run(self):
        tail = probe.LogTail(self.args.log, at_end=not self.args.from_start)
        written = time.time()
        deadline = time.time() + self.args.seconds if self.args.seconds else math.inf
        try:
            while time.time() < deadline:
                self.refresh_graph()
                records = tail.read_new()
                cars = []
                if records and self.nodes:
                    for c in self.memory.vehicles():
                        sample = self.memory.sample(c["vehicle"], c["slot"])
                        if sample:
                            cars.append(sample["position"])
                for record in records:
                    if not self.nodes:
                        break
                    for car in probe.datagram_frames(record["payload"]):
                        if car["place"] == 255 or abs(car["y"]) > 20:
                            continue  # ghost frame
                        self.check(car, cars)
                if time.time() - written > 10.0:
                    self.write_corrections()
                    written = time.time()
                    print(json.dumps(self.counts))
                time.sleep(0.1)
        except KeyboardInterrupt:
            pass
        finally:
            tail.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--log", required=True, help="telemetry log of that game (telemetry-PID.bin)")
    parser.add_argument("--model", default=DEFAULT_MODEL)
    parser.add_argument("--out", default="sentinel")
    parser.add_argument("--scanner", default=probe.default_scanner())
    parser.add_argument("--from-start", action="store_true", help="also check what the log already holds")
    parser.add_argument("--seconds", type=float, default=0, help="stop after this long (0: run until Ctrl+C)")
    args = parser.parse_args()
    sentinel = Sentinel(args)
    try:
        sentinel.run()
    finally:
        sentinel.close()
        print(json.dumps(sentinel.counts))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
