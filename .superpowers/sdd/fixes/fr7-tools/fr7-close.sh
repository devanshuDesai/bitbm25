#!/bin/sh
# fr7-close.sh (a copy of fr6-tools/fr6-close.sh): fixes-fr7 close on the committed head, round 5's
# checks.sh plus the packaged tokenizers' tests and warnings, and M2's thread guard
# (tests/opencc_threads.rs, which only a chinese-convert build compiles). Each command runs under
# the shared build lock with its output in logs/fr7-close-<name>.log (a header names the head and
# its tracked changes; rc= ends it).
# PART=engine runs the engine tests and warnings, PART=pg the Postgres checks; unset, both.
# FR6_CLOSE_TAG (default empty) goes into every log name: logs/fr7-close<TAG>-<name>.log.
# FR6_LOAD_GATE: each step waits for a 1-minute load average under it before it starts (default 8).
# FR6_CLOSE_SKIP: step names not run (each logged as skipped), for a close resumed after a step
# that finished under an earlier start. Never edit this file while a close runs it: sh reads it as
# it goes.
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr6-tools
. $T/fr6-env.sh
FR6_LOAD_GATE=${FR6_LOAD_GATE:-8}
export PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5
PKG=icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko
L=$X/logs
C=fr7-close${FR6_CLOSE_TAG:-}
H=$L/$C-head.txt
run() { # NAME DIR COMMAND
	name=$1; log=$L/$C-$1.log; dir=$2; shift 2
	case " ${FR6_CLOSE_SKIP:-} " in *" $name "*) echo "$name: skipped (FR6_CLOSE_SKIP)"; return ;; esac
	room
	# FR6_LOAD_GATE (12-22): the step waits for a 1-minute load average under it before it takes
	# the lock (the controller's rule for correctness steps), checked once a minute
	while [ -n "${FR6_LOAD_GATE:-}" ] && [ "$(sysctl -n vm.loadavg | awk -v q="$FR6_LOAD_GATE" '{ print ($2 < q) }')" != 1 ]; do
		echo "$name: waiting for a 1-minute load average under $FR6_LOAD_GATE: $(sysctl -n vm.loadavg) $(date '+%F %T')"
		sleep 60
	done
	echo "# $(git -C $W rev-parse --short HEAD) $(git -C $W status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T'); $*" > $log
	/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $dir && $* >>$log 2>&1; echo rc=\$? >>$log"
	echo "$name: $(tail -1 $log)"
}
part() { [ -z "${PART:-}" ] || [ "$PART" = "$1" ]; }
echo "start ${PART:-all}: head=$(git -C $W rev-parse --short HEAD) status: $(git -C $W status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; newest tracked source $(cd $W && git ls-files src tests pg/src pg/t pg/sql pg/Cargo.toml pg/Cargo.lock Cargo.toml Cargo.lock bench | xargs stat -f '%m %Sm %N' | sort -n | tail -1 | cut -d' ' -f2-); $(date '+%F %T')" >>$H
if part engine; then
	run engine-test $W cargo test --offline
	run merge-memory $W cargo test --offline --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1
	run pkg-memory $W cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1
	run pkg-lib $W cargo test --offline --features $PKG --lib
	run pkg-threads $W cargo test --offline --features $PKG --test opencc_threads
fi
if part pg; then
	run check18 $W/pg env -u PG_CONFIG BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGPORT=29718 ./check.sh 18
	run check17 $W/pg env -u PG_CONFIG -u BITBM25_PREV_INSTALL PGPORT=29717 ./check.sh 17
fi
if part engine; then
	run warnings $W env OUTDIR=$L/warnings-$C sh $X/warnings.sh
	run warn-pkg $W cargo check --offline --tests --features $PKG
	echo "  features=[$PKG] warning lines=$(grep -c '^warning' $L/$C-warn-pkg.log) error lines=$(grep -c '^error' $L/$C-warn-pkg.log)"
fi
echo "end ${PART:-all}: head=$(git -C $W rev-parse --short HEAD) status: $(git -C $W status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T')" >>$H
