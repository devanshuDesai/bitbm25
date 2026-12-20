#!/bin/sh
# fixes-fr5: every 15 s, one line of what runs on the machine, for the final A/Bs' overlap record.
# rustc and cargo are counted as this round's (their command line or working directory in the exp
# folder bitbm25-fr5-bench, where the A/B harnesses build) or another's, with the other cargos'
# working directories; then check.sh, and pg_regress or prove processes with their commands.
. "$(dirname "$0")/env.sh"
f=$D/.loadlog-ps
while :; do
	ps -ax -o pid=,command= 2>/dev/null | grep -vE "^ *[0-9]+ (/bin/)?zsh -c|grep|loadlog" > $f
	rm_=$(grep -E '^ *[0-9]+ ([^ ]*/)?rustc ' $f | grep -c "$D")
	ro=$(grep -E '^ *[0-9]+ ([^ ]*/)?rustc ' $f | grep -vc "$D")
	cm=0; co=0; cw=
	for p in $(grep -E '^ *[0-9]+ ([^ ]*/)?cargo ' $f | awk '{print $1}'); do
		d=$(lsof -a -p $p -d cwd -Fn 2>/dev/null | sed -n 's/^n//p')
		case $d in "$D"*) cm=$((cm + 1)) ;; *) co=$((co + 1)); cw="$cw${d##*/exp/}," ;; esac
	done
	k=$(grep -c 'check\.sh' $f)
	t=$(grep -E 'pg_regress|pg_isolation_regress|/prove ' $f | sed -E 's/^ *[0-9]+ //' | cut -c1-80 | tr '\n' '|')
	echo "$(date '+%F %T') rustc=$rm_/$ro cargo=$cm/$co[$cw] check.sh=$k regress=[$t]"
	sleep 15
done
