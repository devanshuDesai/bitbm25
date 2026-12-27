"""Two builds of pg_bitbm25 over one set of statements: do they plan alike, and what does each
statement's planning and execution cost (see README.md).

    python3 bench/det/statements.py plans  BASE HEAD PORT WORKDIR
    python3 bench/det/statements.py counts BASE HEAD PORT WORKDIR [ROUNDS]

BASE and HEAD are the prefixes of two Postgres installations of one version (`BASE/bin/postgres`),
each with its build of the extension installed: a release build, as `cargo pgrx install --release
--pg-config BASE/bin/pg_config` makes it. WORKDIR gets a cluster for each side, made and filled
once (statements_setup.sql) and used again by the next run: remove WORKDIR after a side is built
again only if its on-disk format changed. The servers listen on a Unix socket alone, one at a
time, named by PORT.

`plans` runs EXPLAIN (VERBOSE) on about 1,000 statements, without workers and with two, writes
WORKDIR/plans-base.txt and WORKDIR/plans-head.txt and prints each statement whose plans differ, costs
and rows included. A `==>` outside WHERE prints as the call it is bound to, so both sides'
`bitbm25.match_bound(x, q, index, column)` is read as `(x ==> q)`; the statements that differ in that
alone are counted apart. Exits with 1 if any other differs.

`counts` prints each case's instructions per statement on both sides and head / base. A statement
runs 5 times in one `postgres --single` and 25 times in another, and the difference is divided by
20: what a session pays once (catalog caches, the library) is in both. ROUNDS rounds (3) alternate
the sides; the medians and their spread are printed.

- On Linux the counts are callgrind's (valgrind must be installed), collected inside
  `pg_plan_query` for the planning cases and inside the executor's four entry points for the
  others, so nothing else is in them.
- On macOS they are whole processes' under target/det/measure and fixseed (`sh bench/det/build.sh`),
  so a planning case has EXPLAIN's printing in it, and an execution case its planning.
"""
import difflib, os, re, shutil, statistics, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "..", "..")
DB = "statements"

# planning, then execution: (what it shows, the statement)
PLANNING = [
    ("a table without the index", "SELECT id FROM bare WHERE k = 1"),
    ("one with it, no ==>", "SELECT id, k FROM a WHERE k = 7 ORDER BY id LIMIT 5"),
    ("one with it, 40 targets", "SELECT " + ", ".join(f"id + {i}" for i in range(40)) + " FROM a WHERE id = 7"),
    ("a top 10", "SELECT id FROM a WHERE body ==> 'c77' ORDER BY bitbm25.score(ctid) DESC LIMIT 10"),
    ("a count", "SELECT count(*) FROM a WHERE body ==> 'c77'"),
    ("a FILTER beside a WHERE", "SELECT k, count(*), count(*) FILTER (WHERE body ==> 'a1') FROM a WHERE body ==> 'x' GROUP BY k"),
    ("a FILTER with no ==>", "SELECT k, count(*) FILTER (WHERE k < 3) FROM a WHERE body ==> 'x' GROUP BY k"),
    ("a count without a WHERE", "SELECT count(*) FROM a"),
    ("a join's ==>", "SELECT p.id FROM authors a JOIN posts1 p ON p.author_id = a.id AND p.body ==> a.topics"),
    ("50 partitions", "SELECT count(*) FROM pp WHERE body ==> 'c77'"),
]
EXECUTION = [
    ("a top 10", "SELECT id FROM a WHERE body ==> 'a1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10"),
    ("a count", "SELECT count(*) FROM a WHERE body ==> 'a1 b7'"),
    ("a FILTER beside a WHERE", "SELECT k, count(*), count(*) FILTER (WHERE body ==> 'a1') FROM a WHERE body ==> 'x' GROUP BY k"),
    ("a join's ==> on each row", "SELECT count(*) FROM authors a JOIN posts p ON p.author_id = a.id AND p.id < 2000 AND p.body ==> a.topics"),
]
EXECUTOR = ["standard_ExecutorStart", "standard_ExecutorRun", "standard_ExecutorFinish", "standard_ExecutorEnd"]


