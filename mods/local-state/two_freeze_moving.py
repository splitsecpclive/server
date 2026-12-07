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
a = latest(); time.sleep(0.5); b = latest()
moves = []
for obj, (car, p) in b.items():
    if obj in a:
        q = a[obj][1]
        moves.append((math.hypot(p[0]-q[0], p[2]-q[2]), obj))
moves.sort(reverse=True)
print('moving objects:', [(round(d,1), o) for d, o in moves[:5]])
if not moves or moves[0][0] < 2:
    print('nothing is moving (lobby / parked)'); raise SystemExit
_, obj = moves[0]
p1 = a[obj][1]
print(f'car {obj} P1 {p1[0]:.1f} {p1[1]:.1f} {p1[2]:.1f} moving {moves[0][0]:.1f} m / 0.5 s')
scanner = probe.Scanner(probe.default_scanner(), 37360)
s1 = {addr:(x,y,z) for addr,x,y,z in scanner.scan(*p1, 14.0, freeze=True)}
print('scan1', len(s1))
time.sleep(0.5)
c = latest()
if obj not in c: print('car gone'); scanner.close(); raise SystemExit
p2 = c[obj][1]
print(f'P2 {p2[0]:.1f} {p2[1]:.1f} {p2[2]:.1f}')
s2 = {addr:(x,y,z) for addr,x,y,z in scanner.scan(*p2, 14.0, freeze=True)}
print('scan2', len(s2))
scanner.close()
dx, dz = p2[0]-p1[0], p2[2]-p1[2]
print(f'packet xz delta {dx:.1f} {dz:.1f}, expected move {math.hypot(dx,dz):.1f}')
common = set(s1) & set(s2)
ranked = []
for address in common:
    x1,y1,z1 = s1[address]; x2,y2,z2 = s2[address]
    move = math.hypot(x2-x1, z2-z1)
    residual = math.hypot(x2-x1-dx, z2-z1-dz)
    ranked.append((residual, move, address, (x1,y1,z1), (x2,y2,z2)))
ranked.sort()
print('common', len(common))
for residual, move, address, u, v in ranked[:8]:
    print(f'  {hex(address)} move {move:5.1f} res {residual:5.2f}  {u[0]:.1f},{u[2]:.1f} -> {v[0]:.1f},{v[2]:.1f}')
