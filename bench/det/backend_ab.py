"""A/B instruction counts of one backend's statements under a running postmaster (see README.md).

    python3 bench/det/backend_ab.py REPS 'A <pg-dir> <data-dir> <port> [postgres args]' \
                                         'B <pg-dir> <data-dir> <port> [postgres args]' \
                                         <workload.sql> <open.sql>
    python3 bench/det/backend_ab.py REPS 'A ...' 'B ...' --work-a <a.sql> --open-a <a.open.sql> \
                                         --work-b <b.sql> --open-b <b.open.sql> [--reversed-check]

Planning that depends on Postgres's own settings (parallel query's `max_parallel_workers_per_gather`,
say) can't be counted in `postgres --single`, which never plans workers: here each side's
postmaster runs under target/det/measure (no ASLR, fixed hash seeds), and its backends fork from it,
layout and seeds included. Each run connects once (psql over the side's own socket directory, the
database `PGDATABASE` or `gate`), reads the backend's instructions retired (target/det/pidinstr
on `pg_backend_pid()`) before and after the file's statements, and counts the difference. A run of
the open file (the statements that only open what the workload reads: its first query, say) is
subtracted, its median of three, so a ratio is the workload's own. The sides alternate, after one
warm-up run of each file on each side; prints each pair and the medians, as ab.py does.

Each side can have its own files (`--work-a` and the rest): a workload whose expected state is a
literal in its file (an SQL assertion raising on any other state) then runs only on its own side.
`--reversed-check` first runs each side with the other side's work file, which must fail on its own
assertion on both: an error whose text matches BAB_ASSERTION (default `ERROR:  bab assertion`, as
`RAISE EXCEPTION 'bab assertion: ...'` writes it). Either side passing ends the run (the files
don't tell the sides apart), and so does any other error (it isn't the assertion's). Each reversed
run is one transaction, always rolled back, so the statements before the assertion change nothing
on the wrong side; a work file must hold no transaction control of its own (a statement that
begins, ends or marks a transaction; BEGIN and END inside a DO block's dollar-quoted body are
plpgsql's, not statements). REPS 0 runs only the check.
"""
import argparse, os, re, shlex, statistics, subprocess, sys, tempfile, time

DET = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "target", "det")
DB = os.environ.get("PGDATABASE", "gate")
ASSERTION = os.environ.get("BAB_ASSERTION", r"ERROR:\s+bab assertion")
TRANSACTION_CONTROL = re.compile(r"(BEGIN|START\s+TRANSACTION|COMMIT|END|ROLLBACK|ABORT|SAVEPOINT|RELEASE|PREPARE\s+TRANSACTION)\b", re.I)
DOLLAR = re.compile(r"\$([A-Za-z_][A-Za-z_0-9]*)?\$")


def statements(sql):
    """The SQL statements of a psql file, each with its comments removed: split at semicolons
    outside quotes ('', "", dollar quotes) and comments (--, nested /* */); psql's backslash
    commands are skipped."""
    out, cur, i, n = [], [], 0, len(sql)
    at_line = True
    while i < n:
        ch = sql[i]
        if at_line and ch == "\\" and not "".join(cur).strip():
            i = sql.find("\n", i)
            i = n if i < 0 else i
            continue
        at_line = ch == "\n"
        if sql.startswith("--", i):
            i = sql.find("\n", i)
            i = n if i < 0 else i
        elif sql.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                depth += 1 if sql.startswith("/*", i) else -1 if sql.startswith("*/", i) else 0
                i += 2 if sql.startswith(("/*", "*/"), i) else 1
            cur.append(" ")
        elif ch in "'\"":
            j = i + 1
            while j < n and not (sql[j] == ch and not sql.startswith(ch * 2, j)):
                j += 2 if sql.startswith(ch * 2, j) else 1
            cur.append(sql[i:j + 1])
            i = j + 1
        elif ch == "$" and (m := DOLLAR.match(sql, i)) and not (cur and (cur[-1][-1:].isalnum() or cur[-1][-1:] == "_")):
            j = sql.find(m.group(0), m.end())
            j = n if j < 0 else j + len(m.group(0))
            cur.append(sql[i:j])
            i = j
        elif ch == ";":
            out.append("".join(cur).strip())
            cur, i = [], i + 1
        else:
            cur.append(ch)
            i += 1
    out.append("".join(cur).strip())
    return [x for x in out if x]


def transaction_control(sql):
    """The first statement of `sql` that controls the transaction, or None."""
    return next((m.group(1) for st in statements(sql) if (m := TRANSACTION_CONTROL.match(st))), None)