def corpus():
    """The statements of `plans`."""
    lines = [l for f in ("lead_queries", "lead_analysis_queries") for l in open(os.path.join(ROOT, "pg", "t", f + ".txt"), encoding="utf-8").read().split("\n")]
    out = []
    for q in (l.split("\t")[1] for l in lines if l and not l.startswith("#")):
        m = "body ==> '" + q.replace("'", "''") + "'"
        out += [
            f"SELECT id FROM posts1 WHERE {m}",
            f"SELECT count(*) FROM posts1 WHERE {m} AND author_id < 50",
            f"SELECT id FROM posts WHERE {m} ORDER BY bitbm25.score(ctid) DESC LIMIT 10",
            f"SELECT author_id, count(*), sum(id) FILTER (WHERE {m}) FROM posts1 WHERE body ==> 't1' GROUP BY author_id",
            f"SELECT a.id, p.id FROM authors a JOIN posts p ON p.author_id = a.id AND p.{m}",
        ]
    for table in ("posts", "posts1"):
        out += [s.replace("@", table) for s in SHAPES]
    return out + OTHERS + [s for _, s in PLANNING + EXECUTION]


SHAPES = """
SELECT id FROM @ WHERE title ==> 'w1' AND body ==> 't2'
SELECT id FROM @ WHERE title ==> 'w1' OR body ==> 't2'
SELECT id FROM @ WHERE (title ==> 'w1' OR body ==> 't2') AND NOT body ==> 't3'
SELECT id FROM @ WHERE body ==> ANY (ARRAY['t1', 't2 t5'])
SELECT id FROM @ WHERE body ==> 't1' AND author_id = 42
SELECT id FROM @ WHERE body ==> 't1' OR author_id = 42
SELECT a.id * 100000 + p.id FROM authors a JOIN @ p ON p.body ==> a.topics AND p.author_id = a.id
SELECT a.id, s.id FROM authors a CROSS JOIN LATERAL (SELECT p.id FROM @ p WHERE p.body ==> a.topics ORDER BY p.id LIMIT 3) s
SELECT id, bitbm25.score(ctid) FROM @ WHERE title ==> 'w1' OR body ==> 't1' ORDER BY 2 DESC, 1 LIMIT 10
SELECT p.id, bitbm25.score(p.ctid) FROM @ p WHERE p.body ==> 't1' AND p.author_id < 100 ORDER BY 2 DESC, 1 LIMIT 10
SELECT * FROM @ WHERE id < 100
SELECT count(*) FROM @
SELECT count(*), max(id) FROM @ WHERE author_id = 3
SELECT author_id, count(*) FROM @ GROUP BY 1 ORDER BY 2 DESC LIMIT 5
SELECT id, bitbm25.highlight(body) FROM @ WHERE body ==> 't1' ORDER BY id LIMIT 5
SELECT id FROM @ WHERE EXISTS (SELECT 1 FROM authors a WHERE a.id = @.author_id AND @.body ==> a.topics)
SELECT id FROM @ WHERE NOT EXISTS (SELECT 1 FROM authors a WHERE a.id = @.author_id AND @.body ==> a.topics) AND id < 500
SELECT a.id, p.id FROM authors a LEFT JOIN @ p ON p.author_id = a.id AND p.body ==> a.topics
SELECT p.id FROM @ p JOIN @ q USING (id) WHERE p.body ==> 't1' AND q.title ==> 'w2'
UPDATE @ SET author_id = 1 WHERE body ==> 't1'
DELETE FROM @ WHERE body ==> 't1' AND id < 50 RETURNING id
MERGE INTO @ p USING authors a ON p.id = a.id AND p.body ==> 't1' WHEN MATCHED THEN UPDATE SET author_id = a.id
SELECT author_id FROM @ WHERE body ==> 't1' GROUP BY author_id HAVING count(*) FILTER (WHERE id > 10) > 3
SELECT body, count(*) FROM @ GROUP BY body HAVING body ==> 't1'
SELECT id FROM @ WHERE body ==> 't1' UNION ALL SELECT id FROM @ WHERE body ==> 't2'
WITH c AS (SELECT id FROM @ WHERE body ==> 't1') SELECT count(*) FROM c
SELECT id FROM (SELECT DISTINCT id, body FROM @) s WHERE s.body ==> 't1'
SELECT id FROM (SELECT DISTINCT ON (body) id, body FROM @ ORDER BY body, id) s WHERE s.body ==> 't1' AND s.id < 900
SELECT s.body, n FROM (SELECT body, count(*) AS n FROM @ GROUP BY body) s JOIN authors a ON a.id = s.n WHERE s.body ==> 't1'
SELECT id FROM (SELECT id, body FROM @ UNION SELECT id, title FROM @) s WHERE s.body ==> 't1'
SELECT id FROM (SELECT id, body FROM @ UNION ALL (SELECT DISTINCT id, title FROM @)) s WHERE id < 0 AND s.body ==> 't1'
SELECT id FROM @ WHERE bitbm25.disjunction_max(ARRAY[title ==> 'w1', body ==> 't1'], 0.3) ORDER BY bitbm25.score(ctid) DESC LIMIT 10
""".strip().split("\n")

