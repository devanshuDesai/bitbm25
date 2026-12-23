#!/bin/sh
# fixes-fr5 close checks on the committed head, each command under the build lock. PART=engine
# runs the engine tests and warnings, PART=pg the Postgres checks; unset, both.
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr2-tools/env.sh
L=$W/.superpowers/sdd/fixes/logs
cd $W
if [ "${PART:-engine}" = engine ] || [ -z "${PART:-}" ]; then
echo "head=$(git rev-parse --short HEAD) status: $(git status --porcelain --untracked-files=no | wc -l) tracked changes; newest tracked source $(git ls-files src tests pg/src pg/t pg/sql pg/Cargo.toml Cargo.toml Cargo.lock bench | xargs stat -f '%m %Sm %N' | sort -n | tail -1 | cut -d' ' -f2-)" >$L/fr5-close-head.txt
/usr/bin/lockf -k $LOCK sh -c "cargo test >$L/fr5-close-engine-test.log 2>&1; echo rc=\$? >>$L/fr5-close-engine-test.log"
/usr/bin/lockf -k $LOCK sh -c "cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1 >$L/fr5-close-merge-memory.log 2>&1; echo rc=\$? >>$L/fr5-close-merge-memory.log"
fi
if [ "${PART:-pg}" = pg ] || [ -z "${PART:-}" ]; then
cd $W/pg
/usr/bin/lockf -k $LOCK sh -c "BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18 >$L/fr5-close-check18.log 2>&1; echo rc=\$? >>$L/fr5-close-check18.log"
/usr/bin/lockf -k $LOCK sh -c "env -u BITBM25_PREV_INSTALL PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29717 ./check.sh 17 >$L/fr5-close-check17.log 2>&1; echo rc=\$? >>$L/fr5-close-check17.log"
fi
cd $W
if [ "${PART:-engine}" = engine ] || [ -z "${PART:-}" ]; then
/usr/bin/lockf -k $LOCK sh -c "OUTDIR=$L/warnings-fr5 sh $W/.superpowers/sdd/fixes/warnings.sh >$L/fr5-close-warnings.log 2>&1"
fi
echo "end ${PART:-all}: head=$(git rev-parse --short HEAD) status: $(git status --porcelain --untracked-files=no | wc -l) tracked changes, $(date '+%F %T')" >>$L/fr5-close-head.txt

