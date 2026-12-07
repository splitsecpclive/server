import time, probe
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
tail = probe.LogTail(r'D:\Git\splitsecpclive\server\mods\telemetry-log\build\x86\telemetry-12112.bin', at_end=False)
last = {}
start = time.perf_counter()
count = 0
while True:
    records = tail.read_new()
    if not records: break
    for record in records:
        if record['direction'] != 0: continue
        count += 1
        for car in probe.datagram_frames(record['payload']):
            if car['place'] == 255: continue
            tile = tiles.get((car['place'], car['extra']))
            if not tile: continue
            last[car['object']] = (car, (tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z']))
print('read', count, 'sends', len(last), 'objects in', round(time.perf_counter()-start,2), 's')
obj = max(last)
car, model = last[obj]
print('target car', obj, 'place', car['place'], car['extra'], 'local', car['x'], car['y'], car['z'])
scanner = probe.Scanner(probe.default_scanner(), 12112)
for name, point in (('absolute', frame.game(model)), ('local', (car['x'], car['y'], car['z']))):
    t = time.perf_counter()
    hits = scanner.scan(*point, 12.0)
    print(name, point, '->', len(hits), 'hits in', round(time.perf_counter()-t,2), 's')
    if hits:
        hits.sort(key=lambda h: ((h[1]-point[0])**2+(h[2]-point[1])**2+(h[3]-point[2])**2)**0.5)
        print('  nearest', [(hex(a), round(x,2), round(y,2), round(z,2)) for a,x,y,z in hits[:5]])
scanner.close()
