"""bench/pg_ab's counter records and results.

instructions.py PID LABEL: prints `ab-counter LABEL N`, N the retired instructions of process PID
(counted by `perf stat` on Linux: see the end of this file): for a Postgres
backend, from psql's \\!.

instructions.py --read RESULT NULL: reads a side's psql standard output, which holds only the
counter records (psql writes the statements' output elsewhere), and prints
`instructions=<after - before> result=<RESULT's digest>`. Exits with an error, naming the counter
record, unless the output is exactly one record `before` and one `after`, each a count, the second
later and larger.

RESULT is the warm run's output, framed: psql's unaligned format with the title 0xFC, the record
separator 0xFE and the field separator 0xFF (bytes no text of a UTF8 database holds, and psql drops
from every value it prints), and NULL printed as NULL, a string unique to the run. Each result set
is the title, the column names, its rows and the footer `(N rows)`. The digest is of the result
sets decoded (columns, then rows of values, each a string or NULL), followed by each set's row
count: `b2:<blake2b-128 hex>:<rows of each set, joined by +>`. An output that doesn't decode is
refused.
"""
import ctypes
import hashlib
import json
import re
import sys


def instructions(lines):
    """The instructions between the counter records, which must be every line."""
    at, n = {}, {}
    for i, line in enumerate(lines):
        m = re.fullmatch(r"ab-counter (before|after) ([0-9]+)", line)
        if not m:
            sys.exit(f"not a counter record: {line!r}")
        if m[1] in at:
            sys.exit(f"two {m[1]!r} counter records")
        at[m[1]], n[m[1]] = i, int(m[2])
    for label in ("before", "after"):
        if label not in at:
            sys.exit(f"no {label!r} counter record")
    if at["after"] < at["before"] or n["after"] <= n["before"]:
        sys.exit(f"counter records out of order: before {n['before']}, after {n['after']}")
    return n["after"] - n["before"]


def result_sets(data, null):
    """The framed output's result sets, each (columns, rows), NULL as None."""
    if data and not data.startswith(b"\xfc"):
        sys.exit(f"a result that doesn't start with a frame: {data[:80]!r}")
    sets = []
    for frame in data.split(b"\xfc")[1:]:
        parts = frame.split(b"\xfe")
        footer = re.fullmatch(rb"\(([0-9]+) rows?\)\n", parts[-1])
        if len(parts) < 3 or parts[0] != b"" or not footer:
            sys.exit(f"a result set that doesn't decode: {frame[:80]!r}")
        columns = [c.decode() for c in parts[1].split(b"\xff")]
        rows = [[None if v == null else v.decode() for v in r.split(b"\xff")] for r in parts[2:-1]]
        if len(rows) != int(footer[1]) or any(len(r) != len(columns) for r in rows):
            sys.exit(f"a result set whose rows don't match its columns or footer: {frame[:80]!r}")
        sets.append((columns, rows))
    return sets


if sys.argv[1] == "--read":
    count = instructions(sys.stdin.read().splitlines())
    sets = result_sets(open(sys.argv[2], "rb").read(), sys.argv[3].encode())
    digest = hashlib.blake2b(json.dumps(sets, ensure_ascii=False).encode(), digest_size=16).hexdigest()
    print(f"instructions={count} result=b2:{digest}:{'+'.join(str(len(rows)) for _, rows in sets)}")
    sys.exit(0)

# fixes-fr7 (Linux): `perf stat` counts the backend's user-space instructions from `before` to
# `after` (Linux has no cumulative per-process count to read twice): `before` starts it on PID and
# prints 0, `after` stops it with SIGINT and prints what it counted. perf_event_open must be
# allowed (CAP_PERFMON in a container, kernel.perf_event_paranoid <= 2). perf's output and its pid,
# which `after` signals, are kept in AB_PERF_DIR, the run's own directory, where no one else can
# put a file or a link in their place (fixes-fr8).
import os, signal, subprocess, time

pid, label = sys.argv[1], sys.argv[2]
base = os.path.join(os.environ["AB_PERF_DIR"], f"ab-perf-{pid}")
if label == "before":
    for f in (base + ".csv", base + ".pid"):
        if os.path.exists(f):
            os.remove(f)
    p = subprocess.Popen(["perf", "stat", "-x", ",", "-e", "instructions:u", "-p", pid, "-o", base + ".csv"],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    with os.fdopen(os.open(base + ".pid", os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600), "w") as f:
        f.write(str(p.pid))
    time.sleep(float(os.environ.get("AB_PERF_ATTACH", "0.5")))
    if p.poll() is not None:
        sys.exit(f"perf stat exited at once (status {p.returncode}): is perf_event_open allowed?")
    print("ab-counter before 0")
    sys.exit(0)
with open(base + ".pid") as f:
    os.kill(int(f.read()), signal.SIGINT)
for _ in range(400):
    lines = open(base + ".csv").read().splitlines() if os.path.exists(base + ".csv") else []
    rows = [l.split(",") for l in lines if "instructions" in l]
    if rows:
        break
    time.sleep(0.05)
else:
    sys.exit("perf stat wrote no count")
if not rows[0][0].isdigit():
    sys.exit(f"perf stat counted nothing: {rows[0]}")
print(f"ab-counter after {rows[0][0]}")
