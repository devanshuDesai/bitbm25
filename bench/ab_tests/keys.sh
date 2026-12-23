#!/bin/sh
# Recheck 3 M7: the analysis A/B's log names a case by its place in the list and its text with
# `%`, space, tab, `|` and `=` written as %XX. Cases that differ only by a space against an
# underscore (`a b`, `a_b`), or by a `%` against its own escape (`100%`, `100%25`), are four cases
# with four keys, and a case listed twice is two. The old key turned spaces into underscores and
# pipes into colons, so `a b` and `a_b` shared one and the duplicate check failed the run.
# A case's backslashes reach the binary as written: `echo` in dash and in macOS's sh turned the `\b` of
# a regular expression into a backspace, so a run measured another expression and said nothing.
T=keys
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
export AB_CASES="analyze|a b|en
analyze|a_b|en
analyze|100%|en
analyze|100%25|en
analyze|a b|en
analyze|\\bx\\b|en"
"$REPO/bench/analysis_ab/ab.sh" keys 2 a=$c1 b=$c2 >"$WORK/keys.out" 2>&1 || fail "a run of cases that differ only by space or underscore failed: $(tail -3 "$WORK/keys.out")"
log=$(/bin/ls "$AB_LOGS"/ab-keys-*.log 2>/dev/null | head -1)
n=$(grep '^round=1 variant=a ' "$log" | sed 's/.* case=\([^ ]*\) .*/\1/' | sort -u | grep -c . || true)
[ "$n" = 6 ] || fail "round 1 of side a names $n distinct keys, not 6: $(grep '^round=1 variant=a ' "$log" | sed 's/.* case=\([^ ]*\) .*/\1/' | tr '\n' ' ')"
[ "$(grep -c '^# median ' "$log")" = 6 ] || fail "not six median lines: $(grep '^# median ' "$log")"
# each key decodes to its case, printed beside it
i=0
while IFS= read -r want; do
	i=$((i + 1))
	grep "^# median $i:" "$log" | grep -qF " ($want): instructions " || fail "case $i ($want) is not read back from its median line: $(grep "^# median $i:" "$log")"
done <<EOC
$AB_CASES
EOC
grep -q '^round=1 variant=a case=1:analyze%7Ca%20b%7Cen ' "$log" || fail "the key of case 1 is not 1:analyze%7Ca%20b%7Cen: $(grep '^round=1 variant=a ' "$log" | head -1)"
grep -qF 'round=1 variant=a case=6:analyze%7C\bx\b%7Cen ' "$log" || fail "the key of case 6 is not 6:analyze%7C\\bx\\b%7Cen: $(grep '^round=1 variant=a ' "$log" | sed -n 6p | od -c | head -8)"
grep -q '^round=1 variant=a case=4:analyze%7C100%2525%7Cen ' "$log" || fail "the key of case 4 is not 4:analyze%7C100%2525%7Cen: $(grep '^round=1 variant=a ' "$log" | sed -n 4p)"
finish