OTHERS = """
SELECT count(*), sum(n), avg(f), min(big) FROM a WHERE body ==> 'x'
SELECT w, count(*), sum(k) FROM a WHERE body ==> 'x' GROUP BY w
SELECT k, w, count(*), max(big) FROM a WHERE body ==> 'x' GROUP BY k, w
SELECT count(DISTINCT big) FROM a WHERE body ==> 'x'
SELECT w, percentile_cont(0.5) WITHIN GROUP (ORDER BY f) FROM a WHERE body ==> 'x' GROUP BY w
SELECT date_trunc('day', ts), count(*), sum(n) FROM a WHERE body ==> 'x' GROUP BY 1
SELECT bitbm25.facet(tags, 10), bitbm25.facet(w) FROM a WHERE body ==> 'x'
SELECT w, count(*) FILTER (WHERE k < 10), sum(k) FILTER (WHERE body ==> 'b1') FROM a WHERE body ==> 'x' GROUP BY w
SELECT k, (array_agg(id ORDER BY bitbm25.score(ctid) DESC))[1:3] FROM a WHERE body ==> 'a3' GROUP BY k
SELECT k, stddev(n), var_pop(big) FROM a WHERE body ==> 'x' GROUP BY k
SELECT id, bitbm25.facet(w, 10) OVER (), count(*) OVER () FROM a WHERE body ==> 'a3' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10
SELECT k, count(*) FILTER (WHERE body ==> 'a1') FROM a WHERE body ==> 'x' GROUP BY k HAVING count(*) FILTER (WHERE body ==> 'a2') > 1 ORDER BY k
SELECT count(*) FILTER (WHERE NOT body ==> 'a1' OR k = 1), count(*) FILTER (WHERE meta->>'k' ==> 'red1') FROM a WHERE body ==> 'x'
SELECT count(*) FILTER (WHERE body ==> 'a1') FROM a WHERE k = 3
SELECT count(*) FILTER (WHERE body ==> ANY (ARRAY['a1','a2'])) FROM a WHERE body ==> 'x'
SELECT id, count(*) FILTER (WHERE body ==> 'a1') OVER (), sum(k) OVER () FROM a WHERE body ==> 'x' ORDER BY bitbm25.score(ctid) DESC LIMIT 10
SELECT w, count(*) FILTER (WHERE k < 3) FROM a GROUP BY w
SELECT u, count(*) FILTER (WHERE k < 3) FROM a WHERE body ==> 'x' GROUP BY u
SELECT id FROM a WHERE body ==> 'a1' AND u = 3 ORDER BY id LIMIT 3
SELECT id, k FROM a WHERE k = 7 AND w = 'word 5'
SELECT count(*) FROM a WHERE meta->>'k' ==> 'red1'
SELECT id FROM pp WHERE body ==> 'a1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10
SELECT k, count(*) FROM pp WHERE body ==> 'a1' GROUP BY k
SELECT * FROM pp WHERE id = 5
SELECT p.id, a.id FROM authors a JOIN pp p ON p.k = a.id AND p.body ==> a.topics
UPDATE pp SET k = 1 WHERE body ==> 'a1' RETURNING id
SELECT id FROM lp WHERE live AND body ==> 'a1'
SELECT count(*) FROM lp WHERE live
SELECT k, count(*) FROM bare GROUP BY k
SELECT b.id FROM bare b JOIN a USING (id) WHERE b.k = 2 AND a.body ==> 'b7'
INSERT INTO bare SELECT id, body, k FROM a WHERE body ==> 'b7'
""".strip().split("\n")

