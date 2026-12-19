#!/bin/sh
# fixes-fr2: the ledger's A/B section, from the newest logs of each label (abtable.py)
T=$(dirname "$0")/abtable.py
X=$(dirname "$0")/..
key() { # cases file: "case N" is its line N
	n=0
	while IFS= read -r l; do
		n=$((n + 1))
		printf -- '- case %s: `%s`\n' "$n" "$(printf '%s' "$l" | cut -c1-160)"
	done <"$X/$1"
}
cat <<'H'
### A/Bs (head e95fd0c; both sides built fresh by the fixed harnesses, alternating order, 6 rounds; instructions, median [min-max])

Each table shows the head's change against each base and run, and the medians of its first column. The harnesses check that both sides' results are equal in every round (findings 8 and 9).

#### Highlight generation in Postgres (bench/pg_ab/ab.sh, release packages; setup fr2-ab-highlight-setup.sql, cases fr2-ab-highlight-cases.txt)

H
python3 "$T" highlight
printf '\nThe cases, as fr2-ab-highlight-cases.txt has them (cut at 160 characters):\n\n'
key fr2-ab-highlight-cases.txt
cat <<'H'

#### Mixed workloads in Postgres, against 98eb1cb only (see the rulings; setup fr2-ab-mixed-setup.sql, cases fr2-ab-mixed-cases.txt)

H
python3 "$T" mixed 98eb1cb
printf '\n'
key fr2-ab-mixed-cases.txt
cat <<'H'

#### The budget check: e95fd0c against a8f4bb2, finding 2's parent (the highlight cases above)

H
python3 "$T" budget a8f4bb2
cat <<'H'

#### Analysis and engine highlight (bench/analysis_ab/ab.sh; both sides with their vendored rust-stemmers)

H
python3 "$T" analysis
cat <<'H'

#### Engine build and merge (bench/engine_ab/ab.sh; phase instructions in billions)

H
python3 "$T" engine
