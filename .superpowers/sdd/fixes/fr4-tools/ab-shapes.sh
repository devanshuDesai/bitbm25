#!/bin/sh
# fixes-fr4 item 1: three shapes of the committed design (stash commits F1, F2, F3), the engine's
# dense highlights against 98eb1cb (the proved regime: does the unwind cost it anything?)
T=$(dirname "$0")
for v in "F1 ${F1:?}" "F2 ${F2:?}" "F3 ${F3:?}"; do
	set -- $v
	sh $T/ab-stop.sh $2 98eb1cb fr4-stop-$1-98eb1cb
done
echo shapes done