SERIAL = "SET max_parallel_workers_per_gather = 0;"
WORKERS = "SET max_parallel_workers_per_gather = 2; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0; SET min_parallel_table_scan_size = 0; SET bitbm25.max_parallel_workers = 2; SET bitbm25.parallel_min_matches = 0;"
BOUND = re.compile(r"bitbm25\.match_bound\(((?:[^(),']|\((?:[^()']|'[^']*')*\))+), ('(?:[^']|'')*'::text|\$\d+), '\d+'::oid, '\d+'::smallint\)")


class Side:
    def __init__(self, name, prefix, port, workdir):
        self.name, self.bin, self.port = name, os.path.join(os.path.abspath(prefix), "bin"), port
        self.data = os.path.join(os.path.abspath(workdir), "data-" + name)
        self.sock = None

    def run(self, program, *args, **kw):
        return subprocess.run([os.path.join(self.bin, program), *args], check=True, stdout=subprocess.DEVNULL, **kw)

    def start(self):
        if not os.path.exists(self.data):
            self.run("initdb", "-D", self.data, "-A", "trust", "-E", "UTF8", "--locale=C")
            with open(os.path.join(self.data, "postgresql.conf"), "a") as f:
                f.write("listen_addresses = ''\nfsync = off\nautovacuum = off\njit = off\nshared_buffers = 256MB\nmax_wal_size = 4GB\n")
        self.sock = tempfile.mkdtemp(prefix="stm-", dir="/tmp")  # (a socket's path holds about 100 bytes)
        self.run("pg_ctl", "-D", self.data, "-l", self.data + ".log", "-w", "-o", f"-p {self.port} -k {self.sock}", "start")

    def stop(self):
        self.run("pg_ctl", "-D", self.data, "-m", "fast", "-w", "stop")
        shutil.rmtree(self.sock)

    def psql(self, db, *args, **kw):
        return subprocess.run([os.path.join(self.bin, "psql"), "-XqAt", "-h", self.sock, "-p", str(self.port), "-d", db, *args], capture_output=True, text=True, encoding="utf-8", **kw)

    def fill(self):
        """The database, made once: a setup that failed leaves none."""
        if self.psql("postgres", "-c", f"SELECT 1 FROM pg_database WHERE datname = '{DB}'").stdout.strip():
            return
        self.psql("postgres", "-c", f"CREATE DATABASE {DB}", check=True)
        r = self.psql(DB, "-v", "ON_ERROR_STOP=1", "-f", os.path.join(HERE, "statements_setup.sql"))
        if r.returncode != 0:
            self.psql("postgres", "-c", f"DROP DATABASE {DB}")
            sys.exit(f"{self.name}: statements_setup.sql failed: {r.stderr[-2000:]}")


