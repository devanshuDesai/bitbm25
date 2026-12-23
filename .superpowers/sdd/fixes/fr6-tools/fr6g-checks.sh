#!/bin/sh
# fr6g-checks.sh: fixes-fr6 phase 2g, the engine checks on the committed head, each command under
# the build lock with its output in logs/fr6-p2g-<name>.log (a header names the head and its
# tracked changes; rc= ends it): default cargo test; merge_memory with its features; tests/memory.rs
# and the lib tests with the packaged tokenizers (and oracle); cargo check --tests warnings over the
# six round-5 feature sets and the packaged set; pg's cargo check for pg18 (and its tests).
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
PKG=icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko
run() { # NAME DIR COMMAND
	name=$1; log=$X/logs/fr6-p2g-$1.log; dir=$2; shift 2
	echo "# $(git -C $W rev-parse --short HEAD) $(git -C $W status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T'); $*" > $log
	/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $dir && $* >>$log 2>&1; echo rc=\$? >>$log"
	echo "$name: $(tail -1 $log)"
}
room
run test-default $W cargo test --offline
run merge-memory $W cargo test --offline --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1
run pkg-memory $W cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1
run pkg-lib $W cargo test --offline --features $PKG --lib
for f in "" oracle measure negative_control fail_reservation oracle,fail_reservation,negative_control $PKG; do
	n=warn-$(echo "x$f" | tr , -)
	run $n $W cargo check --offline --tests --features "'$f'"
	echo "  features=[$f] warning lines=$(grep -c '^warning' $X/logs/fr6-p2g-$n.log) error lines=$(grep -c '^error' $X/logs/fr6-p2g-$n.log)"
done
run pg-check18 $W/pg cargo check --offline --features pg18
run pg-check18-tests $W/pg cargo check --offline --tests --features pg18,pg_test
