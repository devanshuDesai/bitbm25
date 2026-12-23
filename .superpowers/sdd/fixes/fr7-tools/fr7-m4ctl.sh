#!/bin/sh
# fixes-fr7 M4 negative control: the M4 test commit (SHA, $1) with aminsert's metapage read put back
# to `read_meta` (round 6's M4 had it ask the recovery state each row), in its own copy
# (fr7-red/SHA-m4ctl): an_insert_checks_no_recovery_state must FAIL there, so the test sees the
# cost it guards. Run it through fr7-run.sh (build lock, load gate).
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
sha=$(git -C $W rev-parse --short "$1^{commit}") || exit 2
dir=$X/fr7-red/$sha-m4ctl
if [ ! -d "$dir" ]; then
	mkdir -p "$dir.part" && git -C $W archive "$sha" | tar -x -m -C "$dir.part" && /bin/mv "$dir.part" "$dir" || exit 2
fi
f=$dir/pg/src/am.rs
python3 - "$f" <<'PY' || exit 2
import sys
p = sys.argv[1]; s = open(p).read()
old = 'crate::page::meta::read_meta_writing(&index)'
if s.count(old) == 1:
    open(p, 'w').write(s.replace(old, 'crate::page::meta::read_meta(&index)'))
elif s.count('crate::page::meta::read_meta(&index)') < 1:
    sys.exit('am.rs: no aminsert metapage read to put back')
PY
grep -n "read_meta" "$f"
find "$dir" -type f -exec touch {} + # the copy's own target directory, every file touched: see fr7-at.sh
export CARGO_TARGET_DIR=$X/fr7-red/pg-target
cd "$dir/pg" && env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 an_insert_checks_no_recovery_state
