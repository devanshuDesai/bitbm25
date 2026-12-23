#!/bin/sh
# Builds the pg_bitbm25 release package for one Postgres major version and this machine's
# architecture:
#
#   sh packaging/build.sh <17|18> [pg_config]
#
# The package lands in packaging/out/<pg>-<arch>/ (arch: amd64 or arm64), a tree that mirrors
# pg_config's install paths, so copying it onto / installs it. Release packages carry every
# large-data tokenizer but lindera-zh (CC-CEDICT is CC BY-SA 4.0), and never the test features.
set -eu

pg=${1:?usage: build.sh <17|18> [pg_config]}
pg_config=${2:-${PG_CONFIG:-pg_config}}
root=$(cd "$(dirname "$0")/.." && pwd)
case $(uname -m) in
  x86_64 | amd64) arch=amd64 ;;
  aarch64 | arm64) arch=arm64 ;;
  *) echo "build.sh: unknown architecture $(uname -m)" >&2; exit 1 ;;
esac
out=$root/packaging/out/$pg-$arch
features="pg$pg icu jieba chinese-convert lindera-ja lindera-ko"

major=$("$pg_config" --version | sed -n 's/^PostgreSQL \([0-9][0-9]*\).*/\1/p')
if [ "$major" != "$pg" ]; then
  echo "build.sh: $pg_config is PostgreSQL ${major:-?}, not $pg" >&2
  exit 1
fi

# cargo reads pg/.cargo/config.toml (macOS links with -undefined dynamic_lookup) from the
# working directory, so it runs in pg/.
cd "$root/pg"

# The dependency graph first: the CC-CEDICT crate must not be in it.
if graph=$(cargo tree --no-default-features --features "$features" -e normal -i lindera-cc-cedict 2>&1); then
  echo "build.sh: lindera-cc-cedict is in the release dependency graph:" >&2
  echo "$graph" >&2
  exit 1
fi
case $graph in
  *"did not match any packages"*) ;;
  *) echo "build.sh: cargo tree failed: $graph" >&2; exit 1 ;;
esac

rm -rf "$out"
cargo pgrx package --pg-config "$pg_config" --no-default-features --features "$features" --out-dir "$out"

# Licences and notices, where PGXS puts an extension's DOCS.
doc=$out$("$pg_config" --docdir)/extension/pg_bitbm25
mkdir -p "$doc"
cp "$root/LICENSE-MIT" "$root/LICENSE-APACHE" "$root/packaging/NOTICE" "$doc/"
for f in icu4x-Unicode-3.0.txt jieba-MIT.txt opencc-dictionaries-Apache-2.0.txt opencc-jieba-rs-MIT.txt \
    lindera-MIT.txt ipadic.txt ko-dic.txt tantivy-MIT.txt tantivy-stemmers-BSD-3-Clause.txt \
    stop-words-and-stopwords-iso.txt; do
  cp "$root/licenses/analysis/$f" "$doc/"
done
cp "$root/vendor/rust-stemmers/LICENSE" "$doc/rust-stemmers-MIT.txt"

# The package itself: no test-only SQL, the release dictionaries in, CC-CEDICT out.
sql=$(find "$out" -name 'pg_bitbm25--*.sql')
lib=$(find "$out" -name 'pg_bitbm25.so' -o -name 'pg_bitbm25.dylib')
if [ -z "$sql" ] || [ -z "$lib" ]; then
  echo "build.sh: no SQL script or library in $out" >&2
  exit 1
fi
if LC_ALL=C grep -n 'test_generation\|test_pending_rows' $sql >&2; then
  echo "build.sh: test-only SQL in the package (pg_test or injection_points)" >&2
  exit 1
fi
for dictionary in ipadic ko-dic; do
  if ! LC_ALL=C grep -q -a -F "\"name\": \"$dictionary\"" "$lib"; then
    echo "build.sh: $lib lacks the embedded $dictionary dictionary" >&2
    exit 1
  fi
done
sh "$root/packaging/no-cc-cedict.sh" "$out"

echo "build.sh: $out"
(cd "$out" && find . -type f | sort | while read -r f; do printf '%12d  %s\n' "$(wc -c < "$f")" "$f"; done)
