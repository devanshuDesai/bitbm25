#!/bin/sh
# fixes-fr9: this Mac's one batch: the extension's and the harness's type checks, then what needs
# Lindera's dictionaries (fr8-mac2.sh: --lib, one_time, memory, opencc_threads)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
sh $X/fr9-tools/fr9-check.sh && sh $X/fr8-tools/fr8-mac2.sh
