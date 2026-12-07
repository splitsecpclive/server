import math, time, probe
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
LOG = r'D:\Git\splitsecpclive\server\mods\telemetry-log\build\x86\telemetry-37360.bin'
def latest():
    tail = probe.LogTail(LOG, at_end=False); last = {}
    while True:
        records = tail.read_new()
        if not records: break
        for record in records:
            if record['direction'] != 0: continue
            for car in probe.datagram_frames(record['payload']):
                if car['place'] == 255: continue
                tile = tiles.get((car['place'], car['extra']))
                if tile: last[car['object']] = (car, frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z'])))
    tail.close(); return last
scanner = probe.Scanner(probe.default_scanner(), 37360)
def frozen_scan(obj, point):
    hits = scanner.scan(*point, 12.0, freeze=True)
    return {address: (x, y, z) for address, x, y, z in hits}
last = latest(); obj = max(last); car1, p1 = last[obj]
print(f'car {obj} P1 {p1[0]:.1f} {p1[1]:.1f} {p1[2]:.1f}')
s1 = frozen_scan(obj, p1); print('scan1', len(s1))
time.sleep(0.5)
last = latest(); car2, p2 = last.get(obj, (None, None)) or (None, None)
if p2 is None:
    print('car gone from frames'); raise SystemExit
print(f'P2 {p2[0]:.1f} {p2[1]:.1f} {p2[2]:.1f}')
s2 = frozen_scan(obj, p2); print('scan2', len(s2))
common = set(s1) & set(s2)
print('common addresses', len(common))
dx, dz = p2[0]-p1[0], p2[2]-p1[2]
print(f'packet xz delta {dx:.1f} {dz:.1f}')
ranked = []
for address in common:
    x1,y1,z1 = s1[address]; x2,y2,z2 = s2[address]
    move = math.hypot(x2-x1, z2-z1)
    residual = math.hypot(x2-x1-dx, z2-z1-dz)
    ranked.append((residual, move, address, (x1,y1,z1), (x2,y2,z2)))
ranked.sort()
for residual, move, address, a, b in ranked[:10]:
    print(f'  {hex(address)} move {move:5.1f} residual {residual:5.2f}  {a[0]:.1f},{a[2]:.1f} -> {b[0]:.1f},{b[2]:.1f}')
scanner.close()
