#!/bin/sh
# fixes-fr4 item 1: two more shapes (F4: the held branch's catch_unwind in a function never
# inlined; F5: that, with its own place_each copy), the engine's dense highlights against 98eb1cb
T=$(dirname "$0")
for v in "F4 ${F4:?}" "F5 ${F5:?}"; do
	set -- $v
	sh $T/ab-stop.sh $2 98eb1cb fr4-stop-$1-98eb1cb
done
echo shapes2 done
