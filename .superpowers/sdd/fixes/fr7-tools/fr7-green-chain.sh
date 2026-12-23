#!/bin/sh
# fixes-fr7: the GREEN runs at each fix commit, then the negative controls of M4 and M2, each step
# through fr7-run.sh (build lock, load gate)
sh /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools/fr7-run.sh green sh /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools/fr7-green.sh c2:c4a7e87 new:8e68028 m2:1adadd0 i1:9b57cee i2:eba58a1 m4:3c26a2c
sh /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools/fr7-run.sh m4ctl sh /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools/fr7-m4ctl.sh 3c26a2c
sh /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools/fr7-run.sh m2ctl sh /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools/fr7-m2ctl.sh 1adadd0
