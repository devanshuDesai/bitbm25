#!/bin/sh
# Recheck 3 M7: a run that refuses (a stale or failed build, a server that did not start, a setup
# that failed) copies the diagnostic text, the tail of the build log, server log or psql's error,
# into its own run log before the run directory, which held it, is removed at exit; and says where.
# The stand-in cargo puts `fake cargo build log marker` in every build log.
T=diag
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
export AB_CASES="analyze|standard|en"
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG

# WHAT LABEL WANT...: the run's log (label LABEL) holds each WANT line, as a copied `# | ` line (or
# anywhere), the refusal printed where the log is, and no run directory is left behind
check_kept() {
	what=$1 label=$2
	shift 2
	log=$(/bin/ls "$AB_LOGS"/ab-"$label"-*.log 2>/dev/null | head -1)
	if [ -z "$log" ]; then
		fail "$what: no log of label $label"
		return
	fi
	for want in "$@"; do
		grep -q -- "^# | .*$want" "$log" || fail "$what: the run log does not keep '$want': $(grep '^# ' "$log" | tail -4)"
	done
	grep -q "^# refused: " "$log" || fail "$what: the run log records no refusal"
	grep -q "diagnostics kept in $log\$" "$WORK/$label.out" || fail "$what: the refusal does not say where the diagnostics are: $(tail -2 "$WORK/$label.out")"
	! /bin/ls -d "$AB_DIR"/run-* >/dev/null 2>&1 || fail "$what: a run directory is left behind"
}

# a build that did not compile bitbm25 (a stale binary): the old message said "see <build.log>", in
# the directory removed at exit
for kind in engine analysis; do
	FAKE_CARGO_NO_COMPILE=1 "$REPO/bench/${kind}_ab/ab.sh" "${kind}stale" 1 a=$c1 b=$c2 >"$WORK/${kind}stale.out" 2>&1 && fail "$kind: a build that did not compile bitbm25 was measured"
	check_kept "$kind, stale build" "${kind}stale" "fake cargo build log marker"
	FAKE_CARGO_FAIL=1 "$REPO/bench/${kind}_ab/ab.sh" "${kind}fail" 1 a=$c1 b=$c2 >"$WORK/${kind}fail.out" 2>&1 && fail "$kind: a build that failed was measured"
	check_kept "$kind, failed build" "${kind}fail" "fake cargo build log marker" "fake cargo was told to fail"
done

echo "SELECT 1" >"$WORK/setup.sql"
echo "SELECT 1" >"$WORK/cases.txt"
export AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt
FAKE_CARGO_NO_COMPILE=1 AB_PORT=29963 "$REPO/bench/pg_ab/ab.sh" pgstale 1 a=$c1 b=$c2 >"$WORK/pgstale.out" 2>&1 && fail "Postgres: a build that did not compile pg_bitbm25 was measured"
check_kept "Postgres, stale build" pgstale "fake cargo build log marker"

# a setup that fails: psql's error, after the server's log, is what is kept
echo "SELECT * FROM ab_no_such_table" >"$WORK/badsetup.sql"
AB_SETUP=$WORK/badsetup.sql AB_PORT=29967 "$REPO/bench/pg_ab/ab.sh" pgsetup 1 a=$c1 b=$c2 >"$WORK/pgsetup.out" 2>&1 && fail "Postgres: a failing AB_SETUP was measured"
check_kept "Postgres, failed setup" pgsetup 'relation "ab_no_such_table" does not exist'

# a server that does not start: the old message pointed at <data>/log, in the removed directory.
# pg_ctl here is a stand-in that fails to start a server and writes its reason to the log it is given.
real=$("$PG_CONFIG" --bindir)
mkdir "$WORK/pgbin"
for tool in initdb pg_isready psql; do
	printf '#!/bin/sh\nexec %s/%s "$@"\n' "$real" "$tool" >"$WORK/pgbin/$tool"
done
cat >"$WORK/pgbin/pg_ctl" <<EOS
#!/bin/sh
case " \$* " in
*" start "*)
	while [ \$# -gt 0 ]; do [ "\$1" != -l ] || log=\$2; shift; done
	echo "FATAL:  fake server startup failure marker" >"\$log"
	exit 1
	;;
esac
exec $real/pg_ctl "\$@"
EOS
cat >"$WORK/pg_config" <<EOS
#!/bin/sh
if [ "\$1" = --bindir ]; then echo "$WORK/pgbin"; else exec "$PG_CONFIG" "\$@"; fi
EOS
chmod +x "$WORK"/pgbin/* "$WORK/pg_config"
PG_CONFIG=$WORK/pg_config AB_PORT=29969 "$REPO/bench/pg_ab/ab.sh" pgstart 1 a=$c1 b=$c2 >"$WORK/pgstart.out" 2>&1 && fail "Postgres: a server that did not start was measured"
check_kept "Postgres, server did not start" pgstart "fake server startup failure marker"
finish
