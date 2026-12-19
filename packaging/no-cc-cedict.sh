#!/bin/sh
# Fails if any file under the given paths carries CC-CEDICT (CC BY-SA 4.0) or the lindera-zh
# analyzer that embeds it:
#
#   sh packaging/no-cc-cedict.sh <file or directory>...
#
# Lindera embeds a dictionary's metadata.json byte for byte beside its data, so the dictionary's
# name in that file marks the data; the lindera-cc-cedict crate's symbols and source paths, and
# the engine's URI for the dictionary (compiled only with lindera-zh), mark its loader. build.sh
# shows the scan works on the library by finding IPADIC's and ko-dic's names.
set -eu

[ $# -gt 0 ] || { echo "usage: no-cc-cedict.sh <file or directory>..." >&2; exit 2; }
status=0
for marker in '"name": "cc-cedict"' 'lindera_cc_cedict' 'lindera-cc-cedict' 'embedded://cc-cedict'; do
  hits=$(find "$@" -type f -exec sh -c '
    m=$1; shift
    for f; do
      LC_ALL=C grep -q -a -F -e "$m" "$f" && echo "$f"
      [ $? -le 1 ] || exit 2
    done
    exit 0' sh "$marker" {} +) || { echo "no-cc-cedict: cannot read $*" >&2; exit 2; }
  printf 'no-cc-cedict: %-22s %s\n' "$marker" "${hits:-none}"
  [ -z "$hits" ] || status=1
done
named=$(find "$@" -iname '*cedict*')
printf 'no-cc-cedict: %-22s %s\n' 'file named *cedict*' "${named:-none}"
[ -z "$named" ] || status=1
if [ $status -ne 0 ]; then
  echo "no-cc-cedict: CC-CEDICT found; release packages must not carry it (build without lindera-zh)" >&2
fi
exit $status
