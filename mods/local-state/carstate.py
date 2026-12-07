"""Decode the 23-byte car state of a car update, as the game itself does.

Read from the game's own code (SplitSecond.exe, image base 0x400000):

* `cATVNetDSPlayerUpdater` is the NetZ dataset of `cATVNetDOPlayerUpdater`.
  Its stream writer (0x8878B0) and reader (0x877890) put the fields on the
  wire in this order, little-endian:

  | Byte  | Size | Field                                        |
  |-------|------|----------------------------------------------|
  | 0-5   | 3x2  | position x, y, z: IEEE half floats           |
  | 6-13  | 8    | motion: velocity, angular velocity, pedals   |
  | 14-17 | 4    | orientation: smallest-three quaternion       |
  | 18-19 | 2    | millisecond clock, 15 bits                   |
  | 20    | 1    | steering                                     |
  | 21-22 | 2    | track place (copied as one u16)              |

* Pack (0x885000) fills it from a float state struct; unpack (0x885130) is
  its inverse. The state struct ("PUS") offsets are noted per field.

Motion (0x886150 pack, 0x885FE0 unpack) is a u64:

    bits  0-9, 10-19, 20-29   velocity x, y, z           (PUS +0x24/28/2C)
    bits 30-39, 40-49, 50-59  angular velocity x, y, z   (PUS +0x34/38/3C)
    bits 60-61                accelerate 0-3             (PUS +0x4C)
    bits 62-63                brake 0-3                  (PUS +0x50)

Each 10-bit value is a tiny float (0x885E00 / 0x885ED0): sign bit 9, a 4-bit
exponent with bias 7 and a 5-bit mantissa. Exponent 15 with mantissa 30 or 31
is infinity or NaN; exponent 0 is denormal.

Orientation (0x885890 pack, 0x885AC0 unpack) is a u32: bits 0-1 the index of
the largest component, which is dropped and made positive; bits 2-11, 12-21
and 22-31 the other three in order, each quantised over +-1/sqrt(2) in 1023
steps (0x885790 / 0x885820). The quaternion is (x, y, z, w) at PUS +0x14.
"""

from __future__ import annotations

import math
import struct

ROOT_HALF = 1.0 / math.sqrt(2.0)


def tiny_float(bits: int) -> float:
    """The game's 10-bit float: s eeee mmmmm, exponent bias 7."""
    mantissa = bits & 0x1F
    exponent = (bits >> 5) & 0xF
    sign = -1.0 if bits & 0x200 else 1.0
    if exponent == 15 and mantissa >= 30:
        return sign * math.inf if mantissa == 30 else math.nan
    if exponent == 0:
        return sign * (mantissa / 32.0) * 2.0 ** -6
    return sign * (1.0 + mantissa / 32.0) * 2.0 ** (exponent - 7)


def quaternion(packed: int):
    """Smallest-three quaternion (x, y, z, w)."""
    largest = packed & 3
    rest = [
        ((packed >> shift) & 0x3FF) / 1023.0 * 2.0 * ROOT_HALF - ROOT_HALF
        for shift in (2, 12, 22)
    ]
    missing = math.sqrt(max(0.0, 1.0 - sum(v * v for v in rest)))
    rest.insert(largest, missing)
    return tuple(rest)


def decode(state: bytes) -> dict:
    """The 23-byte car state (message bytes 6-28)."""
    if len(state) < 23:
        raise ValueError("car state is 23 bytes")
    x, y, z = struct.unpack_from("<eee", state, 0)
    motion = struct.unpack_from("<Q", state, 6)[0]
    fields = [tiny_float((motion >> (10 * i)) & 0x3FF) for i in range(6)]
    orientation = quaternion(struct.unpack_from("<I", state, 14)[0])
    velocity = tuple(fields[:3])
    return {
        "position": (x, y, z),
        "velocity": velocity,
        "angular_velocity": tuple(fields[3:]),
        "speed": math.sqrt(sum(v * v for v in velocity)),
        "accelerate": (motion >> 60) & 3,
        "brake": (motion >> 62) & 3,
        "orientation": orientation,
        "clock": struct.unpack_from("<H", state, 18)[0] & 0x7FFF,
        "steering": state[20],
        "place": struct.unpack_from("<H", state, 21)[0],
    }


def rotate(q, v):
    """Rotate vector v by unit quaternion q = (x, y, z, w)."""
    qx, qy, qz, qw = q
    vx, vy, vz = v
    tx = 2 * (qy * vz - qz * vy)
    ty = 2 * (qz * vx - qx * vz)
    tz = 2 * (qx * vy - qy * vx)
    return (
        vx + qw * tx + (qy * tz - qz * ty),
        vy + qw * ty + (qz * tx - qx * tz),
        vz + qw * tz + (qx * ty - qy * tx),
    )
