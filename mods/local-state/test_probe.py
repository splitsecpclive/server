"""Tests for the local-state probe. Run from this directory:

    python -m unittest test_probe
"""
from __future__ import annotations

import os
import struct
import tempfile
import unittest

import carstate
import probe


def car_message(object_id=1234, x=1.5, y=2.25, z=-3.75, clock=4242,
                steering=127, place=7, extra=1):
    state = bytearray(23)
    struct.pack_into("<eee", state, 0, x, y, z)
    struct.pack_into("<H", state, 18, clock)
    state[20] = steering
    state[21] = place
    state[22] = extra
    return struct.pack("<BIB", 0x02, object_id, 0x01) + bytes(state)


def bundle(*messages):
    data = b"".join(struct.pack("<I", len(message)) + message for message in messages)
    data += struct.pack("<I", 0)
    payload = struct.pack("<I", len(data)) + b"\x0f" + data
    head = b"\x11\x11" + bytes([2 | (8 << 3)]) + b"\x00" * 7
    return head + b"\x00" + struct.pack("<H", len(payload)) + payload + b"\x00"


def car_update(**kwargs):
    return bundle(car_message(**kwargs))


class DatagramTest(unittest.TestCase):
    def test_frame_round_trip(self):
        datagram = car_update()
        frames = probe.datagram_frames(datagram)
        self.assertEqual(len(frames), 1)
        frame = frames[0]
        self.assertEqual(frame["object"], 1234)
        self.assertEqual(frame["place"], 7)
        self.assertEqual(frame["extra"], 1)
        self.assertEqual(frame["clock"], 4242)
        self.assertEqual(frame["steering"], 127)
        self.assertAlmostEqual(frame["x"], 1.5, places=3)
        self.assertAlmostEqual(frame["y"], 2.25, places=3)
        self.assertAlmostEqual(frame["z"], -3.75, places=3)

    def test_two_messages_in_one_bundle(self):
        datagram = bundle(car_message(object_id=1), car_message(object_id=2))
        frames = probe.datagram_frames(datagram)
        self.assertEqual([frame["object"] for frame in frames], [1, 2])

    def test_garbage_is_ignored(self):
        self.assertEqual(probe.datagram_frames(b"not a packet"), [])
        self.assertIsNone(probe.split_packet(b"\x11\x11\x02"))
        self.assertEqual(probe.datagram_frames(car_update()[:20]), [])


class LogTailTest(unittest.TestCase):
    def write_log(self, path, records):
        with open(path, "wb") as handle:
            handle.write(probe.LOG_HEADER_V2.pack(
                probe.LOG_MAGIC, 2, probe.LOG_HEADER_V2.size, 10_000_000, 4321, 4096, 0x400000))
            for qpc, payload in records:
                handle.write(probe.LOG_RECORD_V2.pack(
                    qpc, 0, len(payload), len(payload), 0, 2, 9103,
                    0x0100007F, 0, 0, 0, 0x1234))
                handle.write(payload)

    def test_reads_records_from_the_start(self):
        path = os.path.join(tempfile.gettempdir(), "probe-test-log.bin")
        payload = car_update()
        self.write_log(path, [(111, payload)])
        tail = probe.LogTail(path, at_end=False)
        records = tail.read_new()
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["qpc"], 111)
        self.assertEqual(records[0]["direction"], 0)
        self.assertEqual(records[0]["payload"], payload)
        self.assertEqual(tail.frequency, 10_000_000)
        self.assertEqual(tail.image_base, 0x400000)
        self.assertEqual(tail.read_new(), [])
        tail.close()
        os.remove(path)

    def test_starts_at_end_and_then_reads_new_records(self):
        path = os.path.join(tempfile.gettempdir(), "probe-test-log-tail.bin")
        self.write_log(path, [(1, car_update(object_id=1))])
        tail = probe.LogTail(path, at_end=True)
        self.assertEqual(tail.read_new(), [])
        with open(path, "ab") as handle:
            payload = car_update(object_id=2)
            handle.write(probe.LOG_RECORD_V2.pack(
                2, 0, len(payload), len(payload), 0, 2, 9103,
                0x0100007F, 0, 0, 0, 0))
            handle.write(payload)
        records = tail.read_new()
        self.assertEqual(len(records), 1)
        self.assertEqual(probe.datagram_frames(records[0]["payload"])[0]["object"], 2)
        tail.close()
        os.remove(path)

    def test_partial_record_is_held_back(self):
        path = os.path.join(tempfile.gettempdir(), "probe-test-log-partial.bin")
        payload = car_update()
        record = probe.LOG_RECORD_V2.pack(5, 0, len(payload), len(payload), 0, 2, 9103,
                                          0x0100007F, 0, 0, 0, 0)
        with open(path, "wb") as handle:
            handle.write(probe.LOG_HEADER_V2.pack(
                probe.LOG_MAGIC, 2, probe.LOG_HEADER_V2.size, 10_000_000, 1, 4096, 0x400000))
            handle.write(record[:10])
        tail = probe.LogTail(path, at_end=False)
        self.assertEqual(tail.read_new(), [])
        with open(path, "ab") as handle:
            handle.write(record[10:] + payload)
        records = tail.read_new()
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["payload"], payload)
        tail.close()
        os.remove(path)


