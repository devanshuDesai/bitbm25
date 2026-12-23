#!/bin/sh
# fixes-fr8 item 10: builds one engine test binary in the current directory (the worktree, or a
# commit's copy through fr7-at.sh) and runs it N times at --test-threads=T, counting the runs that
# fail and printing each distinct failure once. Run it through fr7-run.sh (the build lock and the
# load gate). usage: sh fr8-loop.sh TEST FEATURES N T [libtest args...]
t=$1 f=$2 n=$3 th=$4; shift 4
exe=$(cargo test --offline --features "$f" --test "$t" --no-run --message-format=json 2>/dev/null | python3 -c '
import json, sys
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("executable") and m["target"]["name"] == sys.argv[1]: print(m["executable"])' "$t" | tail -1)
[ -x "$exe" ] || { echo "no binary for $t"; exit 2; }
echo "# $exe, $n runs at --test-threads=$th $*"
out=$(mktemp) all=$(mktemp) bad=0 i=0
while [ $i -lt "$n" ]; do
	i=$((i + 1))
	"$exe" --test-threads="$th" "$@" > "$out" 2>&1 || { bad=$((bad + 1)); grep -E "past its heap|panicked at|made [0-9]+ alloc|FAILED|over budget" "$out" >> "$all"; }
done
echo "# $t: $bad of $n runs failed at --test-threads=$th"
sort "$all" | uniq -c | sort -rn | head -20
rm -f "$out" "$all"
