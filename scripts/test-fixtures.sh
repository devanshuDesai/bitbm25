#!/usr/bin/env bash
# The fixture scripts remove only the container they started. Each runs against a fake docker that
# already holds another container under the name the scripts once used, first as usual and then
# with its own container failing to start (its port taken). Needs no Docker.
# Usage: scripts/test-fixtures.sh
set -u
here=$(cd "$(dirname "$0")" && pwd)
t=$(mktemp -d) && trap '/bin/rm -rf "$t"' EXIT
mkdir "$t/bin"
# containers are "<id> <name>" lines in $FAKE_STATE; ours get ids "ours<n>"
cat > "$t/bin/docker" <<'FAKE'
#!/usr/bin/env bash
cmd=$1; shift
case $cmd in
create|run)
  name=-
  while [[ $1 == -* ]]; do
    case $1 in --name) name=$2; shift 2 ;; -d) shift ;; *) shift 2 ;; esac
  done
  if [[ $name != - ]] && grep -q " $name\$" "$FAKE_STATE"; then echo "Conflict: the name $name is in use" >&2; exit 125; fi
  id=ours$RANDOM && echo "$id $name" >> "$FAKE_STATE"
  if [[ $cmd == run && -n $FAKE_START_FAIL ]]; then echo "port is already allocated" >&2; exit 125; fi
  echo "$id" ;;
start) if [[ -n $FAKE_START_FAIL ]]; then echo "port is already allocated" >&2; exit 1; fi ;;
exec) ;;
rm)
  [[ $1 == -f ]] && shift
  for x in "$@"; do
    grep -v -e "^$x " -e " $x\$" "$FAKE_STATE" > "$FAKE_STATE.new"; mv "$FAKE_STATE.new" "$FAKE_STATE"
  done ;;
*) echo "fake docker: unexpected docker $cmd $*" >&2; exit 2 ;;
esac
FAKE
printf '#!/bin/sh\n' > "$t/bin/uv"
printf '#!/bin/sh\n' > "$t/bin/sleep"
chmod +x "$t/bin/docker" "$t/bin/uv" "$t/bin/sleep"

wrong=0
check() { # <script> <the name it once used> <start fails: "" or 1>
  local what="$1${3:+, its container failing to start}" status bad=0
  echo "theirs $2" > "$t/state"
  FAKE_STATE=$t/state FAKE_START_FAIL=$3 PATH="$t/bin:$PATH" bash "$here/$1" > "$t/out" 2>&1
  status=$?
  grep -q '^theirs ' "$t/state" || { echo "WRONG  $what: removed the container named $2, which it didn't start"; bad=1; }
  grep -q '^ours' "$t/state" && { echo "WRONG  $what: left its own container behind"; bad=1; }
  [[ -z $3 && $status != 0 ]] && { echo "WRONG  $what: failed"; cat "$t/out"; bad=1; }
  [[ -n $3 && $status == 0 ]] && { echo "WRONG  $what: succeeded"; bad=1; }
  if (( bad )); then wrong=1; else echo "ok     $what: removed its own container and no other"; fi
}
check lead-fixtures.sh bitbm25-lead-fixtures ""
check lead-fixtures.sh bitbm25-lead-fixtures 1
check pdb-fixtures.sh bitbm25-pdb-fixtures ""
check pdb-fixtures.sh bitbm25-pdb-fixtures 1
exit $wrong
