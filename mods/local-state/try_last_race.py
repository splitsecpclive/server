import probe, collections
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
last = {}
for time_ms, sender, datagram in probe.race_datagrams(r'C:\Users\WentTheFox\AppData\Local\Temp\ssr-inspect\replays\match-96.race'):
    if sender != 1000: continue
    for car in probe.datagram_frames(datagram):
        if car['place'] == 255: continue
        tile = tiles.get((car['place'], car['extra']))
        if not tile: continue
        point = frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z']))
        last[car['object']] = (point, car['place'], car['extra'], time_ms)
for obj, (point, place, extra, t) in last.items():
    print(f'car {obj} place {place}:{extra} t={t} predicted {point[0]:.1f} {point[1]:.1f} {point[2]:.1f}')

scanner = probe.Scanner(probe.default_scanner(), 79684)
for obj, (point, place, extra, t) in last.items():
    hits = scanner.scan(point[0], point[1], point[2], 20.0)
    print(f'car {obj}: {len(hits)} hits', [(hex(a), round(x,1), round(y,1), round(z,1)) for a,x,y,z in hits[:5]])
scanner.close()
