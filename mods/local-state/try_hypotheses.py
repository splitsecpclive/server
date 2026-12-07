import probe
tiles, _ = probe.load_model(r'D:\Git\splitsecpclive\web\resources\js\lib\tracks\downtown.ts')
frame = probe.Frame(1.25, -1477.24, 4.00, 313.66)
tail = probe.LogTail(r'D:\Git\splitsecpclive\server\mods\telemetry-log\build\x86\telemetry-12112.bin', at_end=False)
last = {}
records = 0
while True:
    new = tail.read_new()
    if not new: break
    for record in new:
        if record['direction'] != 0: continue
        records += 1
        for car in probe.datagram_frames(record['payload']):
            if car['place'] == 255: continue
            last[car['object']] = car
tail.close()
print('send records', records, 'last objects', len(last))
scanner = probe.Scanner(probe.default_scanner(), 12112)
for obj, car in list(last.items())[:6]:
    tile = tiles.get((car['place'], car['extra']))
    local = (car['x'], car['y'], car['z'])
    absolute = frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z'])) if tile else None
    hl = scanner.scan(*local, 8.0)
    print(f'car {obj} {car["place"]}:{car["extra"]} local {local[0]:.1f},{local[1]:.1f},{local[2]:.1f} -> {len(hl)} local hits', [(hex(a), round(x,2), round(y,2), round(z,2)) for a,x,y,z in hl[:3]])
    if absolute:
        ha = scanner.scan(*absolute, 8.0)
        print(f'    absolute {absolute[0]:.1f},{absolute[1]:.1f},{absolute[2]:.1f} -> {len(ha)} hits', [(hex(a), round(x,1), round(y,1), round(z,1)) for a,x,y,z in ha[:3]])
scanner.close()
