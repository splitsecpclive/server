import math, probe
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
tail = probe.LogTail(r'D:\Git\splitsecpclive\server\mods\telemetry-log\build\x86\telemetry-57444.bin', at_end=False)
last = {}
while True:
    records = tail.read_new()
    if not records: break
    for record in records:
        if record['direction'] != 0: continue
        for car in probe.datagram_frames(record['payload']):
            if car['place'] == 255: continue
            tile = tiles.get((car['place'], car['extra']))
            if tile:
                last[car['object']] = (car, frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z'])), (tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z']))
tail.close()
obj = 121635077
print('objects', len(last), 'has target', obj in last)
if obj in last:
    car, point, model = last[obj]
    print(f'last frame: place {car["place"]}:{car["extra"]} local {car["x"]:.2f} {car["y"]:.2f} {car["z"]:.2f} abs {point[0]:.1f} {point[1]:.1f} {point[2]:.1f} clock {car["clock"]}')
addresses = [0x21b22a10, 0x21b22a30, 0x21b22a50, 0x21b22a70]
scanner = probe.Scanner(probe.default_scanner(), 57444)
qpc, values = scanner.read(addresses)
scanner.close()
print('read', len(values))
for address, x, y, z in values:
    if obj in last:
        point = last[obj][1]
        print(f'{hex(address)}: {x:9.2f} {y:7.2f} {z:9.2f}  offset {x-point[0]:7.2f} {y-point[1]:7.2f} {z-point[2]:7.2f}  xz {math.hypot(x-point[0], z-point[2]):.1f}')
    else:
        print(f'{hex(address)}: {x:9.2f} {y:7.2f} {z:9.2f}')
