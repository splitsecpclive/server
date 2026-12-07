"""A topmost debug window: the track map and your car, read from the game.

Two panels:

* left: the track model with the packet-derived car trails (one colour per
  car object) and every car's live position from the game's memory
  (`carmem.py`): you in white with a heading tick and your own trail, orange
  where the game counted you as drifting; other cars labelled.
* right: your speedometer from memory: speed, the last 10 s of speed (orange
  while drifting), throttle, brake, steering, slip angle and the drift flag,
  the vehicle state, and the speed your last sent packet carried.

    python viz.py --pid 12112 --log ..\\telemetry-log\\build\\x86\\telemetry-12112.bin `
        --model ..\\..\\..\\web\\resources\\js\\lib\\tracks\\downtown.ts
"""

from __future__ import annotations

import argparse
import collections
import ctypes
import math
import sys
import threading
import time
import tkinter as tk

from PIL import Image, ImageDraw, ImageFont, ImageTk

import carmem
import probe

MAP_WIDTH, MAP_HEIGHT = 330, 410
PANEL_WIDTH = 230
HISTORY_SECONDS = 10.0
SPEED_RANGE_KMH = 300.0

COLOURS = ["#ffd166", "#06d6a0", "#ef476f", "#4cc9f0", "#b5179e", "#f77f00", "#80ed99", "#f15bb5"]


class State:
    def __init__(self):
        self.lock = threading.Lock()
        self.trails = {}
        self.last_seen = {}
        self.packet_velocity = {}  # object -> velocity of the last sent update
        self.frames = 0
        self.datagrams = 0
        self.last_qpc = None
        self.cars = []  # memory: dicts from CarMemory.vehicles() plus "sample"
        self.camera = None
        self.history = collections.deque()  # (time, km/h, drifting) of your car
        self.your_trail = []  # (x, z, drifting) in world coordinates
        self.error = None


def packet_worker(state, args, tiles, stop):
    tail = probe.LogTail(args.log, at_end=not args.from_start)
    try:
        while not stop.is_set():
            for record in tail.read_new():
                if record["direction"] != 0:
                    continue
                with state.lock:
                    if (state.last_qpc is not None and tail.frequency
                            and (record["qpc"] - state.last_qpc) / tail.frequency > 5.0):
                        # A new race or a long pause.
                        state.trails.clear()
                        state.last_seen.clear()
                        state.packet_velocity.clear()
                    state.last_qpc = record["qpc"]
                    state.datagrams += 1
                for car in probe.datagram_frames(record["payload"]):
                    with state.lock:
                        state.frames += 1
                        if math.isfinite(car["speed"]):
                            state.packet_velocity[car["object"]] = car["velocity"]
                    if car["place"] == 255 or abs(car["y"]) > 20:
                        continue  # ghost frame
                    if car["place"] == 0 and car["extra"] == 0 and car["x"] == 0 and car["z"] == 0:
                        continue  # sentinel
                    tile = tiles.get((car["place"], car["extra"]))
                    if tile is None:
                        continue
                    with state.lock:
                        state.last_seen[car["object"]] = time.time()
                        trail = state.trails.setdefault(car["object"], [])
                        trail.append((tile[0] + car["x"], tile[2] + car["z"]))
                        if len(trail) > 900:
                            del trail[:300]
            time.sleep(0.05)
    except Exception as error:
        with state.lock:
            state.error = f"log: {error}"
    finally:
        tail.close()


