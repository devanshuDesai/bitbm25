#!/bin/sh
# fixes-fr5 item 3: highlight_token_past_its_most_within_budget with `bound()` as it was at 210fdc3
# (the working tree holds the mutation): it should still pass (fr5-t3-mut-old-bound.log), and the
# unit test held_bound_covers_the_token_past_its_most should fail
. "$(dirname "$0")/env.sh"
cd $W
L=$AB_LOGS/fr5-t3-mut-old-bound.log
{ echo "# $(git rev-parse --short HEAD) with the working tree's mutation:"; git diff; } > $L
/usr/bin/lockf -k $BUILD_LOCK sh -c "cargo test --offline --test memory highlight_token_past_its_most_within_budget >>$L 2>&1; echo rc=\$? >>$L; cargo test --offline --lib held_bound_covers_the_token_past_its_most >>$L 2>&1; echo rc=\$? >>$L"
git checkout -- src/heap_bound.rs
echo "# mutation reverted: $(git status --porcelain --untracked-files=no | wc -l) tracked changes" >>$L
grep -E "^test |rc=|test result|panicked" $L
