#!/bin/sh
# ab-restart.sh PKG LABEL [CLUSTERS] [STARTS] [ROUNDS]: fixes-fr5b step 2's follow-up. With one build
# (a package ab-floor.sh kept in $D/keep), which per-run state moves the floor cases' counts.
# CLUSTERS clusters (default 2) are made and set up as bench/pg_ab/ab.sh makes them (initdb, its
# postgresql.conf lines, CREATE EXTENSION, fr3-ab-highlight-setup.sql), served at once on ports 29891
# on. Each is started STARTS times (default 3; pg_ctl restart between, a fresh postmaster each time),
# and each start measures fr5-ab-floor-cases.txt for ROUNDS rounds (default 3) by ab.sh's protocol:
# one warm run, then three between two reads of the backend's retired instructions. The clusters
# alternate within each case, as ab.sh's sides do. A count that moves between starts of one cluster
# comes from the postmaster, whose address layout and shared memory every backend inherits; one that
# holds across starts and moves between clusters comes from the cluster's files. The caller holds
# the build lock; the bench lock is taken as ab.sh takes it. Log: logs/ab-fr5-restart-LABEL-<id>.log
set -eu
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
PKG=${1:?kept package}; LABEL=${2:?label}; C=${3:-2}; S=${4:-3}; R=${5:-3}
BIN=$("$PG_CONFIG" --bindir)
PY=$W/bench/pg_ab/instructions.py
BENCH_LOCK=/Volumes/ExternalData/bench.lock
mkdir -p $D/ab-restart
RUN=$(mktemp -d "$D/ab-restart/run-$(date +%Y%m%d-%H%M%S)-XXXXXX")
OUT=$AB_LOGS/ab-fr5-restart-$LABEL-${RUN##*/run-}.log
(set -C && : >"$OUT")
STARTED=
cleanup() {
	for data in $STARTED; do "$BIN/pg_ctl" -D "$data" -m fast stop >/dev/null 2>&1 || true; done
	if [ -e "$BENCH_LOCK/owner.txt" ] && grep -q "ab-restart $LABEL (pid $$)" "$BENCH_LOCK/owner.txt"; then
		/bin/rm -f "$BENCH_LOCK/owner.txt"; rmdir "$BENCH_LOCK" 2>/dev/null || true
	fi
	/bin/rm -rf "${RUN:?}"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
cp -R "$PKG" "$RUN/pkg"
lib=$(find "$RUN/pkg" -name 'pg_bitbm25.dylib' | head -1)
control=$(find "$RUN/pkg" -name pg_bitbm25.control | head -1)
sed -i '' "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control"
echo "# ab-restart $LABEL: package $PKG (library sha256 $(shasum -a 256 "$lib" | cut -c1-16)), $C clusters, $S starts each, $R rounds a start" >>"$OUT"
c=1
while [ $c -le $C ]; do
	data=$RUN/data-$c; port=$((29890 + c))
	"$BIN/initdb" -D "$data" -A trust -E UTF8 --locale=C >/dev/null
	{
		echo "port = $port"
		echo "extension_control_path = '$(dirname "$(dirname "$control")"):\$system'"
		echo "shared_buffers = 256MB"
		echo "fsync = off"
		echo "max_parallel_workers_per_gather = 0"
	} >>"$data/postgresql.conf"
	if "$BIN/pg_isready" -q -h localhost -p $port; then echo "a server already answers on port $port" >&2; exit 1; fi
	STARTED="$STARTED $data"
	"$BIN/pg_ctl" -D "$data" -l "$data/log" -w start >/dev/null
	"$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p $port -d postgres -c "CREATE EXTENSION pg_bitbm25" -f "$X/fr3-ab-highlight-setup.sql" >/dev/null
	c=$((c + 1))
done
until mkdir "$BENCH_LOCK" 2>/dev/null; do sleep 5; done
echo "ab-restart $LABEL (pid $$) $(date)" >"$BENCH_LOCK/owner.txt"
echo "# load at start: $(uptime)" >>"$OUT"
NULL=ab-null-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
s=1
while [ $s -le $S ]; do
	if [ $s -gt 1 ]; then
		for data in $STARTED; do "$BIN/pg_ctl" -D "$data" -l "$data/log" -m fast -w restart >/dev/null; done
	fi
	r=1
	while [ $r -le $R ]; do
		n=0
		while IFS= read -r stmt; do
			n=$((n + 1))
			c=1
			while [ $c -le $C ]; do
				port=$((29890 + c))
				printf '%s\n' "SELECT pg_backend_pid() AS pid \\gset" "\\setenv PID :pid" \
					"\\pset title '\\374'" "\\pset recordsep '\\376'" "\\pset fieldsep '\\377'" "\\pset null '$NULL'" \
					"\\o '$RUN/result'" "$stmt;" "\\o /dev/null" \
					"\\! python3 $PY \$PID before" "$stmt;" "$stmt;" "$stmt;" "\\! python3 $PY \$PID after" "$stmt;" |
					"$BIN/psql" -X -q -A -v ON_ERROR_STOP=1 -h localhost -p $port -d postgres >"$RUN/out"
				reading=$(python3 "$PY" --read "$RUN/result" "$NULL" <"$RUN/out") || { echo "cluster $c, start $s, round $r, case $n: not measured" >&2; exit 1; }
				echo "cluster=$c start=$s round=$r case=$n $reading" >>"$OUT"
				c=$((c + 1))
			done
		done <"$X/fr5-ab-floor-cases.txt"
		r=$((r + 1))
	done
	s=$((s + 1))
done
echo "# load at end: $(uptime)" >>"$OUT"
sh $T/digests.sh "$BIN" $(c=1; while [ $c -le $C ]; do printf '%s ' "$((29890 + c)):cluster$c"; c=$((c + 1)); done) >>"$OUT"
# where clusters 1 and 2 differ in each index: its blocks whose bytes from 11 on differ, and the
# byte ranges that differ in the first such block
for rel in ht_idx hs_idx; do
	for c in 1 2; do
		"$BIN/psql" -X -q -A -t -F ' ' -h localhost -p $((29890 + c)) -d postgres \
			-c "SELECT b, md5(substr(get_raw_page('$rel', b::int), 11)) FROM generate_series(0, pg_relation_size('$rel') / 8192 - 1) b ORDER BY b" >"$RUN/pages-$rel-$c"
	done
	first=$(python3 - "$RUN/pages-$rel-1" "$RUN/pages-$rel-2" "$rel" <<'PY'
import sys
a, b = (dict(l.split() for l in open(f) if l.strip()) for f in sys.argv[1:3])
d = sorted((int(k) for k in set(a) | set(b) if a.get(k) != b.get(k)))
print(f'# pages {sys.argv[3]}: {len(a)} and {len(b)} blocks; {len(d)} differ' + (': ' + ' '.join(map(str, d[:30])) + (' ...' if len(d) > 30 else '') if d else ''), file=sys.stderr)
print(d[0] if d else '')
PY
	) 2>>"$OUT"
	if [ -n "$first" ]; then
		for c in 1 2; do
			"$BIN/psql" -X -q -A -t -h localhost -p $((29890 + c)) -d postgres -c "SELECT encode(get_raw_page('$rel', $first), 'hex')" >"$RUN/block-$rel-$c"
		done
		python3 - "$RUN/block-$rel-1" "$RUN/block-$rel-2" "$rel" "$first" >>"$OUT" <<'PY'
import sys
a, b = (bytes.fromhex(open(f).read().strip()) for f in sys.argv[1:3])
runs, i = [], 0
while i < len(a):
    if a[i] != b[i]:
        j = i
        while j < len(a) and a[j] != b[j]:
            j += 1
        runs.append((i, j))
        i = j
    else:
        i += 1
show = '; '.join(f'{i}-{j - 1}: {a[i:j][:16].hex()} vs {b[i:j][:16].hex()}' for i, j in runs[:12])
print(f'# block {sys.argv[4]} of {sys.argv[3]}: {sum(j - i for i, j in runs)} bytes differ in {len(runs)} runs; {show}')
PY
	fi
done
python3 - "$OUT" >>"$OUT" <<'PY'
import statistics as st, sys
rows = {}
for l in open(sys.argv[1]):
    if l.startswith('cluster='):
        kv = dict(x.split('=', 1) for x in l.split())
        rows.setdefault(kv['case'], {}).setdefault((int(kv['cluster']), int(kv['start'])), []).append((float(kv['instructions']), kv['result']))
for case, d in sorted(rows.items()):
    results = {r for v in d.values() for _, r in v}
    meds = {k: st.median(x for x, _ in v) for k, v in d.items()}
    lo = min(meds.values())
    cells = '; '.join(f'c{c}s{s} {m / 1e6:.2f}M ({(m / lo - 1) * 100:+.3f}%)' for (c, s), m in sorted(meds.items()))
    within = max((max(m for (c2, _), m in meds.items() if c2 == c) / min(m for (c2, _), m in meds.items() if c2 == c) - 1) * 100 for c in {c for c, _ in meds})
    rng = max(max(x for x, _ in v) / min(x for x, _ in v) - 1 for v in d.values()) * 100
    print(f'# case {case}: {cells}; widest spread across one cluster\'s starts {within:.3f}%, widest within one start {rng:.3f}%; results {"equal" if len(results) == 1 else "DIFFER"}')
PY
echo "$OUT"
