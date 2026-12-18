#!/bin/sh
# Tests packaging/no-cc-cedict.sh: a file holding any of its markers fails it, named; a file named
# *cedict* fails it; a clean file (CC-CEDICT named in prose) passes.
#
#   sh packaging/test-no-cc-cedict.sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d "${TMPDIR:-/tmp}/no-cc-cedict-test.XXXXXX")
trap 'rm -rf "$dir"' EXIT
fail=0

printf 'Not included: the lindera_zh tokenizer and its CC-CEDICT dictionary.\n' > "$dir/NOTICE"
if ! sh "$here/no-cc-cedict.sh" "$dir/NOTICE" > /dev/null; then
  echo "FAIL: a clean file is refused"
  fail=1
fi

for marker in '"name": "cc-cedict"' 'lindera_cc_cedict' 'lindera-cc-cedict' 'embedded://cc-cedict'; do
  mkdir "$dir/case"
  printf 'lib\000%s\000lib' "$marker" > "$dir/case/lib.so"
  if out=$(sh "$here/no-cc-cedict.sh" "$dir/case" 2>&1); then
    echo "FAIL: $marker is not found"
    fail=1
  else
    case $out in
      *"$dir/case/lib.so"*) ;;
      *) echo "FAIL: $marker: the file is not named"; fail=1 ;;
    esac
  fi
  rm -rf "$dir/case"
done

mkdir "$dir/case"
: > "$dir/case/cc-cedict.dict"
if sh "$here/no-cc-cedict.sh" "$dir/case" > /dev/null 2>&1; then
  echo "FAIL: a file named *cedict* is not found"
  fail=1
fi

[ $fail -ne 0 ] || echo "test-no-cc-cedict: ok"
exit $fail
