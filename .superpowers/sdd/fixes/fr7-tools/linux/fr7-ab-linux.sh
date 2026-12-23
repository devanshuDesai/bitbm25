#!/bin/sh
# fixes-fr7: the round's timed A/Bs on Linux x86 (fr7-tools/fr7-ab-linux.md): HEAD against BASE
# (default a893e4c, the round's code head, against 98eb1cb) for each stage named, in order:
#   pg      the highlight workloads in Postgres (fr3-ab-highlight-setup.sql, -cases.txt)
#   i12     round 6's array and snippet-df workloads (fr6-ab-i12-setup.sql, -cases.txt)
#   cjkpg   converted Chinese in Postgres, features icu,jieba,chinese-convert (linux/cjk-*)
#   eng     the round's engine cases (fr7-ab-engine-cases.txt), the same features
#   cjkeng  round 6's CJK engine cases without Lindera (linux/cjk-engine-cases.txt)
#   ana     the analysis harness's default cases and a dense highlight that marks nothing
#   regex   fix round 9's regular expressions over a vocabulary (fr9-tools/fr9-ab-engine-cases.txt)
#   words   fix round 10's two tokenizers, a list of words and words of letters (fr10-ab-engine-cases.txt)
# The harnesses are this directory's Linux copies (make-linux.py writes them from the repo's):
# perf_event_open or `perf stat` for macOS's proc_pid_rusage, and AB_COUNTER=callgrind for the
# engine stages where perf_event_open is not allowed. Each stage waits for a 5-minute load average
# under 4 (/proc/loadavg). No build lock is taken (BUILD_LOCK unset); BENCH_LOCK is a directory
# under AB_ROOT.
#
# usage: sh fr7-ab-linux.sh STAGE...
# env:   PG_CONFIG   a release Postgres 18 (no asserts) that `cargo pgrx init --pg18` was given
#        AB_ROOT     runs, logs and corpora (default $HOME/fr7-ab)
#        HEAD, BASE  commits (default a893e4c, 98eb1cb); ROUNDS (default 6; 2 under callgrind)
#        AB_PORT     the Postgres A/Bs' ports, AB_PORT and AB_PORT + 1 (default 29776)
#        AB_COUNTER  callgrind: the engine stages count under valgrind
set -eu
L=$(cd "$(dirname "$0")" && pwd)
REPO=$(git -C "$L" rev-parse --show-toplevel)
X=$REPO/.superpowers/sdd/fixes
HEAD=${HEAD:-a893e4c}
BASE=${BASE:-98eb1cb}
AB_ROOT=${AB_ROOT:-$HOME/fr7-ab}
if [ "${AB_COUNTER:-}" = callgrind ]; then ROUNDS=${ROUNDS:-2}; else ROUNDS=${ROUNDS:-6}; fi
: "${PG_CONFIG:?set PG_CONFIG to a release Postgres 18}" "${CARGO_HOME:=$HOME/.cargo}"
export CARGO_HOME PG_CONFIG
REG=$(ls -d "$CARGO_HOME"/registry/src/index.crates.io-* | head -1)
export AB_LOGS=$AB_ROOT/logs BENCH_LOCK=$AB_ROOT/bench.lock AB_LOCK_SCOPE=run
export FR6_CORPORA=$AB_ROOT/corpora
unset BUILD_LOCK
mkdir -p "$AB_LOGS" "$FR6_CORPORA" "$AB_ROOT/ab-analysis"
FEATURES='"icu", "jieba", "chinese-convert"'

# the CJK corpora (zh, zhlong, fr, vi, vinfd): from the registry's rust-stemmers 1.2.0 and
# ferrous-opencc 0.4.0, the same bytes as the Mac's (each corpus's digest is printed)
AB_REGISTRY=$REG python3 "$L/corpora.py" "$FR6_CORPORA" "$AB_ROOT/ab-analysis"

quiet() {
	until awk '{ exit !($2 < 4) }' /proc/loadavg; do
		echo "waiting for a 5-minute load average under 4: $(cat /proc/loadavg) $(date '+%T')"
		sleep 60
	done
}

pg() { # LABEL SETUP CASES [FEATURES]
	AB_DIR=$AB_ROOT/ab-pg AB_PORT=${AB_PORT:-29776} AB_SETUP=$2 AB_CASES=$3 AB_PGRX_FEATURES=${4:-} \
		AB_HARNESS=$REPO/bench/pg_ab AB_INSTRUCTIONS=$L/instructions.py \
		sh "$L/pg_ab.sh" "fr7-linux-$1-$BASE" "$ROUNDS" "base=$BASE" "head=$HEAD"
}

ana() { # LABEL FEATURES CASES
	AB_DIR=$AB_ROOT/ab-analysis AB_FEATURES=$2 AB_CASES=$3 AB_HARNESS=$REPO/bench/analysis_ab \
		AB_MAIN=$L/analysis_main.rs AB_VOC=$REG/rust-stemmers-1.2.0/test_data \
		sh "$L/analysis_ab.sh" "fr7-linux-$1-$BASE" "$ROUNDS" "base=$BASE" "head=$HEAD"
}

for stage in "$@"; do
	quiet
	echo "stage $stage: $(cat /proc/loadavg) $(date '+%T')"
	rc=0
	case $stage in
	pg) pg highlight "$X/fr3-ab-highlight-setup.sql" "$X/fr3-ab-highlight-cases.txt" || rc=$? ;;
	i12) pg i12 "$X/fr6-ab-i12-setup.sql" "$X/fr6-ab-i12-cases.txt" || rc=$? ;;
	cjkpg) pg cjkpg "$L/cjk-setup.sql" "$L/cjk-cases.txt" icu,jieba,chinese-convert || rc=$? ;;
	eng) ana fr7eng "$FEATURES" "$(grep -v '^#' "$X/fr7-tools/fr7-ab-engine-cases.txt")" || rc=$? ;;
	cjkeng) ana cjkeng "$FEATURES" "$(grep -v '^#' "$L/cjk-engine-cases.txt")" || rc=$? ;;
	ana)
		cases=$(sed -n '/^CASES=\${AB_CASES:-"/,/"}$/p' "$REPO/bench/analysis_ab/ab.sh" | sed -e 's/^CASES=\${AB_CASES:-"//' -e 's/"}$//' -e 's/\\"/"/g')
		ana analysis "" "$cases
highlight|standard|zz|dense" || rc=$?
		;;
	regex) ana regex "" "$(grep -v '^#' "$X/fr9-tools/fr9-ab-engine-cases.txt")" || rc=$? ;;
	words) ana words "" "$(grep -v '^#' "$X/fr9-tools/fr10-ab-engine-cases.txt")" || rc=$? ;;
	*) echo "unknown stage $stage"; rc=2 ;;
	esac
	echo "stage $stage rc=$rc $(cat /proc/loadavg) $(date '+%T')"
done
grep -h "^# median" "$AB_LOGS"/ab-fr7-linux-*.log 2>/dev/null || true
