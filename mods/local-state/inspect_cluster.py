import struct, probe
obj = 121635077
s = probe.Scanner(probe.default_scanner(), 57444)
hits = s.find(obj.to_bytes(4, 'little'))
print('hits', [hex(a) for a in hits])
for address in hits[9:]:
    data = s.peek(address - 16, 96)
    print(f'--- {hex(address)} (showing from {hex(address-16)})')
    print('  hex', data.hex())
    ints = [struct.unpack_from('<I', data, i)[0] for i in range(0, len(data)-3, 4)]
    floats = [struct.unpack_from('<f', data, i)[0] for i in range(0, len(data)-3, 4)]
    print('  int ', [hex(v) for v in ints[:16]])
    print('  flt ', [round(v,2) for v in floats[:16]])
s.close()
