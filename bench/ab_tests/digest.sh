#!/bin/sh
# fixes-fr2 finding 9: the analysis A/B's result is a digest of the actual output. abench, built
# for real (debug, under BUILD_LOCK when set) against this tree, tells apart corpora whose tokens'
# lengths sum alike (`ab cd`, `abcd`) and whose highlights hold as many marks (`apple pie`,
# `pie apple`), and gives one corpus one result.
T=digest
LOCK=${BUILD_LOCK:-}
CARGO_PATH=$PATH
. "$(dirname "$0")/common.sh"
crate=$WORK/abench
mkdir -p "$crate/src"
patch=
if [ -d "$REPO/vendor/rust-stemmers" ]; then
	patch="[patch.crates-io]
rust-stemmers = { path = \"$REPO/vendor/rust-stemmers\" }"
fi
cat >"$crate/Cargo.toml" <<TOML
[package]
name = "abench"
version = "0.1.0"
edition = "2021"

[dependencies]
bitbm25 = { path = "$REPO", default-features = false }

[workspace]

$patch
TOML
cp "$REPO/bench/analysis_ab/main.rs" "$crate/src/main.rs"
cp "$REPO/Cargo.lock" "$crate/Cargo.lock"
export CARGO_TARGET_DIR="$REPO/target/ab-digest-test"
build="cargo build --offline --manifest-path $crate/Cargo.toml"
if [ -n "$LOCK" ]; then
	PATH=$CARGO_PATH /usr/bin/lockf -k "$LOCK" $build >"$WORK/build.log" 2>&1
else
	PATH=$CARGO_PATH $build >"$WORK/build.log" 2>&1
fi || {
	fail "abench did not build: $(tail -5 "$WORK/build.log")"
	finish
}
# MODE ARGS..: abench's result
result() { "$CARGO_TARGET_DIR/debug/abench" "$@" | awk -F'\t' '/_seconds/{print $4}'; }
printf 'ab cd\n' >"$WORK/split.txt"
printf 'abcd\n' >"$WORK/joined.txt"
printf 'apple pie\n' >"$WORK/first.txt"
printf 'pie apple\n' >"$WORK/last.txt"
s=$(result analyze standard "$WORK/split.txt")
j=$(result analyze standard "$WORK/joined.txt")
[ -n "$s" ] && [ "$s" != "$j" ] || fail "the analyses of 'ab cd' and 'abcd' give one result, $s"
[ "$s" = "$(result analyze standard "$WORK/split.txt")" ] || fail "one corpus analyzed twice gives two results"
f=$(result highlight standard apple "$WORK/first.txt")
l=$(result highlight standard apple "$WORK/last.txt")
[ -n "$f" ] && [ "$f" != "$l" ] || fail "the highlights of 'apple pie' and 'pie apple' give one result, $f"
[ "$f" = "$(result highlight standard apple "$WORK/first.txt")" ] || fail "one corpus highlighted twice gives two results"
finish
