#!/bin/sh
# fixes-fr7 GREEN runs, each at its fix commit (a copy of its tree, fr7-at.sh), one after another,
# each step's output in logs/fr7-green-<step>-<what>.log. Run the whole through fr7-run.sh, which
# takes the build lock once and the load gate. usage: sh fr7-green.sh STEP[@TAG]:SHA...
#   c2 new m2 i1 i2 m4 (the M4 test commit; its negative control is fr7-m4ctl.sh); a TAG goes
#   into the step's log names (fr7-green-<step><tag>-<what>.log), for a step run again at a later
#   commit
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools
L=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/logs
PKG=icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko
one() { # name sha subdir command...
	n=${1%%-*}$tag-${1#*-} r=$2; shift 2
	echo "# $n at $r: $* ($(date +%T))"
	sh $T/fr7-at.sh $r "$@" > $L/fr7-green-$n.log 2>&1
	rc=$?
	echo "# rc=$rc $(date +%T)" >> $L/fr7-green-$n.log
	echo "# $n rc=$rc: $(grep -E '^test result|passed|failed' $L/fr7-green-$n.log | tail -2 | tr '\n' ' ')"
}
mem() { one $1-memory $2 . cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1 --nocapture; }
pgt() { one $1-$3 $2 pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 $3; }
for a in "$@"; do
	step=${a%%:*} r=${a#*:}
	tag=; case $step in *@*) tag=${step#*@}; step=${step%@*} ;; esac
	case $step in
	c2)
		mem c2 $r
		one c2-lib $r . cargo test --offline --features $PKG --lib heap_bound
		;;
	new) mem new $r ;;
	m2)
		one m2-lib $r . cargo test --offline --features $PKG --lib cjk
		one m2-threads $r . cargo test --offline --features $PKG --test opencc_threads
		mem m2 $r
		;;
	i1) pgt i1 $r array_preparation_within_its_limit ;;
	i2) pgt i2 $r snippet_df ;;
	m4) pgt m4 $r an_insert_checks_no_recovery_state ;;
	*) echo "unknown step $step" ;;
	esac
done
