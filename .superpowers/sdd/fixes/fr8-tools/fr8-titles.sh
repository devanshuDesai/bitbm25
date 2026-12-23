#!/bin/sh
# fixes-fr8 item 2: titles against an engine tree, three times. usage: sh fr8-titles.sh TAG DIR
# [SED] (DIR a tree of the engine; SED an edit made to a copy of its src/highlight.rs first). Each
# TAG is a copy of its own under fr7-red, so no build is taken for another's.
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
tag=$1 dir=$2 edit=${3:-}
c=$X/fr7-red/titles-$tag
mkdir -p $c && rsync -a --delete --exclude target --exclude .superpowers --exclude .git --exclude /pg "$dir"/ $c/engine/ && rsync -a $X/fr8-tools/titles/ $c/titles/ || exit 2
[ -z "$edit" ] || { sed -i '' "$edit" $c/engine/src/highlight.rs; diff "$dir/src/highlight.rs" $c/engine/src/highlight.rs; }
sed -i '' "s|ENGINE|$c/engine|" $c/titles/Cargo.toml
export CARGO_TARGET_DIR=$c/target
cd $c/titles && cargo build --offline --release 2>&1 | tail -2 || exit 1
for r in 1 2 3; do echo "# $tag run $r"; $c/target/release/titles; done