class GeometryTest(unittest.TestCase):
    def test_frame_round_trip(self):
        frame = probe.Frame(1.25, -1477.24, 4.0, 313.66)
        model = (100.0, 10.0, -50.0)
        game = frame.game(model)
        self.assertEqual(len(game), 3)
        back = frame.model(game)
        for expected, actual in zip(model, back):
            self.assertAlmostEqual(expected, actual, places=6)

    def test_polyline_distance_uses_segments(self):
        line = [(0.0, 0.0, 0.0, 1.0), (10.0, 0.0, 0.0, 1.0)]
        self.assertAlmostEqual(probe.polyline_distance((5.0, 3.0, 0.0), line), 3.0)
        self.assertAlmostEqual(probe.polyline_distance((5.0, 0.0, 0.0), line), 0.0)
        self.assertAlmostEqual(probe.polyline_distance((-4.0, 0.0, 0.0), line), 4.0)


class CarStateTest(unittest.TestCase):
    def test_tiny_float(self):
        self.assertEqual(carstate.tiny_float(0), 0.0)
        self.assertEqual(carstate.tiny_float(7 << 5), 1.0)
        self.assertEqual(carstate.tiny_float(0x200 | 7 << 5), -1.0)
        self.assertEqual(carstate.tiny_float(8 << 5 | 16), 3.0)
        self.assertEqual(carstate.tiny_float(14 << 5 | 31), 252.0)

    def test_stopped_car(self):
        decoded = carstate.decode(bytes(23))
        self.assertEqual(decoded["speed"], 0.0)
        self.assertEqual((decoded["accelerate"], decoded["brake"]), (0, 0))

    def test_motion_fields(self):
        one, three = 7 << 5, 8 << 5 | 16
        minus_one = 0x200 | one
        motion = one | minus_one << 10 | three << 20 | three << 50 | 3 << 60 | 2 << 62
        state = bytearray(23)
        struct.pack_into("<Q", state, 6, motion)
        decoded = carstate.decode(bytes(state))
        self.assertEqual(decoded["velocity"], (1.0, -1.0, 3.0))
        self.assertEqual(decoded["angular_velocity"], (0.0, 0.0, 3.0))
        self.assertAlmostEqual(decoded["speed"], 11 ** 0.5)
        self.assertEqual((decoded["accelerate"], decoded["brake"]), (3, 2))

    def test_orientation(self):
        middle = 512  # nearest step to zero
        for largest in range(4):
            packed = largest | middle << 2 | middle << 12 | middle << 22
            q = carstate.quaternion(packed)
            for index, value in enumerate(q):
                self.assertAlmostEqual(value, 1.0 if index == largest else 0.0, places=2)
        forward = carstate.rotate(carstate.quaternion(3 | middle << 2 | middle << 12
                                                      | middle << 22), (0, 0, 1))
        self.assertAlmostEqual(forward[2], 1.0, places=2)

    def test_datagram_frames_carry_velocity(self):
        frames = probe.datagram_frames(car_update())
        self.assertEqual(frames[0]["velocity"], (0.0, 0.0, 0.0))


if __name__ == "__main__":
    unittest.main()
