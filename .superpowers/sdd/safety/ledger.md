# safety ledger (branch piece-safety, from main b0f10aa)

## Findings checked against the code

- safety: Ruling: C2 / fr2 gap 2 hold — pg/src/diag.rs:483-492 (b0f10aa) names the old index by name in both ALTERs, its guard checks only the new index's table (by name), validity and `retired`, and line 492's `DROP INDEX CONCURRENTLY` has no IF EXISTS — cost if wrong: none, RED case (iii) reproduces the wrong drop.
- safety: Ruling: C6 / fr2 gap 5 hold — pg/t/030:41,99-106, 031:38,63,84, 032:36,84, 033:23,57,107,127 run psql with no -d, so every Lead statement lands in the `postgres` database of the LEAD_PORT server; scripts/lead-fixtures.sh:9-11 and pdb-fixtures.sh:9-11 `docker rm -f` a fixed name — cost if wrong: none, RED runs reproduce both.

## Switchover

- safety: Ruling: the retired name's freeness is checked by the DO's own `ALTER INDEX ... RENAME`, not a separate test — Postgres refuses a taken name inside the same transaction, so the DO rolls back whole; a separate check adds HINT length and nothing else — cost if wrong: none, the rename fails the DO either way (case (iv)).
- safety: Ruling: case (iv) "a generated name already taken" has no RED — run as the brief requires (-f, ON_ERROR_STOP=1), the current code already stops: CREATE refuses a taken new name and RENAME a taken retired name (red1-031.log tests 34-37 ok at 9b87465); kept as a regression check — cost if wrong: none.
- safety: Ruling: case (d) "a failed DO drops nothing" shows its defect only pasted at psql's defaults — with ON_ERROR_STOP the current code already stops before the DROP; pasted, the old DROP ran and raised `index ... does not exist`, the new one is a NOTICE no-op (tests 25-26) — cost if wrong: none.
- safety: Ruling: residual, pasted without ON_ERROR_STOP — if another index already holds the OID-derived retired name, the DO fails at the rename and any unconditional final DROP then drops that index; no static SQL avoids it, since DROP INDEX CONCURRENTLY cannot run inside the DO; so the HINT ends "run it as one file: psql -X -v ON_ERROR_STOP=1 -f <file>" — cost if wrong: a user who pastes the HINT while an index named <index>_retired_<oid> exists loses that index.
- safety: Ruling: the copy must match on the old index's table (by its OID, not the table's name), access method, all key columns (indkey and index expressions), validity, `retired`, and the literal `positions=true` (the column's attoptions, or reloptions for a jsonb path); predicate, options and tablespace are not compared (the brief's list) — cost if wrong: an index pre-made under the new name with the same columns and positions but another predicate could be swapped in when pasted.
- safety: Ruling: the final drop stays `DROP INDEX CONCURRENTLY` (ruling 23) rather than a plain DROP inside the DO, which would be atomic but takes ACCESS EXCLUSIVE on the table — cost if wrong: none for safety; the concurrent drop is what made the residual above possible.
- safety: Ruling: no name check when the HINT is made — the run is what matters, and Postgres checks both names then; the IndexDef comment that claimed the names are free at HINT time is corrected — cost if wrong: a HINT made while its retired name is taken fails safely when run.

## Lead tests and fixture scripts

