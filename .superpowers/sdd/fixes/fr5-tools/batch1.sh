#!/bin/sh
# fixes-fr5 item 1, first read: the C1 variants' bench binaries beside 98eb1cb's and b5360be's,
# built in one hold of the build lock, then their dense and English highlight instructions counted,
# alternating, 3 rounds (fr5-disasm-count1.log)
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
sh $T/corpora.sh
/usr/bin/lockf -k $BUILD_LOCK env NOLOCK=1 sh $T/disasm-build.sh base 98eb1cb head b5360be c1t ${C1T:?} c1b ${C1B:?}
sh $T/count.sh fr5-disasm-count1.log 3 base head c1t c1b
echo batch1 done
