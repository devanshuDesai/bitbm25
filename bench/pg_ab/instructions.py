"""bench/pg_ab's counter records.

instructions.py PID LABEL: prints `ab-counter LABEL N`, N the retired instructions of process PID
(rusage_info_v4's ri_instructions, as bench/engine_ab/main.rs reads its own): for a Postgres
backend, from psql's \\!.

instructions.py --read: reads a side's psql output, the warm run's output, then the record
`before`, the measured runs' output, the record `after` and a last run's output, and prints
`instructions=<after - before> result=<the warm run's output>`, a digest when that is not one
word. Exits with an error, naming the counter record, unless there is exactly one record of each
label, each a count, `after` the later and larger: a statement whose output holds such a line
is refused, never read as a count.
"""
import ctypes
import re
import sys
import zlib

if sys.argv[1:] == ["--read"]:
    lines = sys.stdin.read().splitlines()
    at, counts = {}, {}
    for i, line in enumerate(lines):
        if "ab-counter" not in line:
            continue
        m = re.fullmatch(r"ab-counter (before|after) ([0-9]+)", line)
        if not m:
            sys.exit(f"an invalid counter record: {line!r}")
        if m[1] in at:
            sys.exit(f"two {m[1]!r} counter records")
        at[m[1]], counts[m[1]] = i, int(m[2])
    for label in ("before", "after"):
        if label not in at:
            sys.exit(f"no {label!r} counter record")
    if at["after"] < at["before"] or counts["after"] <= counts["before"]:
        sys.exit(f"counter records out of order: before {counts['before']}, after {counts['after']}")
    warm = "\n".join(lines[: at["before"]])
    result = warm if re.fullmatch(r"\S+", warm) else f"crc32-{zlib.crc32(warm.encode()):08x}-{len(warm)}"
    print(f"instructions={counts['after'] - counts['before']} result={result}")
    sys.exit(0)

buf = (ctypes.c_uint64 * 64)()
libproc = ctypes.CDLL("/usr/lib/libproc.dylib")
if libproc.proc_pid_rusage(int(sys.argv[1]), 4, buf) != 0:
    sys.exit("proc_pid_rusage failed")
print(f"ab-counter {sys.argv[2]} {buf[2 + 29]}")