class Side:
    def __init__(self, spec, sockets):
        words = shlex.split(spec)
        self.name, self.pg, self.data, self.port, self.args = words[0], words[1], words[2], words[3], words[4:]
        self.sock = tempfile.mkdtemp(prefix=f"bab-{self.name}-", dir=sockets)
        env = dict(os.environ, DYLD_INSERT_LIBRARIES=os.path.join(DET, "fixseed.dylib"))
        cmd = [os.path.join(DET, "measure"), os.path.join(self.pg, "bin", "postgres"), "-D", self.data, "-p", self.port, "-k", self.sock, "-c", "listen_addresses="] + self.args
        self.log = open(os.path.join(self.sock, "server.log"), "w")
        self.proc = subprocess.Popen(cmd, env=env, stdout=self.log, stderr=subprocess.STDOUT)
        for _ in range(120):
            if subprocess.run([os.path.join(self.pg, "bin", "pg_isready"), "-q", "-h", self.sock, "-p", self.port]).returncode == 0:
                return
            if self.proc.poll() is not None:
                break
            time.sleep(0.5)
        self.stop()
        sys.exit(f"{self.name}: the postmaster didn't start (see {self.log.name})")

    def reversed_run(self, path):
        """Runs the statements in `path` here inside one transaction that is always rolled back, and
        says how it ended: "passed", "assertion" (an error matching ASSERTION: the file's own
        assertion), or any other error's text."""
        with open(path) as f:
            if (what := transaction_control(f.read())):
                sys.exit(f"{path}: {what} in a work file: the reversed check runs it in one rolled-back transaction")
        with tempfile.NamedTemporaryFile("w", suffix=".sql", dir=self.sock, delete=False) as f:
            f.write(f"\\set ON_ERROR_STOP on\nBEGIN;\n\\i {path}\nROLLBACK;\n")
        p = subprocess.run([os.path.join(self.pg, "bin", "psql"), "-X", "-q", "-At", "-h", self.sock, "-p", self.port, "-d", DB, "-f", f.name], capture_output=True, text=True)
        os.unlink(f.name)
        if p.returncode == 0:
            return "passed"
        if re.search(ASSERTION, p.stderr):
            return "assertion"
        return p.stderr.strip()[-2000:] or f"psql exited {p.returncode}"

    def count(self, path):
        """Instructions the backend retires running the statements in `path`."""
        script = (
            "\\set ON_ERROR_STOP on\n"
            "SELECT pg_backend_pid() AS bab_pid \\gset\n"
            "\\setenv BAB_PID :bab_pid\n"
            f"\\! {shlex.quote(os.path.join(DET, 'pidinstr'))} $BAB_PID\n"
            "\\o /dev/null\n"
            f"\\i {path}\n"
            "\\o\n"
            f"\\! {shlex.quote(os.path.join(DET, 'pidinstr'))} $BAB_PID\n"
        )
        with tempfile.NamedTemporaryFile("w", suffix=".sql", dir=self.sock, delete=False) as f:
            f.write(script)
        p = subprocess.run([os.path.join(self.pg, "bin", "psql"), "-X", "-q", "-At", "-h", self.sock, "-p", self.port, "-d", DB, "-f", f.name], capture_output=True, text=True)
        os.unlink(f.name)
        counts = [int(x) for x in p.stdout.split() if x.isdigit()]
        if p.returncode != 0 or len(counts) != 2:
            sys.exit(f"{self.name}: {path} failed:\n{p.stdout[-1000:]}{p.stderr[-2000:]}")
        return counts[1] - counts[0]

    def stop(self):
        subprocess.run([os.path.join(self.pg, "bin", "pg_ctl"), "-D", self.data, "-m", "fast", "-w", "stop"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.proc.wait()
        self.log.close()


def files(argv):
    """REPS, the two sides' specs, and each side's (work, open) files, from the command line."""
    ap = argparse.ArgumentParser(prog="backend_ab.py", description=__doc__.split("\n\n")[0])
    ap.add_argument("reps", type=int)
    ap.add_argument("a")
    ap.add_argument("b")
    ap.add_argument("work", nargs="?", help="both sides' workload (or --work-a and --work-b)")
    ap.add_argument("open", nargs="?", help="both sides' open file (or --open-a and --open-b)")
    for side in "ab":
        ap.add_argument(f"--work-{side}")
        ap.add_argument(f"--open-{side}")
    ap.add_argument("--reversed-check", action="store_true", help="each side must fail the other side's work file first")
    a = ap.parse_args(argv)
    own = [a.work_a, a.open_a, a.work_b, a.open_b]
    if a.work and a.open and not any(own):
        pairs = [(a.work, a.open), (a.work, a.open)]
    elif all(own) and not (a.work or a.open):
        pairs = [(a.work_a, a.open_a), (a.work_b, a.open_b)]
    else:
        ap.error("give WORK OPEN for both sides, or all of --work-a --open-a --work-b --open-b")
    if a.reversed_check and pairs[0][0] == pairs[1][0]:
        ap.error("--reversed-check needs each side's own work file")
    return a.reps, [a.a, a.b], pairs, a.reversed_check


def main():
    reps, specs, pairs, reversed_check = files(sys.argv[1:])
    sockets = tempfile.mkdtemp(prefix="bab-")
    sides = []
    try:
        for s in specs:
            sides.append(Side(s, sockets))
        if reversed_check:
            got = {s.name: s.reversed_run(other) for s, (other, _) in zip(sides, reversed(pairs))}
            if (other := {n: r for n, r in got.items() if r not in ("passed", "assertion")}):
                sys.exit("the reversed files failed, but not on their assertion (" + ASSERTION + "): " + "; ".join(f"{n}: {r}" for n, r in other.items()))
            if (passed := [n for n, r in got.items() if r == "passed"]):
                sys.exit(f"the reversed files passed on {', '.join(passed)}: their assertions don't tell the sides apart")
            print("reversed files: both sides failed their assertions (each rolled back)", flush=True)
            if reps == 0:
                return
        for s, (work, opened) in zip(sides, pairs):
            s.count(work), s.count(opened)  # warm-up: a first run after its files were cold counts more
        base = [statistics.median(s.count(opened) for _ in range(3)) for s, (_, opened) in zip(sides, pairs)]
        runs = [[], []]
        for i in range(reps):
            for k in ((0, 1) if i % 2 == 0 else (1, 0)):
                runs[k].append(sides[k].count(pairs[k][0]) - base[k])
            print(f"{i} {runs[0][-1]:,.0f} {runs[1][-1]:,.0f} {runs[1][-1] / runs[0][-1]:.4f}", flush=True)
        ma, mb = statistics.median(runs[0]), statistics.median(runs[1])
        print(f"median A {ma:,.0f}  B {mb:,.0f}  B/A {mb / ma:.4f}")
    finally:
        for s in sides:
            s.stop()


if __name__ == "__main__":
    main()
