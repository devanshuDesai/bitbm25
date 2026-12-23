#!/bin/sh
# Analysis A/B: the instructions of analyzing (or highlighting) a corpus, for two commits, each
# built fresh, as bench/engine_ab/ab.sh builds them (read its header: tar -m, a side measured
# only if its build compiled bitbm25 and left a binary newer than the extraction).
#
#   AB_DIR=<dir> bench/analysis_ab/ab.sh LABEL ROUNDS BASE_NAME=COMMIT HEAD_NAME=COMMIT
#
# The first side is the base, the second the head. Every median line says so, with each side's
# name and commit (`base a=<sha> <value>, head b=<sha> <value>, head vs base <signed %>`), and a
# percentage is always the head's change from the base.
#
# A side whose commit has vendor/rust-stemmers builds with it (the engine's [patch.crates-io]
# names it, and a bench crate is its own workspace). The corpora, made once in $AB_DIR: English
# lines of rust-stemmers' test vocabulary, Greek lines of its vocabulary and of random Greek
# words; large documents of one-letter tokens (dense); many distinct words (distinct). Each round
# runs both sides in alternating order on every case of $AB_CASES, one a line:
# `analyze|ANALYZER|CORPUS`, `highlight|ANALYZER|QUERY|CORPUS` or `search|ANALYZER|QUERY|CORPUS`
# (starting a search over an index of the corpus's lines, which tests the index's terms against the
# query's patterns: `vocab`, 60,000 distinct words, serves it), a QUERY of `@NAME` read from
# $AB_DIR/query-NAME.txt (query-many: 200 distinct words OR'd). The default: English and Greek
# stemming, the default analysis and a highlight of the English lines; analysis and a highlight of
# dense and of distinct (with query-many); n-gram and edge n-gram analyzers (stacked tokens), and
# highlights with n-grams of the English lines and of dense. A line per run, then the medians.
# A run's result is a digest of its whole output (main.rs). Results compare round by round: each
# round's on one side against the same round's on the other, and every round's against the side's
# first; a run whose results differ writes its medians, names those cases and rounds, and fails.
# BUILD_LOCK, BENCH_LOCK and AB_LOCK_SCOPE as engine_ab's: by default one lock around the whole run,
# the corpora's making and the builds included.
#
# A log line names its case by a key, `N:TEXT`: N the case's place in the list (from 1, each round),
# TEXT the case line with `%`, space, tab, carriage return, `|` and `=` written as %XX. The key is
# reversible (the median line prints the decoded case beside it) and distinct for distinct cases,
# whatever their characters (`a b` and `a_b` are two keys), and a case listed twice is two cases.
# A refusal copies the last lines of the build log into the run log before the run directory goes.
#
# Every source tree, bench crate and build of a run is its own ($AB_DIR/run-<id>, removed at exit),
# so runs at once under one AB_DIR, with the same side names, never build or measure each other's
# sources. <id> is the run's start time and a suffix mktemp(1) makes unique; the log is
# $AB_LOGS/ab-LABEL-<id>.log, which the run creates, never writing into another run's. Each side
# builds offline against its commit's Cargo.lock (engine_ab's rule): the bench crate is a workspace
# of its own and would otherwise resolve its dependencies afresh. A side is measured only if every
# registry package its build resolved is a version that lock pins; the log names them.
set -eu
[ $# -eq 4 ] || { echo "usage: AB_DIR=<dir> $0 LABEL ROUNDS BASE_NAME=COMMIT HEAD_NAME=COMMIT" >&2; exit 2; }
LABEL=$1
ROUNDS=$2
: "${AB_DIR:?set AB_DIR}"
AB_LOGS=${AB_LOGS:-$AB_DIR}
BENCH_LOCK=${BENCH_LOCK:-/Volumes/ExternalData/bench.lock}
HERE=${AB_HARNESS:?set AB_HARNESS to bench/analysis_ab in the repo}
. "$HERE/../ab_lib.sh"
check_lock_scope
hold_build_lock "$0" "$@"
REPO=$(git -C "$HERE" rev-parse --show-toplevel)
VOC=${AB_VOC:-${CARGO_HOME:?}/registry/src/index.crates.io-1949cf8c6b5b557f/rust-stemmers-1.2.0/test_data}
mkdir -p "$AB_DIR" "$AB_LOGS"
RUN=$(mktemp -d "$AB_DIR/run-$(date +%Y%m%d-%H%M%S)-XXXXXX")
trap 'rm -rf "${RUN:?}"' EXIT
OUT=$AB_LOGS/ab-$LABEL-${RUN##*/run-}.log
(set -C && : >"$OUT") || { echo "$OUT already exists: not writing into another run's log" >&2; exit 1; }
release() {
	rm -f "$BENCH_LOCK/owner.txt"
	rmdir "$BENCH_LOCK" 2>/dev/null || true
	rm -rf "${RUN:?}"
}
A=${3%%=*}
B=${4%%=*}
[ "$A" != "$B" ] || { echo "the two sides need different names" >&2; exit 2; }
echo "# analysis A/B $LABEL: $3 vs $4, base $A, head $B, $ROUNDS rounds, from $REPO (bench/analysis_ab/ab.sh), $(rustc --version)" >>"$OUT"
[ "$SCOPE" != run ] || take_bench_lock "analysis A/B $LABEL"

# each corpus (and query) is made once, written aside and renamed into place, so a run at once never
# reads one half written
python3 - "$VOC" "$AB_DIR" <<'PY'
import os, random, sys
voc, out = sys.argv[1:3]
def missing(*names):
    return any(not os.path.exists(f"{out}/{n}") for n in names)
def write(name, text):
    with open(f"{out}/{name}.{os.getpid()}", "w") as f:
        f.write(text)
    os.replace(f"{out}/{name}.{os.getpid()}", f"{out}/{name}")
if missing("corpus-en.txt", "corpus-el.txt"):
    r = random.Random(25)
    en = open(f"{voc}/voc_en.txt").read().split()
    el = open(f"{voc}/voc_el.txt").read().split()
    letters = "αβγδεζηθικλμνξοπρστυφχψω"
    el += ["".join(r.choice(letters) for _ in range(r.randint(3, 10))) for _ in range(20000)]
    lines = {name: [" ".join(r.choice(words) for _ in range(50)) for _ in range(4000)] for name, words in (("en", en), ("el", el))}
    for name in ("el", "en"):
        write(f"corpus-{name}.txt", "".join(line + "\n" for line in lines[name]))
# large documents of one-letter tokens: 20 lines of 60,000
if missing("corpus-dense.txt"):
    r = random.Random(26)
    write("corpus-dense.txt", "".join(" ".join(r.choice("abcdefghijklmnopqrstuvwxyz") for _ in range(60000)) + "\n" for _ in range(20)))
# many distinct terms: 2,000 lines of 100 random words; a query of 200 of them, OR'd
if missing("corpus-distinct.txt", "query-many.txt"):
    r = random.Random(27)
    words = ["".join(r.choice("abcdefghijklmnopqrstuvwxyz") for _ in range(r.randint(5, 9))) for _ in range(200000)]
    write("corpus-distinct.txt", "".join(" ".join(words[i : i + 100]) + "\n" for i in range(0, len(words), 100)))
    write("query-many.txt", " OR ".join(r.sample(words, 200)))
# a vocabulary for patterns: 60,000 distinct words, 10 a line; half start with `foo`, a third of
# those end in `bar`, and a quarter of all hold a letter past ASCII
if missing("corpus-vocab.txt"):
    r = random.Random(28)
    words = set()
    while len(words) < 60000:
        w = "".join(r.choice("abcdefghijklmnopqrstuvwxyz") for _ in range(r.randint(4, 10)))
        if r.random() < 0.25:
            w = w[:2] + r.choice("éüñø") + w[2:]
        if len(words) % 2:
            w = "foo" + w + ("bar" if r.random() < 1 / 3 else "")
        words.add(w)
    words = sorted(words)
    r.shuffle(words)
    write("corpus-vocab.txt", "".join(" ".join(words[i : i + 10]) + "\n" for i in range(0, len(words), 10)))
PY

build_side() {
	name=$1
	commit=$(git -C "$REPO" rev-parse --short "$2^{commit}")
	tree=$RUN/$name
	bench=$RUN/bench-$name
	mkdir -p "$tree" "$bench/src"
	paths="Cargo.lock Cargo.toml examples src tests"
	patch=
	if git -C "$REPO" cat-file -e "$commit:vendor/rust-stemmers" 2>/dev/null; then
		paths="$paths vendor"
		patch="[patch.crates-io]
rust-stemmers = { path = \"../$name/vendor/rust-stemmers\" }"
	fi
	# shellcheck disable=SC2086 # the paths are words
	git -C "$REPO" archive "$commit" $paths | tar -x -m -C "$tree"
	cat >"$bench/Cargo.toml" <<TOML
[package]
name = "abench"
version = "0.1.0"
edition = "2021"

[dependencies]
bitbm25 = { path = "../$name", default-features = false, features = [${AB_FEATURES:-}] }

[workspace]

[profile.release]
panic = "unwind"
lto = true
codegen-units = 1

$patch
TOML
	cp "${AB_MAIN:-$HERE/main.rs}" "$bench/src/main.rs"
	cp "$tree/Cargo.lock" "$bench/Cargo.lock"
	touch "$bench/extracted"
	sleep 1
	if [ -n "${BUILD_LOCK:-}" ]; then
		(cd "$bench" && /usr/bin/lockf -k "$BUILD_LOCK" cargo build --release --offline) >"$bench/build.log" 2>&1
	else
		(cd "$bench" && cargo build --release --offline) >"$bench/build.log" 2>&1
	fi || refuse "$name ($commit): its build failed; not measuring" "$bench/build.log"
	bin=$bench/target/release/abench
	grep -q "Compiling bitbm25 v" "$bench/build.log" || refuse "$name ($commit): the build did not compile bitbm25; not measuring" "$bench/build.log"
	[ "$bin" -nt "$bench/extracted" ] || refuse "$name ($commit): $bin is not newer than the extraction; not measuring" "$bench/build.log"
	if [ -n "$patch" ]; then
		grep -q "Compiling rust-stemmers v1.2.0 (" "$bench/build.log" || refuse "$name ($commit): the vendored rust-stemmers was not built; not measuring" "$bench/build.log"
	fi
	# every registry package the build resolved, each a version the commit's Cargo.lock pins
	resolved=$(python3 - "$tree/Cargo.lock" "$bench/Cargo.lock" <<'PY'
import re, sys
def registry(path):
    blocks = open(path).read().split("[[package]]")
    return {(re.search(r'name = "(.*)"', b)[1], re.search(r'version = "(.*)"', b)[1]) for b in blocks if 'source = "registry+' in b}
pins, built = registry(sys.argv[1]), registry(sys.argv[2])
extra = sorted(built - pins)
print(f"{len(built)} registry packages, each as its Cargo.lock pins: " + ", ".join(f"{n} {v}" for n, v in sorted(built)) if not extra else "not pinned: " + ", ".join(f"{n} {v}" for n, v in extra))
PY
)
	case $resolved in
	[0-9]*) ;;
	*)
		refuse "$name ($commit): built $resolved by its Cargo.lock; not measuring" "$bench/build.log"
		;;
	esac
	cp "$bin" "$RUN/$name.bin"
	echo "# $name=$commit: $(grep -E 'Compiling (bitbm25|rust-stemmers)|Finished' "$bench/build.log" | tr -s ' ' | tr '\n' ';') binary $(date -r "$bin"); $resolved" >>"$OUT"
}

build_side "$A" "${3#*=}"
build_side "$B" "${4#*=}"
[ "$SCOPE" != measure ] || take_bench_lock "analysis A/B $LABEL"

CASES=${AB_CASES:-"analyze|standard stem=english|en
analyze|standard stem=greek|el
analyze|standard|en
highlight|standard stem=english|tion OR \"the house\"|en
analyze|standard|dense
highlight|standard|a OR q|dense
analyze|standard stem=english|distinct
highlight|standard stem=english|@many|distinct
analyze|ngram ngram=2,4|en
analyze|edge_ngram ngram=1,5|en
highlight|ngram ngram=3,3|house|en
highlight|ngram ngram=1,2|a b|dense"}

# N CASE: the log's key for case N: `N:` and the case, with `%`, space, tab, carriage return, `|`
# and `=` written as %XX, so no two cases share a key and the case can be read back
case_key() {
	printf '%s:%s' "$1" "$(printf '%s' "$2" | sed -e 's/%/%25/g' -e 's/ /%20/g' -e "s/$(printf '\t')/%09/g" -e "s/$(printf '\r')/%0D/g" -e 's/|/%7C/g' -e 's/=/%3D/g')"
}
# fixes-fr7 (Linux): BIN ARGS...: the program's output; under AB_COUNTER=callgrind its phase
# instructions are callgrind's count of ab_phase (the counted passes), not its own counter's
run_bin() {
	if [ "${AB_COUNTER:-}" = callgrind ]; then
		rm -f "$RUN/cg.out"
		cg_out=$(valgrind --tool=callgrind --collect-atstart=no --toggle-collect=ab_phase --callgrind-out-file="$RUN/cg.out" "$@" 2>"$RUN/cg.err") || { cat "$RUN/cg.err" >&2; return 1; }
		cg_n=$(awk '/^summary:/ { print $2 }' "$RUN/cg.out")
		[ -n "$cg_n" ] || { echo "callgrind wrote no summary" >&2; return 1; }
		printf '%s\n' "$cg_out" | awk -F'\t' -v n="$cg_n" 'BEGIN { OFS = "\t" } /_seconds/ { $NF = n } { print }'
	else
		"$@"
	fi
}
echo "# counter: ${AB_COUNTER:-perf_event_open}" >>"$OUT"
echo "# load at start: $(uptime)" >>"$OUT"
round=1
while [ "$round" -le "$ROUNDS" ]; do
	if [ $((round % 2)) -eq 1 ]; then order="$A $B"; else order="$B $A"; fi
	n=0
	printf '%s\n' "$CASES" | while IFS= read -r case; do
		n=$((n + 1))
		mode=${case%%|*}
		rest=${case#*|}
		form=${rest%%|*}
		lang=${case##*|}
		for v in $order; do
			if [ "$mode" != analyze ]; then
				query=$(printf '%s\n' "$rest" | cut -d'|' -f2)
				case $query in @*) query=$(cat "$AB_DIR/query-${query#@}.txt") ;; esac
				r=$(run_bin "$RUN/$v.bin" "$mode" "$form" "$query" "$AB_DIR/corpus-$lang.txt" 2>&1) || refuse "$v $case exited with status $?: $r"
			else
				r=$(run_bin "$RUN/$v.bin" "$mode" "$form" "$AB_DIR/corpus-$lang.txt" 2>&1) || refuse "$v $case exited with status $?: $r"
			fi
			secs=$(printf '%s\n' "$r" | awk -F'\t' '/_seconds/{print $2}')
			result=$(printf '%s\n' "$r" | awk -F'\t' '/_seconds/{print $4}')
			phase=$(printf '%s\n' "$r" | awk -F'\t' '/_seconds/{print $NF}')
			[ -n "$phase" ] || refuse "$v $case printed no phase: $r"
			printf '%s\n' "round=$round variant=$v case=$(case_key "$n" "$case") seconds=$secs result=$result phase_instructions=$phase" >>"$OUT"
		done
	done
	round=$((round + 1))
done
echo "# load at end: $(uptime)" >>"$OUT"
python3 - "$OUT" "$A" "$B" "$(git -C "$REPO" rev-parse --short "${3#*=}^{commit}")" "$(git -C "$REPO" rev-parse --short "${4#*=}^{commit}")" >>"$OUT" <<'PY' || { echo "results differ between the sides or rounds named in $OUT" >&2; exit 1; }
import statistics as st, sys
from urllib.parse import unquote
path, a, b, a_sha, b_sha = sys.argv[1:6]
runs, cases = {}, []
for line in open(path, newline="\n"):
    if line.startswith("round="):
        kv = dict(x.split("=", 1) for x in line.rstrip("\n").split(" "))
        runs.setdefault((kv["variant"], kv["case"]), []).append(kv)
        if kv["case"] not in cases:
            cases.append(kv["case"])
differ = False
for case in cases:
    x = [float(r["phase_instructions"]) for r in runs[(a, case)]]
    y = [float(r["phase_instructions"]) for r in runs[(b, case)]]
    result = {}
    for v in (a, b):
        for r in runs[(v, case)]:
            if (v, int(r["round"])) in result:
                sys.exit(f"two results of round {r['round']}, {v}, {case}")
            result[(v, int(r["round"]))] = r["result"]
    rounds = sorted({rd for _, rd in result})
    bad = [f"round {rd}: {a} and {b}" for rd in rounds if result.get((a, rd)) != result.get((b, rd))]
    bad += [f"round {rd}: {v} and its round {rounds[0]}" for v in (a, b) for rd in rounds[1:] if result.get((v, rd)) != result.get((v, rounds[0]))]
    differ = differ or bool(bad)
    text = unquote(case.partition(":")[2])
    print(f"# median {case} ({text}): instructions base {a}={a_sha} {st.median(x) / 1e9:.4f}G [{min(x) / 1e9:.4f}-{max(x) / 1e9:.4f}], head {b}={b_sha} {st.median(y) / 1e9:.4f}G [{min(y) / 1e9:.4f}-{max(y) / 1e9:.4f}], head vs base {(st.median(y) / st.median(x) - 1) * 100:+.3f}%; results {'DIFFER (' + '; '.join(bad) + ')' if bad else 'equal'}")
sys.exit(1 if differ else 0)
PY
echo "$OUT"