def plans(sides, workdir):
    statements = corpus()
    script = []
    for i, settings in enumerate((SERIAL, WORKERS)):
        script.append(settings)
        for j, s in enumerate(statements):
            script += [f"\\echo '#### {i}.{j}'", f"EXPLAIN (VERBOSE) {s};"]
    # (a generic plan's: the query is $1)
    script += ["SET plan_cache_mode = force_generic_plan;", "PREPARE g1(text) AS SELECT id FROM posts1 WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC LIMIT 10;",
               "PREPARE g2(text) AS SELECT author_id, count(*) FILTER (WHERE body ==> $1) FROM posts1 WHERE body ==> 't1' GROUP BY 1;",
               "\\echo '#### g.0'", "EXPLAIN (VERBOSE) EXECUTE g1('t1');", "\\echo '#### g.1'", "EXPLAIN (VERBOSE) EXECUTE g2('t1');"]
    texts = []
    for side in sides:
        side.start()
        try:
            side.fill()
            r = side.psql(DB, input="\n".join(script) + "\n")
        finally:
            side.stop()
        out = re.sub(r"^psql:<stdin>:\d+: ", "", r.stdout, flags=re.M)
        with open(os.path.join(workdir, f"plans-{side.name}.txt"), "w", encoding="utf-8") as f:
            f.write(out + r.stderr)
        parts = re.split(r"^#### (\S+)\n", out, flags=re.M)
        texts.append((dict(zip(parts[1::2], parts[2::2])), r.stderr))
    (base, base_err), (head, head_err) = texts
    ids = [f"{i}.{j}" for i in range(2) for j in range(len(statements))] + ["g.0", "g.1"]
    missing = [i for i in ids if i not in base or i not in head]
    empty = sum(not base.get(i, "").strip() for i in ids)
    bound, other = 0, []
    for i in ids:
        x, y = base.get(i, ""), head.get(i, "")
        if x == y:
            continue
        if BOUND.sub(r"(\1 ==> \2)", x) == BOUND.sub(r"(\1 ==> \2)", y):
            bound += 1
            continue
        other.append(i)
        k = i.split(".")
        print(f"\n## {'with workers' if k[0] == '1' else 'generic plan' if k[0] == 'g' else 'serial'}: {statements[int(k[1])] if k[0] != 'g' else 'g' + str(int(k[1]) + 1)}")
        print("\n".join(difflib.unified_diff(x.split("\n"), y.split("\n"), "base", "head", lineterm="", n=2)))
    # (a statement refused at planning prints its error apart: the two sides' errors, in order)
    refused = sorted(set(difflib.ndiff(re.findall(r"ERROR:.*", base_err), re.findall(r"ERROR:.*", head_err))))
    refused = [l for l in refused if l[0] in "+-"]
    print(f"{len(ids)} plans ({empty} refused on the base): {len(ids) - bound - len(other)} equal, {bound} equal but for a printed ==>, {len(other)} differ; errors that differ: {refused or 'none'}")
    sys.exit(1 if other or refused or missing else 0)


def instructions(side, statement, times, collect):
    """The instructions of `times` runs of `statement` in one single-user backend."""
    postgres = [os.path.join(side.bin, "postgres"), "--single", "-D", side.data, "-c", "max_parallel_workers_per_gather=0", DB]
    env = dict(os.environ)
    if sys.platform == "darwin":
        det = os.path.join(ROOT, "target", "det")
        env["DYLD_INSERT_LIBRARIES"] = os.path.join(det, "fixseed.dylib")
        out = None
        command = [os.path.join(det, "measure")] + postgres
    else:
        out = tempfile.mktemp(prefix="stm-")
        command = ["valgrind", "--tool=callgrind", f"--callgrind-out-file={out}", *(f"--toggle-collect={f}" for f in collect), *postgres]
    r = subprocess.run(command, input=(statement + "\n") * times, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
    if r.returncode != 0 or "ERROR:" in r.stderr:
        sys.exit(f"{side.name}: {statement}: {r.stderr[-2000:]}")
    if out is None:
        return int(re.search(r"(\d+) instructions retired", r.stderr).group(1))
    with open(out) as f:
        n = int(re.search(r"^(?:summary|totals): (\d+)", f.read(), re.M).group(1))
    os.unlink(out)
    return n


def counts(sides, rounds):
    for side in sides:
        side.start()
        try:
            side.fill()
        finally:
            side.stop()
    cases = [("plan", what, "EXPLAIN " + s, ["pg_plan_query"]) for what, s in PLANNING] + [("run", what, s, EXECUTOR) for what, s in EXECUTION]
    for kind, what, statement, collect in cases:
        n = {side.name: [] for side in sides}
        for r in range(rounds):
            for side in sides if r % 2 == 0 else sides[::-1]:
                n[side.name].append((instructions(side, statement, 25, collect) - instructions(side, statement, 5, collect)) / 20)
        a, b = (statistics.median(n[side.name]) for side in sides)
        spread = max((max(v) - min(v)) / statistics.median(v) for v in n.values())
        print(f"{kind:4} {what:28} base {a:14,.0f}  head {b:14,.0f}  head/base {b / a:.4f}  (spread {spread:.4f})", flush=True)


def main():
    if len(sys.argv) < 6 or sys.argv[1] not in ("plans", "counts"):
        sys.exit(__doc__)
    mode, base, head, port, workdir = sys.argv[1:6]
    os.makedirs(workdir, exist_ok=True)
    sides = [Side("base", base, int(port), workdir), Side("head", head, int(port), workdir)]
    if mode == "plans":
        plans(sides, workdir)
    else:
        counts(sides, int(sys.argv[6]) if len(sys.argv) > 6 else 3)


main()
