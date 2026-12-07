import math, time, probe
tail = probe.LogTail(r'D:\Git\splitsecpclive\server\mods\telemetry-log\build\x86\telemetry-37360.bin', at_end=False)
last = {}
while True:
    records = tail.read_new()
    if not records: break
    for record in records:
        if record['direction'] != 0: continue
        for car in probe.datagram_frames(record['payload']):
            if car['place'] == 255: continue
            last[car['object']] = car
tail.close()
print('objects', len(last))
scanner = probe.Scanner(probe.default_scanner(), 37360)
for obj, car in list(last.items())[-4:]:
    local = (car['x'], car['y'], car['z'])
    t = time.perf_counter(); hits = scanner.scan(*local, 0.1, freeze=True); elapsed = time.perf_counter()-t
    hits.sort(key=lambda h: math.dist(h[1:], local))
    print(f'car {obj} tile {car["place"]}:{car["extra"]} local {local[0]:.3f} {local[1]:.3f} {local[2]:.3f}: {len(hits)} hits in {elapsed:.2f}s')
    print('   nearest:', [(hex(a), round(x,3), round(y,3), round(z,3), round(math.dist((x,y,z), local),3)) for a,x,y,z in hits[:4]])
scanner.close()
