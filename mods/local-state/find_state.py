"""Find the car's state address by displacement, not by absolute position.

The absolute scan cannot tell the car from the road it is driving on: the road
mesh has vertices within centimetres of the car, and transient render buffers
come and go. So this locator uses motion instead:

1. Wait until a car is moving plausibly (5-40 m per 0.45 s, so not a finish
   teleport).
2. Freeze the game and scan a 30 m sphere around that car's predicted position.
3. Resume for 0.45 s, then freeze again and scan around the new prediction.
4. Keep addresses found in both scans whose float triple moved by the same
   x/z delta as the packet. Road vertices do not move; the car's state does.

The result is printed and written to `find_state.json`. If no address survives,
the game does not keep the car at absolute world coordinates and the next step
is the packet builder, not a wider search.

    python find_state.py --pid 1234 --log telemetry-1234.bin --model downtown.ts
"""

from __future__ import annotations

import argparse
import json
import math
import os
import sys
import time

import probe

LIVE_MIN = 2.0     # metres per sample: enough to separate a car from static geometry
LIVE_MAX = 40.0    # faster is a teleport (finish, respawn)
RADIUS = 18.0
MAX_HITS = 200_000


def latest_frames(tiles, frame, log_path):
    tail = probe.LogTail(log_path, at_end=False)
    last = {}
    while True:
        records = tail.read_new()
        if not records:
            break
        for record in records:
            if record["direction"] != 0:
                continue
            for car in probe.datagram_frames(record["payload"]):
                if car["place"] == 255:
                    continue
                tile = tiles.get((car["place"], car["extra"]))
                if tile is None:
                    continue
                last[car["object"]] = (
                    car,
                    frame.game((tile[0] + car["x"], tile[1] + car["y"], tile[2] + car["z"])),
                )
    tail.close()
    return last


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--extras")
    parser.add_argument("--scanner", default=probe.default_scanner())
    parser.add_argument("--scale", type=float, default=probe.DOWNTOWN["scale"])
    parser.add_argument("--dx", type=float, default=probe.DOWNTOWN["dx"])
    parser.add_argument("--dy", type=float, default=probe.DOWNTOWN["dy"])
    parser.add_argument("--dz", type=float, default=probe.DOWNTOWN["dz"])
    args = parser.parse_args()

    extras = args.extras or probe.default_extras(args.model)
    tiles, _ = probe.load_tiles(args.model, extras)
    frame = probe.Frame(args.scale, args.dx, args.dy, args.dz)
    scanner = probe.Scanner(args.scanner, args.pid)
    out_path = os.path.join(os.environ.get("TEMP", "."), "ssr-inspect", "find_state.json")

    try:
        while True:
            before = latest_frames(tiles, frame, args.log)
            time.sleep(0.45)
            after = latest_frames(tiles, frame, args.log)
            moving = []
            for object_id, (car, point) in after.items():
                if object_id not in before:
                    continue
                old = before[object_id][1]
                distance = math.hypot(point[0] - old[0], point[2] - old[2])
                if LIVE_MIN <= distance <= LIVE_MAX:
                    moving.append((distance, object_id))
            if not moving:
                print("waiting for a car to move plausibly...", flush=True)
                time.sleep(0.5)
                continue
            moving.sort(reverse=True)
            distance, object_id = moving[0]

            car, point1 = after[object_id]
            print(f"car {object_id} moving {distance:.1f} m; scanning at "
                  f"{point1[0]:.1f} {point1[1]:.1f} {point1[2]:.1f}", flush=True)
            started = time.monotonic()
            first = {address: (x, y, z) for address, x, y, z in
                     scanner.scan(*point1, RADIUS, freeze=True, max_hits=MAX_HITS)}
            print(f"  first scan: {len(first)} floats in {time.monotonic() - started:.2f} s",
                  flush=True)

            clock = car["clock"]
            deadline = time.time() + 1.2
            current = None
            while time.time() < deadline:
                current = latest_frames(tiles, frame, args.log)
                if object_id in current and current[object_id][0]["clock"] != clock:
                    break
                time.sleep(0.05)
            if current is None or object_id not in current:
                print("  car left the frames; retrying", flush=True)
                continue
            car, point2 = current[object_id]
            moved = math.hypot(point2[0] - point1[0], point2[2] - point1[2])
            if not (LIVE_MIN <= moved <= LIVE_MAX):
                print(f"  displacement {moved:.1f} m is not driving; retrying", flush=True)
                continue
            started = time.monotonic()
            second = {address: (x, y, z) for address, x, y, z in
                      scanner.scan(*point2, RADIUS, freeze=True, max_hits=MAX_HITS)}
            print(f"  second scan: {len(second)} floats in {time.monotonic() - started:.2f} s",
                  flush=True)

            delta_x = point2[0] - point1[0]
            delta_z = point2[2] - point1[2]
            print(f"  packet xz delta {delta_x:.1f} {delta_z:.1f} "
                  f"({math.hypot(delta_x, delta_z):.1f} m)", flush=True)

            ranked = []
            for address in set(first) & set(second):
                x1, y1, z1 = first[address]
                x2, y2, z2 = second[address]
                move = math.hypot(x2 - x1, z2 - z1)
                residual = math.hypot(x2 - x1 - delta_x, z2 - z1 - delta_z)
                ranked.append({
                    "address": hex(address),
                    "move": round(move, 2),
                    "residual": round(residual, 2),
                    "before": [round(x1, 2), round(y1, 2), round(z1, 2)],
                    "after": [round(x2, 2), round(y2, 2), round(z2, 2)],
                })
            ranked.sort(key=lambda entry: entry["residual"])
            print(f"  common addresses: {len(ranked)}", flush=True)
            for entry in ranked[:10]:
                print(f"    {entry['address']} move {entry['move']:.1f} "
                      f"residual {entry['residual']:.2f}", flush=True)
            os.makedirs(os.path.dirname(out_path), exist_ok=True)
            with open(out_path, "w", encoding="utf-8") as handle:
                json.dump({
                    "object": object_id,
                    "packet_delta": [round(delta_x, 3), round(delta_z, 3)],
                    "candidates": ranked[:40],
                }, handle, indent=2)
            print(f"  wrote {out_path}", flush=True)
            return 0
    finally:
        scanner.close()


if __name__ == "__main__":
    sys.exit(main())
