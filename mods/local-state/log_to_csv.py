"""Write a telemetry log's car updates in the CSV `splitsecpclive replay` prints.

    python log_to_csv.py telemetry-PID.bin > race.csv

time_ms is the log's own clock; the sender is the process ID for the game's
own car and 1 for every car it received.
"""
import sys

import probe


def main() -> int:
    tail = probe.LogTail(sys.argv[1], at_end=False)
    records = tail.read_new()
    tail.close()
    pid = int(sys.argv[1].rsplit("-", 1)[-1].split(".")[0]) if "-" in sys.argv[1] else 0
    print("match,time_ms,sender,car,x,y,z,steering,place,extra,clock,vx,vy,vz")
    for record in records:
        time_ms = int(record["qpc"] * 1000 / (tail.frequency or 1))
        sender = pid if record["direction"] == 0 else 1
        for car in probe.datagram_frames(record["payload"]):
            print(",".join(str(v) for v in (
                0, time_ms, sender, car["object"], car["x"], car["y"], car["z"], car["steering"],
                car["place"], car["extra"], car["clock"], *car["velocity"])))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
