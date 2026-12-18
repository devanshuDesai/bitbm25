You are reviewing branch piece-fixes of pg_bitbm25 (a BM25 engine in Rust plus a Postgres extension built with pgrx 0.20.1). The working directory is that branch's worktree. Review the range 09b7d47..36812b9 (`git diff 09b7d47 36812b9`, `git log 09b7d47..36812b9`).

Goal of the branch: no known crash, false corruption report or wrong result in pg_bitbm25, and a README that matches the code. The brief the implementer worked from is /Volumes/ExternalData/repos/open-search-bench/research/fts/briefs/fixes-brief.md. The implementer's ledger, with its rulings, is .superpowers/sdd/fixes/progress.md, and its RED/GREEN logs are under .superpowers/sdd/fixes/logs/.

Items: B2 (Greek stemmer panic; vendored rust-stemmers with a patch), F1, B1 (verify on a standby), W7 (ruled no defect), F3, F4, F5 (highlight_ansi wrap), F6 (not fixed; ceiling test only), B3 (long::split), W9 (test worker slots), D1 (README and error page).

For each item, check:
1. Does the fix remove the defect at its root cause, for every input in its class, not just the test's input?
2. Does the RED test fail without the fix for the right reason, and does it assert user-visible behavior?
3. Could the fix change any result, index bytes, or on-disk format for inputs that worked before? For B2 especially: can any word that stemmed before stem differently now? Compare the vendored crate against rust-stemmers 1.2.0 as published (the vendored Cargo.toml.orig and the diff in the commit show what changed).
4. Does it add cost on a hot path (query, insert, merge, build)?
5. Are the rulings (W7 no defect, F6 deferred, W9 mitigated) sound?

Also check the new A/B scripts in bench/analysis_ab/ and bench/pg_ab/ for ways they could report a wrong number (stale binaries, shared directories, wrong commits).

Grade each finding by its effect on a person running this in production: Critical (data loss, crash, wrong results), Important (a real defect that should be fixed before merge), Minor (polish). Give file:line for each. End with one line: ALIGNED or NOT ALIGNED, and counts per grade.
