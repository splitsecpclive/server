import math, time, probe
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
            if tile: last[car['object']] = (car, frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z'])))
tail.close()
print('objects', len(last))
scanner = probe.Scanner(probe.default_scanner(), 37360)
for obj, (car, point) in list(last.items())[-4:]:
    print(f'car {obj} place {car["place"]}:{car["extra"]} local {car["x"]:.2f} {car["y"]:.2f} {car["z"]:.2f} abs {point[0]:.1f} {point[1]:.1f} {point[2]:.1f}')
    t=time.perf_counter(); hits = scanner.scan(*point, 50.0, freeze=True); elapsed=time.perf_counter()-t
    hits.sort(key=lambda h: math.dist(h[1:], point))
    print(f'  {len(hits)} hits in {elapsed:.2f}s; nearest:', [(hex(a), round(x,1), round(y,1), round(z,1), round(math.dist((x,y,z),point),1)) for a,x,y,z in hits[:4]])
scanner.close()
