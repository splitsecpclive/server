"""Read the cars' state straight from the game's vehicle objects.

No value scan: the pointer chain was read from the code that builds the car
update (SplitSecond.exe, fixed image base 0x400000; docs/game-internals.md).
Verified in a race on 2026-12-07.

    X   = 0xD66B14, a static GameStates::cInGameRunState (first dword 0x00BA36A4)
    R   = [X + 0x10]                   race object (frame counter at +0x1A738)
    S   = [R + 0x14]
    U   = [S + 0x130]                  one updater per car slot; count at [U + 4]
    G   = [S + 0x134]
    upd = [U + 8 + 4n]                 slot at [upd + 0x14]
    P   = [[upd + 0x20] + 0x18]        player record (static, 0xD6F1C0 + 0xC8 * slot)
    V   = [[G + 0x20 + 0x20n] + 4 + 4 * slot]

Flags at [P + 0x6C]: bit 4 set = driven by another machine (0x78F780), bit 3
set = AI. Only local cars are sent, and only while [V + 0x67C] == 0x1D.

Handling block D = [0xD6A04C] + 0xFA8 * slot (read by the rumble code at
0x4CD610; block n matched slot n in a race): speed in mph at +0xF4C, slip
angle in degrees at +0xF58, and the game's drifting flag (byte) at +0xF88.
With one car the flag turned on at about 9-10 degrees of slip and off below
about 5-7; the thresholds may depend on the car. The game's slip angle has no
sign; "drift_angle" is computed here from the rotation (row 0 is the car's
left, row 2 its nose) and the velocity: the nose relative to the direction of
travel, positive to the right.

Camera: [0xD67710] is the Tripod camera manager (inside the camera director);
the rendered view is at +0x430: position, then left, up and forward rows
(16 bytes apart, the same layout as the car's rotation), then two angles in radians at +0x470 and +0x474 (likely the
fields of view).

    python carmem.py --pid 1234                  # local cars, 10 Hz
    python carmem.py --pid 1234 --all            # every car
    python carmem.py --pid 1234 --log telemetry-1234.bin   # also packet speed
"""

from __future__ import annotations

import argparse
import math
import struct
import time

import probe

RUN_STATE = 0x00D66B14  # static, in .data
RUN_STATE_VTABLE = 0x00BA36A4
SENDING_STATE = 0x1D

# Offsets inside the vehicle object (V).
STEERING = 0x500
BRAKE = 0x518
ACCELERATE = 0x538
STATE = 0x67C
POSITION = 0x175C
ROTATION = 0x177C  # three rows of four floats
VELOCITY = 0x17BC
ANGULAR_VELOCITY = 0x17CC

# The handling block (D), one per slot.
HANDLING_TABLE = 0x00D6A04C
HANDLING_STRIDE = 0xFA8
SPEED_MPH = 0xF4C
SLIP_ANGLE = 0xF58
DRIFTING = 0xF88

CAMERA_MANAGER = 0x00D67710  # static pointer
CAMERA_VIEW = 0x430


def u32(data: bytes, offset: int = 0) -> int:
    return struct.unpack_from("<I", data, offset)[0]


def floats(data: bytes, offset: int, count: int):
    return struct.unpack_from(f"<{count}f", data, offset)


