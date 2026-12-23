#!/bin/sh
# fixes-fr7: the controller's rule for a TAP file the close loses to its timer: rerun that file
# alone. Installs the worktree's build for Postgres $1 with injection points into pgrx-wp's install,
# as check.sh does (another worktree may have installed its own since), then runs t/053 alone with
# the default timer, and keeps its regress and server logs in logs/fr7-053/alone$1/. Run it
# through fr7-run.sh (the 1-minute load gate, the build lock).
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
export PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5
v=${1:?version}
pc=$(ls -d "$PGRX_HOME"/$v.*/pgrx-install/bin/pg_config)
cd $W/pg || exit 2
env -u PG_CONFIG cargo pgrx install --features "pg$v injection_points" --no-default-features --pg-config "$pc" || exit 1
make installcheck ISOLATION= PG_CONFIG="$pc" PROVE_TESTS=t/053_pending_parts.pl PROVE_FLAGS=-v
rc=$?
mkdir -p $X/logs/fr7-053/alone$v
/bin/cp tmp_check/log/regress_log_053_pending_parts tmp_check/log/053_pending_parts_parts.log $X/logs/fr7-053/alone$v/
exit $rc
