import math, time, probe
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
def latest():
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
                if tile: last[car['object']] = (car, frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z'])))
    tail.close()
    return last
last = latest()
obj = max(last)
car, point = last[obj]
print(f'car {obj} place {car["place"]}:{car["extra"]} predicted {point[0]:.1f} {point[1]:.1f} {point[2]:.1f}')
scanner = probe.Scanner(probe.default_scanner(), 37360)
t = time.perf_counter(); hits = scanner.scan(*point, 12.0, freeze=True); print('frozen scan', len(hits), 'hits in', round(time.perf_counter()-t,2), 's')
hits.sort(key=lambda h: math.hypot(h[1]-point[0], h[3]-point[2]))
short = hits[:12]
for a,x,y,z in short: print(f'  {hex(a)} {x:.2f} {y:.2f} {z:.2f} xz {math.hypot(x-point[0], z-point[2]):.2f}')
time.sleep(0.8)
after = latest()
qpc, values = scanner.read([a for a,_,_,_ in short])
scanner.close()
print('after 0.8 s:')
for a,x,y,z in values:
    best = min(after.values(), key=lambda v: math.hypot(v[1][0]-x, v[1][2]-z))
    car2, point2 = best
    print(f'  {hex(a)} {x:.1f} {y:.1f} {z:.1f} -> nearest {car2["object"]} xz {math.hypot(point2[0]-x, point2[2]-z):.1f}')
