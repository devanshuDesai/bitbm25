#!/bin/sh
# Re-check 4 M7: a timed binary that exits nonzero ends the run through refuse, its output and exit
# status kept in the run log, where the capture under `set -e` ended the shell first and kept
# nothing; and a Postgres run stops its servers before it releases the bench lock, so a run waiting
# for the lock never finds this run's ports still taken. The stand-in pg_ctl records, at each stop,
# whether the bench lock is held then.
# Re-check 5 M7: where a server doesn't stop, the run keeps its directory and the bench lock, says
# which server still runs, and exits nonzero. The stand-in pg_ctl fails to stop the data directory
# the file `nostop` names, leaving its server running.
T=exit
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
export AB_CASES="analyze|standard|en"
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG

for kind in engine analysis; do
	FAKE_BENCH_FAIL=1 "$REPO/bench/${kind}_ab/ab.sh" "${kind}exit" 1 a=$c1 b=$c2 >"$WORK/${kind}exit.out" 2>&1 && fail "$kind: a timed run that failed was measured"
	log=$(/bin/ls "$AB_LOGS"/ab-"${kind}exit"-*.log 2>/dev/null | head -1)
	if [ -z "$log" ]; then
		fail "$kind: no log of the failed run"
		continue
	fi
	grep -q '^# refused: .*status 3' "$log" || fail "$kind: the run log does not give the timed binary's exit status: $(tail -2 "$log" | tr '\n' ';')"
	grep -q '^# refused: .*fake bench failure marker' "$log" || fail "$kind: the run log does not keep what the timed binary printed: $(tail -2 "$log" | tr '\n' ';')"
	grep -q "diagnostics kept in $log\$" "$WORK/${kind}exit.out" || fail "$kind: the refusal does not say where the diagnostics are: $(tail -2 "$WORK/${kind}exit.out" | tr '\n' ';')"
	[ ! -e "$BENCH_LOCK" ] || fail "$kind: the bench lock is still held after the failed run"
done

real=$("$PG_CONFIG" --bindir)
mkdir "$WORK/pgbin"
for tool in initdb pg_isready psql; do
	printf '#!/bin/sh\nexec %s/%s "$@"\n' "$real" "$tool" >"$WORK/pgbin/$tool"
done
cat >"$WORK/pgbin/pg_ctl" <<EOS
#!/bin/sh
case " \$* " in
*" stop "*)
	if [ -d "$BENCH_LOCK" ]; then echo "stop bench=held" >>"$WORK/stops"; else echo "stop bench=free" >>"$WORK/stops"; fi
	if [ -f "$WORK/nostop" ] && [ "\${2##*/}" = "\$(cat "$WORK/nostop")" ]; then
		echo "pg_ctl: fake stop failure marker" >&2
		exit 1
	fi
	;;
esac
exec $real/pg_ctl "\$@"
EOS
cat >"$WORK/pg_config" <<EOS
#!/bin/sh
if [ "\$1" = --bindir ]; then echo "$WORK/pgbin"; else exec "$PG_CONFIG" "\$@"; fi
EOS
chmod +x "$WORK"/pgbin/* "$WORK/pg_config"
echo "SELECT 1" >"$WORK/setup.sql"
echo "SELECT 1" >"$WORK/cases.txt"
PG_CONFIG=$WORK/pg_config AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29971 "$REPO/bench/pg_ab/ab.sh" pgstop 1 a=$c1 b=$c2 >"$WORK/pgstop.out" 2>&1 || fail "Postgres run: $(tail -3 "$WORK/pgstop.out" | tr '\n' ';')"
if [ ! -s "$WORK/stops" ]; then
	fail "Postgres: the run stopped no server"
else
	! grep -q 'bench=free' "$WORK/stops" || fail "Postgres: a server was stopped after the bench lock was released: $(tr '\n' ';' <"$WORK/stops")"
fi
[ ! -e "$BENCH_LOCK" ] || fail "Postgres: the bench lock is still held after the run"

echo data-b >"$WORK/nostop"
PG_CONFIG=$WORK/pg_config AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29973 "$REPO/bench/pg_ab/ab.sh" pgleft 1 a=$c1 b=$c2 >"$WORK/pgleft.out" 2>&1 && fail "Postgres: a run that left a server running exited 0"
left=$(/bin/ls -d "$AB_DIR"/run-*/data-b 2>/dev/null | head -1)
if [ -z "$left" ]; then
	fail "Postgres: the run directory of a server that still runs was removed"
else
	pid=$(head -1 "$left/postmaster.pid")
	kill -0 "$pid" 2>/dev/null || fail "Postgres: the test's server (pid $pid) doesn't run, so it tests nothing"
	for out in "$WORK/pgleft.out" "$(/bin/ls "$AB_LOGS"/ab-pgleft-*.log | head -1)"; do
		grep -q "server b still runs.*pid $pid.*$left" "$out" || fail "Postgres: $out doesn't name the server that still runs (b, pid $pid, $left): $(tail -3 "$out" | tr '\n' ';')"
		grep -q "fake stop failure marker" "$out" || fail "Postgres: $out doesn't keep what pg_ctl said"
	done
	[ ! -e "$left/../data-a/postmaster.pid" ] || fail "Postgres: the other server was left running too"
	"$real/pg_ctl" -D "$left" -m fast stop >/dev/null || fail "the test's own server didn't stop"
	sock=$(sed -n "s|^kept .* its socket's directory \(/tmp/ab-pg-[A-Za-z0-9]*\): .*|\1|p" "$WORK/pgleft.out")
	if [ -d "$sock" ]; then rm -rf "$sock"; else fail "Postgres: the run doesn't say where the server's socket is: $(tail -3 "$WORK/pgleft.out" | tr '\n' ';')"; fi
fi
[ -d "$BENCH_LOCK" ] && [ -f "$BENCH_LOCK/owner.txt" ] || fail "Postgres: the bench lock was released while the run's server still runs"
finish
