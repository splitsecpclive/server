import math, struct, collections, probe
path = r'C:\Users\WentTheFox\AppData\Local\Temp\ssr-inspect\replays\match-87.race'
# Collect raw messages with the full state so we can look at every byte.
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
                halfs = struct.unpack_from('<eee', state, 0)
                vs = struct.unpack_from('<eee', state, 6)
                vi = struct.unpack_from('<hhh', state, 6)
                series[(sender, obj)].append((time_ms, halfs, vs, vi, state))
print('series', len(series))
shown = 0
for key, rows in series.items():
    rows.sort()
    for (t1, p1, v1h, v1i, s1), (t2, p2, v2h, v2i, s2) in zip(rows, rows[1:]):
        dt = (t2 - t1) / 1000.0
        if not (0.15 < dt < 0.3): continue
        # Only when the tile did not change (state byte 21/22 are place/extra)
        if s1[21] != s2[21] or s1[22] != s2[22]: continue
        dx = (p2[0]-p1[0]) / dt; dy = (p2[1]-p1[1]) / dt; dz = (p2[2]-p1[2]) / dt
        speed = math.sqrt(dx*dx + dz*dz)
        if speed < 3 or speed > 80: continue
        print(f'obj {key[1]%100000} dt {dt:.3f} speed {speed:6.1f}  vhalf {v1h[0]:7.2f} {v1h[1]:7.2f} {v1h[2]:7.2f}  vint {v1i[0]:6d} {v1i[1]:6d} {v1i[2]:6d}  bytes {s1[6:12].hex()}')
        shown += 1
        if shown >= 15: break
    if shown >= 15: break
