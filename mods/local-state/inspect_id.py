import struct, math, probe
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
            if tile: last[car['object']] = (car, frame.game((tile[0]+car['x'], tile[1]+car['y'], tile[2]+car['z'])))
tail.close()
obj = 121635077
print('target present', obj in last)
if obj in last:
    car, point = last[obj]
    print('car place', car['place'], car['extra'], 'local', round(car['x'],2), round(car['y'],2), round(car['z'],2), 'abs', [round(v,1) for v in point])
s = probe.Scanner(probe.default_scanner(), 57444)
hits = s.find(obj.to_bytes(4,'little'))
for address in hits[:8]:
    data = s.peek(address, 128)
    floats = [struct.unpack_from('<f', data, i)[0] for i in range(0, len(data)-3, 4)]
    triples = [(i, floats[i], floats[i+1], floats[i+2]) for i in range(0, len(floats)-2)]
    if obj in last:
        near = [t for t in triples if abs(t[1]-point[0]) < 60 and abs(t[3]-point[2]) < 60]
    else:
        near = []
    print(f'{hex(address)} floats:', [round(v,2) for v in floats[:16]])
    if near:
        print('   near predicted:', [(o, round(x,1), round(y,1), round(z,1)) for o,x,y,z in near[:4]])
s.close()