def memory_worker(state, args, stop):
    scanner = probe.Scanner(args.scanner, args.pid)
    memory = carmem.CarMemory(scanner)
    try:
        while not stop.is_set():
            cars = []
            try:
                for car in memory.vehicles():
                    sample = memory.sample(car["vehicle"], car["slot"])
                    if sample:
                        cars.append(dict(car, sample=sample))
            except SystemExit:
                raise  # memscan itself is gone: the game exited
            except Exception as error:  # a car half-built during a respot
                with state.lock:
                    state.error = f"memory (retrying): {error!r}"
                time.sleep(0.2)
                continue
            camera = memory.camera()
            now = time.time()
            with state.lock:
                state.camera = camera
                if state.error and state.error.startswith("memory (retrying)"):
                    state.error = None
                state.cars = cars
                you = pick_you(cars)
                if you:
                    sample = you["sample"]
                    drifting = sample.get("drifting", False)
                    state.history.append((now, sample["speed"] * 3.6, drifting))
                    x, _, z = sample["position"]
                    trail = state.your_trail
                    if not trail or math.dist(trail[-1][:2], (x, z)) > 1.0:
                        if trail and math.dist(trail[-1][:2], (x, z)) > 60.0:
                            trail.clear()  # respot or a new race
                        trail.append((x, z, drifting))
                        if len(trail) > 3000:
                            del trail[:1000]
                while state.history and now - state.history[0][0] > HISTORY_SECONDS:
                    state.history.popleft()
            time.sleep(0.05 if cars else 0.5)
    except (Exception, SystemExit) as error:  # the game may exit
        with state.lock:
            state.error = f"memory: {error}"
    finally:
        scanner.close()


def pick_you(cars):
    for car in cars:
        if car["local"] and not car["ai"]:
            return car
    return None


def _model_xz(frame, x, z):
    mx, _, mz = frame.model((x, 0.0, z))
    return mx, mz


def map_projector(centreline, width, height, pad=20):
    # Display frame: (-x, -z), the same as the web viewer (Replay3D builds
    # (-frame.x, frame.y, -frame.z); TileMap draws cx=-x, cy=-z). The raw model
    # frame must never be plotted directly: negating only one axis mirrors the
    # map. See the website repository's docs/replay-viewer.md ("Display frame").
    us = [-point[0] for point in centreline]
    vs = [-point[2] for point in centreline]
    min_u, max_u = min(us), max(us)
    min_v, max_v = min(vs), max(vs)
    scale = min((width - 2 * pad) / (max_u - min_u), (height - 2 * pad) / (max_v - min_v))
    offset_u = (width - (max_u - min_u) * scale) / 2 - min_u * scale
    offset_v = (height - (max_v - min_v) * scale) / 2 - min_v * scale

    def project(x, z):
        return offset_u - x * scale, offset_v - z * scale

    return project


def camera_projector(centreline, camera, width, height, pad=14):
    """Turn the map with the game's camera: its forward up, its right right.

    Rotates about the track's centre and keeps the whole track in view. The
    model frame differs from the game's only by a positive scale and an
    offset, so the camera's directions apply to it unchanged.
    """
    fx, _, fz = camera["forward"]
    lx, _, lz = camera["left"]
    forward = math.hypot(fx, fz)
    left = math.hypot(lx, lz)
    if forward < 0.2 or left < 0.2:
        return None  # looking straight down or up
    fx, fz = fx / forward, fz / forward
    rx, rz = -lx / left, -lz / left
    xs = [point[0] for point in centreline]
    zs = [point[2] for point in centreline]
    cx, cz = (min(xs) + max(xs)) / 2, (min(zs) + max(zs)) / 2
    radius = max(math.hypot(x - cx, z - cz) for x, z in zip(xs, zs))
    scale = (min(width, height) / 2 - pad) / radius

    def project(x, z):
        dx, dz = x - cx, z - cz
        return (width / 2 + (dx * rx + dz * rz) * scale,
                height / 2 - (dx * fx + dz * fz) * scale)

    return project


def bar(draw, x, y, width, label, value, colour, font, centred=False):
    """A labelled bar; value in 0..1, or -1..1 when centred."""
    draw.text((x, y), label, fill="#9ca3af", font=font)
    top, height = y + 14, 10
    draw.rectangle([x, top, x + width, top + height], outline="#374151")
    if centred:
        middle = x + width / 2
        end = middle + max(-1.0, min(1.0, value if math.isfinite(value) else 0.0)) * width / 2
        if abs(end - middle) >= 1:
            draw.rectangle([min(middle, end), top + 1, max(middle, end), top + height - 1], fill=colour)
        draw.line([middle, top, middle, top + height], fill="#6b7280")
    else:
        value = value if math.isfinite(value) else 0.0
        end = x + max(0.0, min(1.0, value)) * width
        if end >= x + 2:
            draw.rectangle([x + 1, top + 1, end, top + height - 1], fill=colour)


