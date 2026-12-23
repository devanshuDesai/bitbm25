#!/bin/sh
# fixes-fr8 item 2: titles with the table (4c01169 as it is), and without it (never built)
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr8-tools
B=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-red/4c01169
sh $T/fr8-titles.sh with $B
sh $T/fr8-titles.sh without $B 's/^        if displaced {$/        if false \&\& displaced {/'