class CarMemory:
    def __init__(self, scanner: probe.Scanner):
        self.scanner = scanner

    def word(self, address: int):
        if not address:
            return None
        data = self.scanner.peek(address, 4)
        return u32(data) if len(data) == 4 else None

    def vehicles(self):
        """Every car as {slot, vehicle, local, ai}; empty outside a race."""
        if self.word(RUN_STATE) != RUN_STATE_VTABLE:
            return []
        return self._chain(RUN_STATE)

    def _chain(self, run_state):
        race = self.word(run_state + 0x10)
        sub = self.word(race + 0x14) if race else None
        if not sub:
            return []
        updaters = self.word(sub + 0x130)
        groups = self.word(sub + 0x134)
        count = self.word(updaters + 4) if updaters else None
        if not groups or count is None or not 0 < count <= 16:
            return []
        out = []
        for n in range(count):
            updater = self.word(updaters + 8 + 4 * n)
            slot = self.word(updater + 0x14) if updater else None
            net = self.word(updater + 0x20) if updater else None
            player = self.word(net + 0x18) if net else None
            table = self.word(groups + 0x20 + 0x20 * n)
            if slot is None or table is None or player is None or slot > 15:
                continue
            flags = self.scanner.peek(player + 0x6C, 1)
            vehicle = self.word(table + 4 + 4 * slot)
            if vehicle and flags:
                out.append({
                    "slot": slot,
                    "vehicle": vehicle,
                    "local": not flags[0] & 0x10,
                    "ai": bool(flags[0] & 0x08),
                })
        return out

    def sample(self, vehicle: int, slot: int | None = None):
        controls = self.scanner.peek(vehicle + STEERING, STATE + 4 - STEERING)
        body = self.scanner.peek(vehicle + POSITION, ANGULAR_VELOCITY + 12 - POSITION)
        if len(controls) < STATE + 4 - STEERING or len(body) < ANGULAR_VELOCITY + 12 - POSITION:
            return None

        def at(offset, count):
            return floats(body, offset - POSITION, count)

        velocity = at(VELOCITY, 3)
        handling = {}
        table = self.word(HANDLING_TABLE) if slot is not None else None
        if table:
            block = self.scanner.peek(table + HANDLING_STRIDE * slot + SPEED_MPH,
                                      DRIFTING + 1 - SPEED_MPH)
            if len(block) == DRIFTING + 1 - SPEED_MPH:
                handling = {
                    "speed_mph": floats(block, 0, 1)[0],
                    "slip_angle": floats(block, SLIP_ANGLE - SPEED_MPH, 1)[0],
                    "drifting": bool(block[DRIFTING - SPEED_MPH]),
                }
        if math.sqrt(sum(v * v for v in velocity)) > 3.0:
            rows = [floats(body, ROTATION - POSITION + 16 * row, 3) for row in (0, 2)]
            left, nose = (sum(a * b for a, b in zip(velocity, row)) for row in rows)
            handling["drift_angle"] = math.degrees(math.atan2(left, nose))
        else:
            handling["drift_angle"] = 0.0
        return handling | {
            "state": u32(controls, STATE - STEERING),
            "steering": floats(controls, 0, 1)[0],
            "brake": floats(controls, BRAKE - STEERING, 1)[0],
            "accelerate": floats(controls, ACCELERATE - STEERING, 1)[0],
            "position": at(POSITION, 3),
            "rotation": [at(ROTATION + 16 * row, 3) for row in range(3)],
            "velocity": velocity,
            "angular_velocity": at(ANGULAR_VELOCITY, 3),
            "speed": math.sqrt(sum(v * v for v in velocity)),
        }


    def camera(self):
        """The rendered camera: position, left, up, forward, angles; or None."""
        manager = self.word(CAMERA_MANAGER)
        data = self.scanner.peek(manager + CAMERA_VIEW, 0x48) if manager else b""
        if len(data) < 0x48:
            return None
        position = floats(data, 0, 3)
        if not all(math.isfinite(v) for v in position):
            return None
        return {
            "position": position,
            "left": floats(data, 0x10, 3),
            "up": floats(data, 0x20, 3),
            "forward": floats(data, 0x30, 3),
            "angles": floats(data, 0x40, 2),
        }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--log", help="telemetry log, to show the packet speed alongside")
    parser.add_argument("--rate", type=float, default=10.0)
    parser.add_argument("--all", action="store_true", help="also cars driven elsewhere")
    parser.add_argument("--scanner", default=probe.default_scanner())
    args = parser.parse_args()

    scanner = probe.Scanner(args.scanner, args.pid)
    memory = CarMemory(scanner)
    tail = probe.LogTail(args.log) if args.log else None
    packet_speed = {}
    try:
        while True:
            if tail:
                for record in tail.read_new():
                    if record["direction"] != 0:
                        continue
                    for car in probe.datagram_frames(record["payload"]):
                        packet_speed[car["object"]] = car["speed"]
            cars = [car for car in memory.vehicles() if args.all or car["local"]]
            if not cars:
                print("no local car (not racing?)", flush=True)
                time.sleep(1.0)
                continue
            for car in cars:
                state = memory.sample(car["vehicle"], car["slot"])
                if not state:
                    continue
                kind = ("AI" if car["ai"] else "human") + ("" if car["local"] else " (remote)")
                line = (f"slot {car['slot']} {kind:15} state {state['state']:#x} "
                        f"pos ({state['position'][0]:8.2f} {state['position'][1]:7.2f} "
                        f"{state['position'][2]:8.2f}) "
                        f"speed {state['speed']:6.2f} ({state['speed'] * 3.6:5.1f} km/h) "
                        f"steer {state['steering']:+.2f} acc {state['accelerate']:.2f} "
                        f"brk {state['brake']:.2f}")
                if "drifting" in state:
                    line += (f" slip {state['drift_angle']:+6.1f} deg"
                             + (" DRIFT" if state["drifting"] else ""))
                if packet_speed:
                    nearest = min(packet_speed.values(), key=lambda s: abs(s - state["speed"]))
                    line += f" | packet {nearest:6.2f}"
                print(line, flush=True)
            time.sleep(1.0 / args.rate)
    except KeyboardInterrupt:
        return 0
    finally:
        scanner.close()


if __name__ == "__main__":
    raise SystemExit(main())
