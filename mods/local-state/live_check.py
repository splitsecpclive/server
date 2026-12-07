import math, probe
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
tail = probe.LogTail(r'D:\Git\splitsecpclive\server\mods\telemetry-log\build\x86\telemetry-37360.bin', at_end=False)
last = {}
while True:
    records = tail.read_new()
    if not records: break
    for record in records:
        if record['direction'] != 0: continue
        for car in probe.datagram_frames(record['payload']):
            if car['place'] == 255: continue
            tile = tiles.get((car['place'], car['extra']))
            if tile: last[car['object']] = frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z']))
tail.close()
addresses = [0x1bf9add0, 0x216a5690, 0x2b67a874, 0x2b679094, 0x2179a470, 0x21768010, 0x2179a460, 0x21709610, 0x259f1488, 0x2b6b6c94]
scanner = probe.Scanner(probe.default_scanner(), 37360)
qpc, values = scanner.read(addresses)
scanner.close()
for address, x, y, z in values:
    best = min(last.items(), key=lambda kv: (kv[1][0]-x)**2 + (kv[1][2]-z)**2)
    obj, point = best
    print(f'{hex(address)}: {x:8.2f} {y:7.2f} {z:8.2f}  -> car {obj} xz {math.hypot(point[0]-x, point[2]-z):.2f} m')
print('objects in last frame:', len(last))
