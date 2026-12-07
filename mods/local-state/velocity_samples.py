import math, struct, collections, probe
path = r'C:\Users\WentTheFox\AppData\Local\Temp\ssr-inspect\replays\match-87.race'
series = collections.defaultdict(list)
for time_ms, sender, datagram in probe.race_datagrams(path):
    rest = datagram
    while rest:
        split = probe.split_packet(rest)
        if not split: break
        payload, rest = split
        if payload is None: continue
        for message in probe.messages(payload):
            if len(message) >= 29 and message[0] == 0x02 and message[5] == 0x01:
                state = message[6:29]
                obj = struct.unpack_from('<I', message, 1)[0]
                series[(sender, obj)].append((time_ms, state))
rows = []
for key, frames in series.items():
    frames.sort()
    for (t1, s1), (t2, s2) in zip(frames, frames[1:]):
        dt = (t2 - t1) / 1000.0
        if not (0.15 < dt < 0.3): continue
        if s1[21] != s2[21] or s1[22] != s2[22]: continue
        p1 = struct.unpack_from('<eee', s1, 0); p2 = struct.unpack_from('<eee', s2, 0)
        vx = (p2[0]-p1[0]) / dt; vz = (p2[2]-p1[2]) / dt
        rows.append((math.hypot(vx, vz), vx, vz, bytes(s1[6:18]), key[1]))
rows.sort()
print('slow samples:')
for speed, vx, vz, block, obj in rows[:4]:
    print(f'  speed {speed:5.1f} vx {vx:6.1f} vz {vz:6.1f} block {block.hex()}')
print('fast samples:')
for speed, vx, vz, block, obj in rows[-6:]:
    print(f'  speed {speed:5.1f} vx {vx:6.1f} vz {vz:6.1f} block {block.hex()}')