- safety: Ruling: no Lead extension exists locally (searched XDG, Homebrew, /usr/local, ~/.pgrx, tools, Applications for tin*.control), so the proof uses a scratch PG 18.7 cluster on port 29791 with a stand-in `tin` (control file and empty script, through extension_control_path, whose elements PG 18.7 suffixes with /extension); the Lead tests' setup runs until the first USING tin — cost if wrong: none, the database rule is about where statements land, not what Lead answers.
- safety: Ruling: the four tests' psql helpers move into one module, t/LeadServer.pm, which owns the rule (create the run's database, work there, drop it at exit) — four copies of the rule would drift — cost if wrong: none.
- safety: Ruling: check.sh does not unset LEAD_PORT — under the database rule an exported LEAD_PORT only creates and drops a run database on that server; the docs should still say to set it only for the comparison run — cost if wrong: an ordinary run with LEAD_PORT exported creates and drops one bitbm25_* database on that server.
- safety: Ruling: the fixture scripts run `docker create` with no fixed name, trap removal by the captured id, then `docker start` — capturing the id before start covers a failed start, which `docker run -d` left behind; no label needed — cost if wrong: a container from a SIGKILLed run is left for the user to remove.
- safety: Ruling: scripts/test-fixtures.sh is not wired into CI (out of the brief's scope) — cost if wrong: the fixture-script rule regresses unnoticed until someone runs it.
- safety: Ruling: the Lead module's sessions run at client_min_messages = warning (PGOPTIONS) — in the run's new database every DROP TABLE IF EXISTS raises a NOTICE (seen in green4-035.log's first run), and t/031:96 and t/032:93 read any stderr as Lead's error; warnings and errors still reach stderr — cost if wrong: a Lead NOTICE a comparison should have seen is hidden.
- safety: Ruling: no pid guard on the module's END drop — IPC::Run's children leave through POSIX::_exit (IPC/Run.pm:2994-3037), so no child runs END — cost if wrong: a test that forks a Perl child which exits normally drops the run's database early, and its later Lead statements fail loudly.

## Evidence

- safety: switchover RED at 9b87465 (red1-031.log, 9 of 42 fail): (ii) pasted, the final DROP raised `index "f2_idx_retired_16544" does not exist` (tests 25-26); (iii) the stale HINT exited 0 and retired and dropped the f3_idx made on f3b (29-32); (v) the no-positions index was swapped in and f5_idx dropped (39-40, 42); (iv) passes on base (34-37, ruled above).
- safety: switchover GREEN at db60e57 (green1-031.log): 42 of 42; `cargo pgrx test pg18` switchover_text and pg_positions_hint_from_catalog ok (green1-unit.log).
- safety: fixture scripts RED at fa7e513 (red3-fixtures.log): both scripts removed the other container by the fixed name in both runs, and left their own behind on a failed start (6 WRONG); GREEN at 7c36efa (green3-fixtures.log): 4 ok.
- safety: Lead tests RED at base 9b87465 against the scratch stand-in (red2-lead-base-state.log): all 11 sentinel tables in its `postgres` database replaced, 15 more tables and extension tin created there.
- safety: module RED at 4bb9fe2 (red4-035.log, 4 of 8 fail): the run worked in `postgres` and replaced its docs table; GREEN (green4-035.log): 8 of 8.
- safety: Lead tests GREEN at the module commit against the scratch stand-in (green2-lead-state.log): the same test counts as base (1049, 20, 22, 1054; the stand-in has no tin access method, so comparisons fail alike), all 11 sentinels kept, no other tables or extension in `postgres`, databases postgres template0 template1 only; t/031's "Lead holds the same 5,000 rows ()" passes, so its setup ran whole in its own database.

## Close

- safety: CHECK18 on 4f7770f (close-check18.log): PostgreSQL 18.7, pgrx 697 tests, isolation 10 of 10, TAP 30 of 30 (Tests=608), PASS; t/031_positions_hint and t/035_lead_database ok, t/030, 032, 033 skipped without LEAD_PORT.
- safety: CHECK17 on 4f7770f (close-check17.log): PostgreSQL 17.12, pgrx 695 tests, isolation 10 of 10, TAP 30 of 30 (Tests=608), PASS; the same TAP lines.
- safety: the scratch stand-in cluster (port 29791) is stopped and its data removed; the shared pgrx servers were running before the checks and were left running.
- safety-r2: HINT and packaging fixes at ace22b6 (06659f9 verify HINT, ab4d1eb cache-file HINT, ace22b6 +x on four scripts); no test asserted either HINT, so none changed; CHECK18 (close2-check18.log) PG 18.7: pgrx 697, isolation 10 of 10, TAP 30 of 30 (Tests=608), PASS; CHECK17 (close2-check17.log, rerun after a restart cut the first) PG 17.12: pgrx 695, isolation 10 of 10, TAP 30 of 30 (Tests=608), PASS.
