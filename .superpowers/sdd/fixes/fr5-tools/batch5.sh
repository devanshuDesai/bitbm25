#!/bin/sh
# fixes-fr5, on e92ef98 (the final code commit): Minor 2's program under both panic strategies,
# the gate's cost under unwind (e92ef98 against 674c0e0, a stash commit of e92ef98 without the
# gate, built in turn under one path), then the close checks. The final A/Bs run beside it.
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
sh $T/heldabort.sh final e92ef98 > $AB_LOGS/fr5-m2-final-e92ef98.log 2>&1; echo "heldabort rc=$?"
/usr/bin/lockf -k $BUILD_LOCK sh $T/samepath.sh gate e92ef98 674c0e01e706f25e44adc142aa0f43cdc8fe8131 > $AB_LOGS/fr5-m2-samepath-e92ef98.log 2>&1; echo "samepath rc=$?"
sh $T/checks.sh; echo "checks rc=$?"
echo "batch5 done $(date)"
