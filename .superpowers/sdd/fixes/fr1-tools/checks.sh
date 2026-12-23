#!/bin/sh
# fixes-fr1 final checks on the committed head, each command under the build lock
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr1-tools/env.sh
L=$W/.superpowers/sdd/fixes/logs
cd $W
echo "head=$(git rev-parse --short HEAD) status: $(git status --porcelain --untracked-files=no | wc -l) tracked changes; newest tracked source $(git ls-files src tests pg/src pg/t pg/sql pg/Cargo.toml Cargo.toml Cargo.lock bench | xargs stat -f '%m %Sm %N' | sort -n | tail -1 | cut -d' ' -f2-)" >$L/final-fr1-head.txt
/usr/bin/lockf -k $LOCK sh -c "cargo test >$L/final-fr1-engine-test.log 2>&1; echo rc=\$? >>$L/final-fr1-engine-test.log"
/usr/bin/lockf -k $LOCK sh -c "cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1 >$L/final-fr1-merge-memory.log 2>&1; echo rc=\$? >>$L/final-fr1-merge-memory.log"
cd $W/pg
/usr/bin/lockf -k $LOCK sh -c "BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18 >$L/final-fr1-check18.log 2>&1; echo rc=\$? >>$L/final-fr1-check18.log"
/usr/bin/lockf -k $LOCK sh -c "env -u BITBM25_PREV_INSTALL PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29717 ./check.sh 17 >$L/final-fr1-check17.log 2>&1; echo rc=\$? >>$L/final-fr1-check17.log"
cd $W
/usr/bin/lockf -k $LOCK sh -c "OUTDIR=$L/warnings-fr1 sh $W/.superpowers/sdd/fixes/warnings.sh >$L/final-fr1-warnings.log 2>&1"
echo "end: head=$(git rev-parse --short HEAD) status: $(git status --porcelain --untracked-files=no | wc -l) tracked changes, $(date '+%F %T')" >>$L/final-fr1-head.txt
