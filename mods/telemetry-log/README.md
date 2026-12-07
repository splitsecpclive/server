# Race telemetry logger

A small 32-bit Windows DLL that hooks the game's `WSASendTo` and `WSARecvFrom`
imports and writes every synchronous UDP datagram to a binary log, with a
monotonic in-process timestamp. That records the bytes **before** the network
can drop, duplicate or reorder them, so a server capture can be cross-checked
against what the game actually sent.

For local debugging against your own server. It is loaded into the game
process; do not use it in public online play.

## Build

```powershell
.\build.ps1
```

The script uses `VsDevCmd.bat -arch=x86` from Visual Studio (`VSDEVCMD`
overrides the path) and writes:

```
build\x86\telemetry-log.dll
build\x86\inject.exe
build\x86\testapp.exe
```

Both the game and these binaries are 32-bit, so the DLL must be too.

## Run

Start the game through the injector:

```powershell
.\build\x86\inject.exe "C:\Program Files (x86)\...\SplitSecond.exe" ".\build\x86\telemetry-log.dll"
```

The game starts normally. The log is written next to the DLL as
`telemetry-<pid>.bin`; set `SPLITSEC_LOG` to a path to override it. Close the
game when finished, then decode the log:

```powershell
python decode.py .\build\x86\telemetry-1234.bin
python decode.py .\build\x86\telemetry-1234.bin --hex
```

To compare against what the server received, point it at the match's `.race`
file:

```powershell
python decode.py .\build\x86\telemetry-1234.bin --race .\match-93.race
```

This matches datagrams by content, reports how many game sends never reached
the server, and gives the difference between the game and server clocks
(median and p10/p90), which is the network delay plus timestamp granularity.

## Smoke test

The injector and DLL can be tested without the game:

```powershell
.\build\x86\inject.exe .\build\x86\testapp.exe .\build\x86\telemetry-log.dll
python decode.py .\build\x86\telemetry-<pid>.bin --hex
```

`testapp.exe` sends three UDP datagrams to itself and receives one, so the log
should show three sends and one receive containing `telemetry test N`.

## Log format

All little-endian.

Header (20 bytes): magic `STLM`, `u16` version (1), `u16` header size, `u64`
performance-counter frequency, `u32` pid, `u32` maximum payload.

Each record:

| Field | Type | Meaning |
|---|---|---|
| `qpc` | `u64` | in-process performance counter, divide by the header frequency |
| `result` | `i32` | return value of the real call (0 is success) |
| `length` | `u32` | payload bytes stored |
| `total` | `u32` | bytes the call reported sent/received |
| `direction` | `u8` | 0 = send, 1 = receive |
| `family` | `u8` | `AF_INET` (2) or `AF_INET6` (23) |
| `port` | `u16` | host order |
| `address[4]` | `u32[4]` | network order; IPv4 in the first word, IPv6 across all four |

`length` bytes of payload follow.

## Limitations

- **Overlapped sends** are recorded when they are submitted, with result `-2`
  ("in flight"), because their completion arrives later; the buffers are
  snapshotted at the call. Overlapped **receives** are not recorded, because the
  buffer is only filled at completion. The game's race traffic uses overlapped
  sockets (Quazal), so sends are the useful direction here.
- **Every UDP socket** in the process is logged, not only the race. Match by
  peer address or by payload (`--race`) when filtering.
