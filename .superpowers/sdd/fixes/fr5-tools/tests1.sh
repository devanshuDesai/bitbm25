#!/bin/sh
# fixes-fr5: the held-path tests on the working tree (LABEL $1), in one hold of the build lock:
# merge_memory with the oracle features (the held stop, the panic passed on, the first error),
# every memory test, and the engine's highlight and heap_bound unit tests
. "$(dirname "$0")/env.sh"
cd $W
L=$AB_LOGS/fr5-${1:?label}.log
echo "# $(git rev-parse --short HEAD) + working tree: $(git diff --stat | tail -1)" > $L
/usr/bin/lockf -k $BUILD_LOCK sh -c "cargo test --offline --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1 >>$L 2>&1; echo rc=\$? >>$L; cargo test --offline --test memory >>$L 2>&1; echo rc=\$? >>$L; cargo test --offline --lib -- highlight heap_bound >>$L 2>&1; echo rc=\$? >>$L"
grep -E "rc=|test result|FAILED|panicked" $L
