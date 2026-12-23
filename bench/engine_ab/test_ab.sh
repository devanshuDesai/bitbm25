#!/bin/sh
# Two engine A/Bs started together on one AB_DIR, each with a side named head at its own commit,
# must each measure the commit it names (Task 9 fix round 3, H4); each side builds offline, and a
# side whose build resolved a package its commit's Cargo.lock doesn't pin is not measured.
#
#   bench/engine_ab/test_ab.sh        PASS, or FAIL and each mislabelled line; exit 0 or 1
#
# Cheap: a copy of ab.sh runs in a throwaway repository of three commits whose src/lib.rs holds
# an id (100, 111, 222), with a stub cargo first on PATH whose binary prints its tree's id as its
# phase instructions. The second run starts half a second after the first, while the first waits
# between its extraction and its build.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
R=$T/repo
mkdir -p "$R/bench/engine_ab" "$R/src" "$R/examples" "$R/tests" "$T/bin" "$T/logs"
cp "$HERE/ab.sh" "$HERE/main.rs" "$R/bench/engine_ab/"
cp "$HERE/../ab_lib.sh" "$R/bench/"
: >"$R/Cargo.lock"
: >"$R/examples/.keep"
: >"$R/tests/.keep"
printf '[package]\nname = "bitbm25"\nversion = "0.1.0"\n' >"$R/Cargo.toml"
g() { git -C "$R" -c user.name=test -c user.email=test@localhost -c commit.gpgsign=false -c core.hooksPath=/dev/null "$@"; }
g init -q
for id in 100 111 222; do
	echo "$id" >"$R/src/lib.rs"
	g add -A
	g commit -qm "id $id"
	g tag "c$id"
done

cat >"$T/bin/cargo" <<'EOF'
#!/bin/sh
# stub `cargo build --release --offline` in a bench crate: its binary prints the engine tree's id;
# with STUB_UNPINNED set it resolves a registry package the copied Cargo.lock doesn't pin
case " $* " in *" --offline "*) ;; *) echo "stub cargo: built online: $*" >&2; exit 1 ;; esac
[ -z "${STUB_UNPINNED:-}" ] || printf '\n[[package]]\nname = "memchr"\nversion = "9.9.9"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n' >>Cargo.lock
dep=$(sed -n 's/^bitbm25 = { path = "\([^"]*\)".*/\1/p' Cargo.toml)
id=$(cat "$dep/src/lib.rs")
out=${CARGO_TARGET_DIR:-target}/release
mkdir -p "$out"
printf '#!/bin/sh\nprintf "build_seconds\\t0.0010\\tphase_instructions\\t%s\\n"\n' "$id" >"$out/t9bench"
chmod +x "$out/t9bench"
echo "   Compiling bitbm25 v0.1.0 ($dep)"
echo "    Finished release"
EOF
chmod +x "$T/bin/cargo"

# the runs overlap on purpose: the default lock scope would hold the second behind the first's whole
# run, and nothing would race
ab() {
	env -u BUILD_LOCK AB_LOCK_SCOPE=measure PATH="$T/bin:$PATH" AB_DIR="$T/ab" AB_LOGS="$T/logs" BENCH_LOCK="$T/bench.lock" \
		sh "$R/bench/engine_ab/ab.sh" "$1" 1 "head=$2" base=c100 >"$T/$1.out" 2>&1
}
ab one c111 &
p1=$!
sleep 0.5
ab two c222 &
p2=$!
fail=0
wait "$p1" || { echo "run one failed:"; cat "$T/one.out"; fail=1; }
wait "$p2" || { echo "run two failed:"; cat "$T/two.out"; fail=1; }

# LABEL HEAD_ID: the run's head side names its commit and measures that commit's binary, and its
# base side c100's
check() {
	log=$(ls "$T/logs"/ab-"$1"-*.log) # the run's log; its sides' build outputs end in .txt
	named=$(sed -n 's/^# head=\([0-9a-f]*\):.*/\1/p' "$log")
	if [ "$(g rev-parse "$named^{commit}" 2>/dev/null)" != "$(g rev-parse "c$2^{commit}")" ]; then
		echo "run $1: the head side names commit '$named', not c$2's"
		fail=1
	fi
	bad=$(awk -v head="$2" '/^round=/ {
		v = ""; p = ""
		for (i = 1; i <= NF; i++) { split($i, kv, "="); if (kv[1] == "variant") v = kv[2]; if (kv[1] == "phase_instructions") p = kv[2] }
		want = (v == "head") ? head : 100
		if (p != want) print "  " $0 " (the binary of id " p ", want " want ")"
	}' "$log")
	if [ -n "$bad" ]; then
		echo "run $1 (head=c$2) measured another commit's binary:"
		echo "$bad"
		fail=1
	fi
}
[ "$fail" -eq 1 ] || { check one 111; check two 222; }

# A side whose build resolved a version its commit's Cargo.lock doesn't pin is not measured
# (Task 9 build: a fresh bench directory linked newer crates than BASE's and moved W0's build)
if env -u BUILD_LOCK STUB_UNPINNED=1 PATH="$T/bin:$PATH" AB_DIR="$T/ab" AB_LOGS="$T/logs" BENCH_LOCK="$T/bench.lock" \
	sh "$R/bench/engine_ab/ab.sh" three 1 head=c111 base=c100 >"$T/three.out" 2>&1; then
	echo "run three measured a side built with a package its Cargo.lock doesn't pin"
	fail=1
elif ! grep -q "not pinned: memchr 9.9.9" "$T/three.out"; then
	echo "run three failed for another reason:"
	cat "$T/three.out"
	fail=1
fi
if [ "$fail" -eq 0 ]; then echo PASS; else echo FAIL; fi
exit "$fail"
