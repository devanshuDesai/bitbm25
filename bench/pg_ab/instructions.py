"""bench/pg_ab's counter records and results.

instructions.py PID LABEL: prints `ab-counter LABEL N`, N the retired instructions of process PID
(rusage_info_v4's ri_instructions, as bench/engine_ab/main.rs reads its own): for a Postgres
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

buf = (ctypes.c_uint64 * 64)()
libproc = ctypes.CDLL("/usr/lib/libproc.dylib")
if libproc.proc_pid_rusage(int(sys.argv[1]), 4, buf) != 0:
    sys.exit("proc_pid_rusage failed")
print(f"ab-counter {sys.argv[2]} {buf[2 + 29]}")
