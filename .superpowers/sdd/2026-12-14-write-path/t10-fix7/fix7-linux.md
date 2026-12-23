# Task 10 fix 7: the runs left for the Linux machine

These runs settle fix 7 of the write path: VACUUM's merges no slower than before, and every test green on 17 and 18.
Everything here is public code: F3's table is made by SQL.

HEAD below is fix 7's head on piece-wp (the ledger commit; the report names it). Run each part as the same non-root
user check.sh uses, with CARGO_HOME, RUSTUP_HOME and PGRX_HOME as for check.sh. There is no lock file and no load gate.
Run the parts one after another, and part 1 with nothing else on the machine.

## 1. Timings: m_b and F3, three builds

`repro-linux.sh` (beside this file) replaces repro.sh, devinst.sh and f3.sh. It needs about 25 GB in ROOT.

	export REPO=<the checkout> ROOT=<an empty directory> PGC=<PG 18.7's pg_config, the one check.sh 18 uses>
	./repro-linux.sh build HEAD head
	./repro-linux.sh build 5c5b94b fix6
	./repro-linux.sh build 43f277c base
	./repro-linux.sh snapshots base
	./repro-linux.sh series 5 head fix6 base | tee series.out
	./repro-linux.sh table < series.out

- `build` makes a dev build (with injection_points, for m_b) and a release build (for F3), each revision in its own
  source copy and target directory with new file times, and stops if cargo did not compile the copy. It prints each
  library's hash: the three dev hashes must differ from each other, and so must the three release hashes.
- `snapshots` prints m_b's segments and bytes (this Mac: 153 segments, 26.8 MB) and t_b's (1,000,000 rows; this Mac: 61
  segments). The numbers may differ a little, since the inserter's own merges make them. What matters is that m_b has
  over 100 segments.
- `series` runs each build five times, the order reversed each round, every run on a fresh copy of the snapshot. Each
  line has the wall time and the backend's CPU time (from /proc), in ms, and the segments left.
- It stops with an error if F3's query matches a different number of rows after the VACUUM, or if `verify` fails.

What each result must be, by the median:

| Line | Must be |
|---|---|
| `mb-vacuum1` (m_b's first VACUUM, 64 MB, dev build) | head no slower than fix6, and no slower than base |
| `mb-vacuum2` (the VACUUM after it) | head no slower than base |
| `mb-vacuum1`, segments after | head at most a tenth of the snapshot's; base merges nothing |
| `f3` (1,000,000 rows, one admitted merge, release build) | head no slower than base; `segments=1` for all three |

"No slower" means a median at or under the other's, or over it by less than the other's own range. If wall and CPU time
disagree, report both.

`mb-vacuum2` against fix6 is worth reading and is not a gate. fix6 refused the merges between the segments its first
VACUUM left by a prediction. fix 7 may not do that: it sizes each of them until a proven bound refuses it.

One limit of the F3 number: this PG 18.7 has asserts on, and the Mac's F3 used a build without them. It compares the
three builds fairly, and is not a number to publish.

## 2. t/057 at 64 MB

	cd <the checkout at HEAD>/pg
	cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config "$PGC"
	T57_CASES=e,g make installcheck PG_CONFIG="$PGC" PROVE_TESTS=t/057_verified_maintenance.pl ISOLATION=

The empty ISOLATION leaves out the isolation specs, and part 3 runs them. What must hold:

- (e) "at most N segments after any VACUUM" with N at most 10 (this Mac: 8), and the odd cycles examined their run at
  least 50 times in 100 (this Mac: 62).
- (g) at most 7 segments after any of 40 VACUUMs, and the index no larger after 40 than 1.25 times its size after 10.

Neither case has run on this head yet. Both passed on this round's first version. Part 3 runs the whole file too, so
this part only gives the two numbers early.

## 3. The whole of both checks

	cd <the checkout at HEAD>/pg
	BITBM25_PREV_INSTALL=<as before> ./check.sh 18
	env -u BITBM25_PREV_INSTALL ./check.sh 17

Both must exit 0. The library's test binary has 1,022 tests on 18, five of them new in this round. t/051, t/052, t/053 and t/057 are the files this round can break.

## 4. The engine

	cd <the checkout at HEAD>
	cargo test
	cargo test --features measure
	cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1

All must pass. merge_memory has one test more than at 5c5b94b, `estimate_grows_with_inputs`.
