#!/bin/sh
# fixes-fr2 F2 GREEN on the committed fix: engine, pgrx 18 and 17, t/007
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
$T/fr2-tools/ent.sh $T/logs/fr2-f2-green-engine.log --release --features oracle,fail_reservation,negative_control --lib --test merge_memory --test memory -- highlight folding_ analyzer:: --test-threads=1
$T/fr2-tools/pgt.sh $T/logs/fr2-f2-green-pg18.log 18 functions_tests:: diag_tests:: explain_error_pages
$T/fr2-tools/pgt.sh $T/logs/fr2-f2-green-pg17.log 17 functions_tests:: diag_tests:: explain_error_pages
$T/fr2-tools/tap.sh $T/logs/fr2-f2-green-tap.log t/007_cancel.pl
echo green done