def draw(state, centreline, project, frame, fonts):
    font, big = fonts
    image = Image.new("RGB", (MAP_WIDTH + PANEL_WIDTH, MAP_HEIGHT), "#0d1117")
    draw = ImageDraw.Draw(image)

    with state.lock:
        now = time.time()
        trails = {key: list(value) for key, value in state.trails.items()
                  if now - state.last_seen.get(key, 0) < 10.0}
        cars = list(state.cars)
        history = list(state.history)
        your_trail = list(state.your_trail)
        camera = state.camera
        packet_velocity = dict(state.packet_velocity)
        frames, datagrams, error = state.frames, state.datagrams, state.error

    if camera:
        project = camera_projector(centreline, camera, MAP_WIDTH, MAP_HEIGHT) or project

    # Track map
    draw.rectangle([0, 0, MAP_WIDTH - 1, MAP_HEIGHT - 1], outline="#1f2937")
    points = [project(point[0], point[2]) for point in centreline]
    if len(points) > 1:
        draw.line(points, fill="#334155", width=4, joint="curve")
    for index, (object_id, trail) in enumerate(sorted(trails.items())):
        line = [project(x, z) for x, z in trail[-400:]]
        if len(line) > 1:
            draw.line(line, fill=COLOURS[index % len(COLOURS)], width=1)

    # Your own trail from memory, orange where the game said "drifting".
    trail_points = [(project(*_model_xz(frame, x, z)), drifting) for x, z, drifting in your_trail]
    for (start, _), (end, drifting) in zip(trail_points, trail_points[1:]):
        draw.line([start, end], fill="#fb923c" if drifting else "#e5e7eb",
                  width=3 if drifting else 1)

    # The rendered camera: a wedge along its forward axis.
    if camera and cars:
        cx, _, cz = camera["position"]
        fx, _, fz = camera["forward"]
        length = math.hypot(fx, fz)
        if length > 0.1:
            fx, fz = fx / length, fz / length
            half = (camera["angles"][0] / 2) if math.isfinite(camera["angles"][0]) else 0.6
            apex = project(*_model_xz(frame, cx, cz))
            wedge = [apex]
            for turn in (-half, half):
                c, s_ = math.cos(turn), math.sin(turn)
                dx, dz = fx * c - fz * s_, fx * s_ + fz * c
                wedge.append(project(*_model_xz(frame, cx + dx * 60, cz + dz * 60)))
            draw.polygon(wedge, outline="#22d3ee")
            draw.ellipse([apex[0] - 3, apex[1] - 3, apex[0] + 3, apex[1] + 3], fill="#22d3ee")

    you = pick_you(cars)
    for car in sorted(cars, key=lambda car: car is you):
        sample = car["sample"]
        mx, _, mz = frame.model(sample["position"])
        px, py = project(mx, mz)
        if car is you:
            vx, _, vz = sample["velocity"]
            if sample["speed"] > 1.0:
                wx, _, wz = sample["position"]
                ahead = project(*_model_xz(frame, wx + vx / sample["speed"] * 25,
                                           wz + vz / sample["speed"] * 25))
                draw.line([px, py, ahead[0], ahead[1]], fill="#ffffff", width=2)
            draw.ellipse([px - 6, py - 6, px + 6, py + 6], outline="#ffffff", width=2)
            draw.text((px + 8, py - 14), "you", fill="#ffffff", font=font)
        else:
            colour = "#9ca3af" if car["ai"] else "#f472b6"
            draw.ellipse([px - 3, py - 3, px + 3, py + 3], fill=colour)
            label = "AI" if car["ai"] else "P"
            draw.text((px + 5, py - 12), f"{label}{car['slot']}", fill=colour, font=font)

    lines = [f"{datagrams} datagrams, {frames} car updates", f"{len(cars)} cars in memory",
             "map turned to the game camera" if camera else "map north-up (no camera)"]
    if error:
        lines.append(error)
    y = 10
    for line in lines:
        draw.text((10, y), line, fill="#e5e7eb", font=font)
        y += 14

    # Speedometer
    left = MAP_WIDTH + 12
    width = PANEL_WIDTH - 24
    draw.rectangle([MAP_WIDTH, 0, MAP_WIDTH + PANEL_WIDTH - 1, MAP_HEIGHT - 1], outline="#1f2937")
    if not you:
        draw.text((left, 14), "no local car" if not cars else "no local human car",
                  fill="#9ca3af", font=font)
        draw.text((left, 30), "(not racing?)", fill="#6b7280", font=font)
        return image
    sample = you["sample"]
    speed = sample["speed"]
    drifting = sample.get("drifting", False)
    draw.text((left, 8), f"{speed * 3.6:3.0f}", fill="#fb923c" if drifting else "#ffffff", font=big)
    if drifting:
        draw.rectangle([left + 140, 10, left + width, 30], fill="#fb923c")
        draw.text((left + 150, 14), "DRIFT", fill="#0d1117", font=font)
    draw.text((left + 110, 40), "km/h", fill="#9ca3af", font=font)
    draw.text((left, 70), f"{speed:5.1f} m/s   slot {you['slot']}   state {sample['state']:#x}",
              fill="#9ca3af", font=font)

    # Packet speed for comparison: the sent car whose velocity is nearest.
    if packet_velocity:
        velocity = min(packet_velocity.values(),
                       key=lambda value: math.dist(value, sample["velocity"]))
        packet = math.sqrt(sum(v * v for v in velocity))
        draw.text((left, 86), f"packet {packet * 3.6:5.1f} km/h", fill="#6b7280", font=font)

    # Speed over the last 10 s
    top, height = 108, 90
    draw.rectangle([left, top, left + width, top + height], outline="#374151")
    for kmh in (100, 200):
        gy = top + height - kmh / SPEED_RANGE_KMH * height
        draw.line([left, gy, left + width, gy], fill="#1f2937")
        draw.text((left + 2, gy - 12), str(kmh), fill="#4b5563", font=font)
    if len(history) > 1:
        now = history[-1][0]
        graph = [((left + width - (now - t) / HISTORY_SECONDS * width,
                   top + height - min(kmh, SPEED_RANGE_KMH) / SPEED_RANGE_KMH * height), drift)
                 for t, kmh, drift in history]
        for (start, _), (end, drift) in zip(graph, graph[1:]):
            draw.line([start, end], fill="#fb923c" if drift else "#38bdf8", width=2)

    bar(draw, left, 206, width, f"throttle {sample['accelerate']:.2f}",
        sample["accelerate"], "#22c55e", font)
    bar(draw, left, 234, width, f"brake {sample['brake']:.2f}", sample["brake"], "#ef4444", font)
    bar(draw, left, 262, width, f"steering {sample['steering']:+.2f}",
        sample["steering"], "#f59e0b", font, centred=True)
    if "drift_angle" in sample:
        angle = sample["drift_angle"]
        side = "nose right" if angle > 0.5 else "nose left" if angle < -0.5 else "straight"
        bar(draw, left, 290, width, f"slip {abs(angle):4.1f} deg {side}",
            angle / 60.0, "#fb923c" if drifting else "#a78bfa", font, centred=True)
        draw.text((left, 305), "L", fill="#4b5563", font=font)
        draw.text((left + width - 6, 305), "R", fill="#4b5563", font=font)

    x, y, z = sample["position"]
    vx, vy, vz = sample["velocity"]
    heading = math.degrees(math.atan2(vz, vx)) if speed > 1.0 else float("nan")
    cam_line = "camera: none"
    if camera:
        cam_line = (f"cam {math.dist(camera['position'], sample['position']):4.1f} m away, "
                    f"fov {math.degrees(camera['angles'][0]):3.0f} deg")
    for index, line in enumerate([
        cam_line,
        f"pos {x:8.1f} {y:6.1f} {z:8.1f}",
        f"vel {vx:6.1f} {vy:6.1f} {vz:6.1f}",
        "from the game's memory (carmem.py)",
    ]):
        draw.text((left, 326 + 16 * index), line,
                  fill="#6b7280" if index == 3 else "#9ca3af", font=font)
    return image


