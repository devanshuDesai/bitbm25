"""A/B instruction counts of one backend's statements under a running postmaster (see README.md).

    python3 bench/det/backend_ab.py REPS 'A <pg-dir> <data-dir> <port> [postgres args]' \
                                         'B <pg-dir> <data-dir> <port> [postgres args]' \
                                         <workload.sql> <open.sql>

Planning that depends on Postgres's own settings (parallel query's `max_parallel_workers_per_gather`,
say) can't be counted in `postgres --single`, which never plans workers: here each side's
postmaster runs under target/det/measure (no ASLR, fixed hash seeds), and its backends fork from it,
layout and seeds included. Each run connects once (psql over the side's own socket directory, the
database `PGDATABASE` or `gate`), reads the backend's instructions retired (target/det/pidinstr
on `pg_backend_pid()`) before and after the file's statements, and counts the difference. A run of
the open file (the statements that only open what the workload reads: its first query, say) is
subtracted, its median of three, so a ratio is the workload's own. The sides alternate, after one
warm-up run of each file on each side; prints each pair and the medians, as ab.py does.
"""
import os, shlex, statistics, subprocess, sys, tempfile, time

DET = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "target", "det")
DB = os.environ.get("PGDATABASE", "gate")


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


def main():
    reps, specs, work, opened = int(sys.argv[1]), sys.argv[2:4], sys.argv[4], sys.argv[5]
    sockets = tempfile.mkdtemp(prefix="bab-")
    sides = []
    try:
        for s in specs:
            sides.append(Side(s, sockets))
        for s in sides:
            s.count(work), s.count(opened)  # warm-up: a first run after its files were cold counts more
        base = [statistics.median(s.count(opened) for _ in range(3)) for s in sides]
        runs = [[], []]
        for i in range(reps):
            for k in ((0, 1) if i % 2 == 0 else (1, 0)):
                runs[k].append(sides[k].count(work) - base[k])
            print(f"{i} {runs[0][-1]:,.0f} {runs[1][-1]:,.0f} {runs[1][-1] / runs[0][-1]:.4f}", flush=True)
        ma, mb = statistics.median(runs[0]), statistics.median(runs[1])
        print(f"median A {ma:,.0f}  B {mb:,.0f}  B/A {mb / ma:.4f}")
    finally:
        for s in sides:
            s.stop()


main()