def acquire_single_instance():
    """Hold a named mutex so a second launch cannot open another window."""
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateMutexW.restype = ctypes.c_void_p
    kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_wchar_p]
    handle = kernel32.CreateMutexW(None, False, "SplitSecondTrackModelViz")
    if not handle:
        return None
    if ctypes.get_last_error() == 183:  # ERROR_ALREADY_EXISTS
        kernel32.CloseHandle(ctypes.c_void_p(handle))
        return None
    return handle


def load_fonts():
    font = ImageFont.load_default()
    try:
        big = ImageFont.truetype("consola.ttf", 56)
    except OSError:
        big = font
    return font, big


def main():
    instance = acquire_single_instance()
    if instance is None:
        print("the track-model window is already running; not opening another", file=sys.stderr)
        return

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--extras",
                        help="route-switch tiles (default: downtownExtras.ts next to the model)")
    parser.add_argument("--scanner", default=probe.default_scanner())
    parser.add_argument("--scale", type=float, default=probe.DOWNTOWN["scale"])
    parser.add_argument("--dx", type=float, default=probe.DOWNTOWN["dx"])
    parser.add_argument("--dy", type=float, default=probe.DOWNTOWN["dy"])
    parser.add_argument("--dz", type=float, default=probe.DOWNTOWN["dz"])
    parser.add_argument("--from-start", action="store_true",
                        help="replay the log from its start instead of waiting for new datagrams")
    args = parser.parse_args()

    extras = args.extras or probe.default_extras(args.model)
    tiles, centreline = probe.load_tiles(args.model, extras)
    state = State()
    project = map_projector(centreline, MAP_WIDTH, MAP_HEIGHT)
    frame = probe.Frame(args.scale, args.dx, args.dy, args.dz)
    fonts = load_fonts()

    root = tk.Tk()
    root.title("Split/Second car state")
    root.attributes("-topmost", True)
    total_width = MAP_WIDTH + PANEL_WIDTH
    screen_width = root.winfo_screenwidth()
    root.geometry(f"{total_width}x{MAP_HEIGHT}+{screen_width - total_width - 24}+24")
    canvas = tk.Canvas(root, width=total_width, height=MAP_HEIGHT,
                       highlightthickness=0, bg="#0d1117")
    canvas.pack()

    def keep_on_top():
        try:
            root.attributes("-topmost", True)
            root.lift()
        except tk.TclError:
            return
        root.after(1500, keep_on_top)

    keep_on_top()

    stop = threading.Event()
    for target, extra in ((packet_worker, (tiles,)), (memory_worker, ())):
        threading.Thread(target=target, args=(state, args, *extra, stop), daemon=True).start()

    photo = [None]

    def tick():
        try:
            photo[0] = ImageTk.PhotoImage(draw(state, centreline, project, frame, fonts))
            canvas.delete("all")
            canvas.create_image(0, 0, anchor="nw", image=photo[0])
        except Exception as error:  # one bad frame must not stop the window
            print(f"draw failed: {error!r}", file=sys.stderr, flush=True)
        finally:
            root.after(50, tick)

    def close():
        stop.set()
        root.destroy()

    root.protocol("WM_DELETE_WINDOW", close)
    tick()
    root.mainloop()


if __name__ == "__main__":
    main()
