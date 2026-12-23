# Ledger — fixes brief

Branch piece-fixes from piece-wp 09b7d47, worktree /Volumes/ExternalData/exp/bitbm25-fixes (exp bitbm25-fixes, expires 2026-12-25). Brief: kept outside this repository. The logs that this file cites as logs/ were beside it until the branch was ready for main, and are kept outside the repository too.

## Rulings

- Ruling (B2, root cause): rust-stemmers 1.2.0's runtime (`snowball_env.rs`) slices with `split_at` and indexing, which panic on a slice off the word, where Snowball's C runtime refuses the slice (`slice_check`) and the step fails. Greek's step s3, `('ισα' atlimit <- 'ισ')`, runs after the step deleted its suffix, so its slice is stale: backtrace `replace_s` ← `slice_from` ← `r_steps3` (greek.rs:1585), "end byte index 12 is out of bounds for string of length 6". Fixed in a vendored copy (`vendor/rust-stemmers`, `[patch.crates-io]` in both manifests, MIT and Snowball BSD licences with it): `str::get` where 1.2.0 panicked, so the step fails instead. `get` refuses exactly the slices `split_at` and indexing panic on, so no word that stemmed before stems differently: existing indexes stay valid. Not taken: upstream Snowball's rewritten step s3 (Postgres 18's libstemmer at d19326a), which also changes "ισα" alone from "" to "ισ", a word that stemmed fine before, so an index built under 1.2.0 would no longer find it. For "ισαισα" both give "ισα" at step s3. No `catch_unwind`. Cost if wrong: none for words that stemmed before; the 7 panicking forms get upstream's step s3 result.
- Ruling (B3): a character longer than `max` (only possible below 4 bytes, which the parser's `maxtoken` never allows) is emitted as a chunk alone rather than cut to nothing forever or dropped: no text is lost, every chunk is non-empty (what `positions_per_byte`'s Some(2) needs), and nothing changes for max >= 4.
- Ruling (F1, reach and effect): the planner ERROR the functions ledger predicted did not reproduce on 18.7 in any shape tried (logs/f1-diag-base.log: EXISTS with and without FROM and OFFSET 0, a correlated IN, a scalar SubLink, under a LEFT JOIN, a GROUP BY and an inner join). What did reproduce is the binding itself: with `EXISTS (SELECT 1 WHERE d.body ==> a.bio OFFSET 0)` the base binds `a.bio` from a LEFT JOIN's nullable side and from an ungrouped column, against R17 (b) and (c); without `OFFSET 0`, or with a FROM, the base already declines or the statement fails planning for another reason. R17 (a) for an outer Var is unreachable: Postgres pulls up no EXISTS whose WHERE holds a SubLink, so a semi-join's inner side is never named from one. Such a statement can't run either way (operator-without-index when the SubLink's `==>` is evaluated), so the effect is cosmetic; it is fixed because the check is one line and R17 is the contract. The test asserts the decision and a clean plan.
- Ruling (B1): the convention is the readers' (R16, `stamp_mismatch_error_in`): during recovery, or in a read that began in it, a chain that doesn't read as its reference says is replay's reuse, `replica-page-reused`, SQLSTATE 40001, to retry; corruption only on a primary. verify now raises that for its schema, segment and exclusion chain reads. A CRC mismatch or an undecodable body after every stamp matched stays `index-corrupted` on a standby too: matching stamps mean the bytes are the chain's own. Postgres's own conflicts with recovery are 40001 too. Cost if wrong: a standby with real damage reports a retryable error until verify runs on the primary.
- Ruling (W7, the "unaccounted" block): not a defect. A tail refused after `link` extended the file leaves the block past the metapage's size, which `page_accounting` already counts free ("blocks past the recorded size were extended and never handed out: the next extension's", blocks.rs) and `alloc::extend` hands out first. The audit's "unaccounted until VACUUM" was a guess. Evidence: `tail_refused_after_extending_leaves_slack_the_next_extension_takes` (free + 1 and none unaccounted after the refusal, back to the same free count and the file one block longer after the next insert).
- Ruling (W7, the rest): (i) the analyzed section decoded twice per read is what Task 6's follow-up left after taking it from three decodes to two (WP-LEDGER:433): it rejected gathering terms between the passes because that would hold a hostile section's term bytes against the allocation budgets, so the second pass is the price of the bounded design, on the non-default `pending_analyzed` path; (ii) the overflow body copied after `read_chain` doubles a large row's peak memory (pre-existing); (iii) `check_endpoints` twice per `link` is two dozen integer compares beside a WAL record; (iv) the ErrorContext item's syscache half was fixed in Task 2's fix round 1 (names resolved before switching context), and `catching` restores `error_context_stack`, so what is left is a small node held in ErrorContext until the next error flush. All four are performance or memory only; none is changed here, and (ii) and (iv) were not measured in this brief (carried).
- Ruling (W9): already mitigated, not fixed. 344dcb8 (cherry-picked from Task 9 Step 0's 8b489d2) is on piece-wp: 32 worker slots and `with_worker`'s five tries over 750 ms. Its ledger line says the flake was "shown to hold, not shown to fix". Slot arithmetic says it can still fail: libtest runs one test per core (10 here), and the parallel tests plan up to 4 workers each, so up to 40 workers can be wanted at once against 32 slots. Made deterministic by giving the test server a slot for every worker the test threads may hold at once (cores x 4 + 8), pinned by `worker_slots_cover_every_test_thread`. No assertion changed; the retry stays as it was.
- Ruling (D1, coordinator's two extra items): (1) README's "grouped by at most one covered column" is stale: `group_keys_equal_postgres` and its "several keys at once" cases (covering_tests.rs) group by up to three keys and by key expressions; the bullet now says any number of keys and names the expression forms. (2) `docs/errors/merge-memory-budget.md` said VACUUM raises the error; VACUUM's `merge` returns None when the engine refuses the budget and `merge_all` skips that group (vacuum.rs), and no other caller gives the engine a budget, so no statement raises it. The page now says so. VACUUM's behaviour is unchanged.
- Ruling (F6, a design change: proposal, not built). Measured (`highlight_heap_per_document_byte`, tests/memory.rs, counting allocator, logs/f6-measure-base.log): highlighting a 1 MiB English-like text (173,485 tokens, 13,396 marks) peaks at 25.6 MB of Rust heap, 24.4x its bytes, and the returned `Highlights` holds 14.6 MB (13.9x) until the SQL function returns; the same under `standard`, `standard stem=english` and `whitespace`. Where it goes, per token: `Placed` 48 B plus its term's own heap string (~16 B); `query::Row`'s position lists and term sequence (~24 B with growth); `highlight::Row`'s token lists (8 B with growth); then `tokens` collected in place keeps the 48-B-per-token buffer for 24-B elements (most of what is held after). A local rework (term ids instead of a string per token, u32 token indices, a fresh `tokens` buffer) saves about a quarter of the peak by this arithmetic: not enough to change the risk, which is that a highlight's heap is O(document) outside palloc, unbounded by `work_mem`, and a large document can abort the backend on allocation failure. Proposal, for an owner decision: (1) bound: highlights read a value in windows of at most `work_mem` worth of tokens, a span or phrase carried across a window edge by keeping the last window's tokens up to the longest span the query can match (its slop and `NEAR`/`WITHIN` widths are known from the query), so the heap is O(window), not O(document); a query whose spans are unbounded (`IN LAST`, `*`-anchored relations) falls back to today's whole-value read, charged as (2); (2) charge: before reading, estimate the heap as 25 x the value's bytes and refuse past `work_mem` x a `bitbm25.highlight_memory_factor` with an ERROR naming both, as Postgres refuses a hash table that can't spill; (3) in either case drop `Highlights::tokens` from highlight calls that don't cut fragments (only snippets read it). (1) needs a windowed matcher in src/highlight.rs and src/query.rs (a new design); (2) and (3) are small but (2) turns today's success on a large document into an error, which is the owner's call. Cost if wrong: none now; F6 stays open.

## Fixed (logs in logs/)

- Fixed: B2, Greek stemmer panic. Tests `greek_stems_every_word` (tests/analysis.rs) and `greek_stemmer_indexes_and_finds_every_word` (pg exec_tests). RED: b2-red-engine.log ("ισαισα: the stemmer panicked" after "end byte index 12 is out of bounds for string of length 6"), pg-red-pgrx.log (the same text as an ERROR from CREATE INDEX). GREEN: b2-green-engine.log, pg-green-pgrx.log, b2-green-bound.log (`stemmers_grow_within_their_bound`, Greek's panics no longer set aside, 20,000 random words a stemmer). Commits 5b6edb0, c86cbe3.
- Fixed: F1, R17 at every level. Test `bound_sublink_outer_columns_available`. RED: f1-red.log (left `("a.bio|docs_idx|1|null", None)`, right `("unbound", None)`). GREEN: f1-green.log (with `bound_right_side_levels`). Commits a25f7fe, cb724ec.
- Fixed: B1, verify on a standby. Test t/020_replica.pl, tests 16-17. RED: b1-red-tap.log (`XX001: bitbm25 index u_idx: segment chain 3 is corrupt`, HINT REINDEX). GREEN: b1-green-tap.log (33/33, PASS). Commits 8a954cb, e50b8d1.
- W7: Ruling above; its evidence test `tail_refused_after_extending_leaves_slack_the_next_extension_takes` passes on the base design (pg-green-pgrx.log). Commit e2fee4f.
- Fixed: F3, jsonb sub-field expression index. Test `bound_jsonb_subfield_expression_index`. RED: pg-red-pgrx.log (left "unbound"). GREEN: pg-green-pgrx.log. Commits 332b088, cba0726.
- Fixed: F4, position_gaps in the settings key. Test `bound_options_conflict_on_position_gaps`. RED: pg-red-pgrx.log ("the statement raised no error"). GREEN: pg-green-pgrx.log. Commits 332b088, 163741c.
- Fixed: F5, highlight_ansi's wrap. Test `highlight_ansi_wrap_is_linear`. RED: pg-red-pgrx.log ("wrapping took 2.121941958s, highlighting 51.658917ms"). GREEN: pg-green-pgrx.log. Commits 7f50a29, c06c71f.
- F6: Ruling above (proposal, not built); guard test `highlight_heap_per_document_byte` (f6-measure-base.log, f6-guard.log). Commit 4a4ee68.
- Fixed: B3, long::split below 4. Test `every_max_ends`. RED: b3-red.log ("max 0: more chunks than bytes, ["", "", ""]"). GREEN: b3-green.log. Commits 5ea79d0, be48f69.
- Fixed: W9, worker slots. Test `worker_slots_cover_every_test_thread`. RED: pg-green-pgrx.log, its one failure ("max_worker_processes = 32, below the 40 workers the test threads may hold at once"). GREEN: f1-diag-fixed-w9.log (with `parallel_parts_duplicate_sensitive_count` and `parallel_limit_incomplete`). Commits fc2719c, fee58ad.
- D1: README and merge-memory-budget.md corrected (rulings above), phrase prefix and regex phrase pinned by `phrase_prefix_and_regex_phrase` (pg-green-pgrx.log; documents what already worked, so no RED). Commit 3e0d563.
- Ruling (process): commits were rebuilt in item order from the finished tree by a script (each file several items touch rebuilt from HEAD's text with that item's substitutions; the finished tree reproduced byte for byte). The RED and GREEN runs above ran on the working tree before the rebuild; the final checks below run on the committed head.

## A/Bs (base 09b7d47 against head 7b5916a, built fresh both sides with tar -m and a checked rebuild, alternating order, instructions)

Highlight generation in Postgres (F5; bench/pg_ab/ab.sh, release packages, 6 rounds; logs/ab-highlight-20261218-040542.log). Per case: median base [min-max] vs head [min-max], change; results equal on every case.

| Case | Base | Head | Change |
|---|---|---|---|
| `highlight_ansi(body, 80)`, 500 docs of 400 words, 8 marks each | 1968.75M [1966.87-1973.15] | 1938.37M [1937.22-1939.97] | -1.54% |
| `highlight_ansi(body, 0)`, same docs (no wrap; code unchanged) | 1713.95M [1712.07-1715.30] | 1712.03M [1711.59-1718.06] | -0.11% |
| `highlight(body)`, same docs (unchanged) | 1714.68M [1713.17-1718.38] | 1714.95M [1712.34-1729.68] | +0.02% |
| `highlight_ansi(body, 80)`, 50 docs of 2,000 words, every other marked | 3560.93M [3559.81-3563.96] | 1314.88M [1314.00-1316.11] | -63.08% |

Analysis and engine highlight (B2, B3; bench/analysis_ab/ab.sh, 6 rounds, 4,000 lines of 50 words; logs/ab-analysis-20261218-041147.log). The head side built with its vendored rust-stemmers (checked in the build log); results (token bytes, mark counts) equal on every case, so no corpus word stems differently.

| Case | Base | Head | Change |
|---|---|---|---|
| analyze, `standard stem=english`, English vocabulary | 2.5941G [2.5940-2.5947] | 2.5953G [2.5950-2.6047] | +0.044% |
| analyze, `standard stem=greek`, Greek vocabulary and random Greek words | 8.7955G [8.7951-8.8015] | 8.7943G [8.7942-8.7978] | -0.013% |
| analyze, `standard` | 0.3706G [0.3706-0.3706] | 0.3706G [0.3706-0.3707] | +0.001% |
| engine highlights, `standard stem=english`, `tion OR "the house"` | 4.1501G [4.1483-4.1597] | 4.1489G [4.1482-4.1496] | -0.028% |

## Final checks, on the committed head 7b5916a with no tracked change (logs/final-head.txt); the newest tracked source file is 04:05:01, every log below is later

- Engine `cargo test`: 532 passed, 0 failed, 1 ignored (logs/final-engine-test.log; Task 9's 524 plus this brief's tests). `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`: 42 passed (logs/final-engine-merge-memory.log).
- CHECK18: pgrx 891/891, isolation 9/9, TAP Files=37 Tests=1171 PASS, one uninterrupted run, the parallel tests included (logs/final-check18.log).
- CHECK17 (BITBM25_PREV_INSTALL unset): pgrx 889/889, isolation 9/9, TAP Files=37 Tests=1171 PASS (logs/final-check17.log).
- Warnings: every count equals the baseline (t9-fr2-final-warnings.log): engine 0 in all six; pg 11, 10, 11, 21, 11, 11, 11 and 11 with --tests (logs/final-warnings.log, each check's output in logs/warnings/; `warnings.sh` reproduces the count). A first run without PGRX_HOME failed its pg checks and counted nothing (kept as logs/final-warnings-invalid-no-pgrx-home.log).

Engine build and merge (bench/engine_ab/ab.sh, base 09b7d47 against head 7b5916a; phase instructions in billions, median [min-max]). Two runs, 6 rounds (logs/ab-engine-20261218-042933.log) and 10 rounds (logs/ab-engine-rerun-20261218-045702.log):

| Mode | Run | Base | Head | Change |
|---|---|---|---|---|
| build 300,000 | 6 rounds | 49.9752 [49.9651-50.0011] | 49.9968 [49.9851-50.0020] | +0.04% |
| build 300,000 | 10 rounds | 49.9593 [49.9484-50.0214] | 49.9919 [49.9677-50.0600] | +0.07% |
| merge 8 segments, 1 thread | 6 rounds | 14.0257 [14.0191-14.0381] | 14.0399 [14.0249-14.0577] | +0.101% |
| merge 8 segments, 1 thread | 10 rounds | 14.0244 [14.0151-14.0483] | 14.0226 [14.0012-14.0486] | -0.01% |
| merge 8 segments, 4 threads | 6 rounds | 14.1033 [14.0908-14.1590] | 14.1038 [14.0933-14.1530] | +0.00% |
| merge 8 segments, 4 threads | 10 rounds | 14.1126 [14.0915-14.1607] | 14.0981 [14.0897-14.1397] | -0.102% |

- Ruling (engine A/B): two merge medians land just past ±0.1%, at +0.101% (1 thread, 6 rounds) and -0.102% (4 threads, 10 rounds); the rest are within it (corrected in fixes-fr1, M4: this line said "within ±0.1%", and the table rounded both to 0.10%). No file the merge runs was changed (the engine's changes are long.rs's cold branch and, unused here, the vendored stemmer, which this bench's own workspace doesn't patch in); the merge rows flip sign between runs and each side's range spans the other's median, so the ±0.1% they touch is the bench's floor, not the change.
- Controller ruling (F6): follow ts_headline's model. Memory stays proportional to the document with no work_mem cap, but every growing allocation is fallible and fails as ERROR 53200, never as an abort. Build option (3) and the costed local rework, keeping only the parts that don't slow the highlight A/B. Option (2) turns today's successes into errors, which ts_headline never does: not built. Option (1), the windowed matcher, is a new design, carried to T8. Brief: f6-brief.md. Cost if wrong: a document near 1 GB still needs about 25 GB of heap to highlight, and fails cleanly where that memory isn't available.
- Controller triage (Codex review, /Volumes/ExternalData/esd-logs/fixes-codex-review.md, NOT ALIGNED 4/6/5): C1–C4 and I1–I6 enter fix round 1 (fr1-brief.md), with F6 folded in as C4. Order: C1 crash, C2 and C3 wrong results, I1 false corruption, I3, I2, F6, then the harness (I4–I6). M1–M5 deferred below.
- fixes-fr1: minor (deferred): M1 W9 stays a mitigation; slots follow available_parallelism(), and an explicit test-thread override can exceed it.
- fixes-fr1: minor (deferred): M2 analysis A/B case ids omit the highlight query, so two queries on one analyzer and corpus share a median.
- fixes-fr1: minor (deferred): M3 analysis A/B result equality compares totals, not a digest of the outputs.
- fixes-fr1: minor (deferred): M4 the engine A/B's raw medians were +0.101% and -0.102%, so "within ±0.1%" overstates it; fr1 corrects the claim.
- fixes-fr1: minor (deferred): M5 pg/README.md:207 omits that each distinct non-NULL array element counts once per row in a facet.

## Fix round 1

Brief: fr1-brief.md (Codex review /Volumes/ExternalData/esd-logs/fixes-codex-review.md, with f6-brief.md as C4). From 9e87dd5, in the brief's order: C1, C2, C3, I1, I3, I2, C4 = F6, I4/I5/I6, then M4. Logs in logs/, named `fr1-<item>-red.log` and `fr1-<item>-green.log` (F6's also as `f6-red-*.log`, `f6-green-*.log`).

### Fixed

- Fixed: C1, a keyword key read as a text field (SIGBUS). Test `bound_passes_over_keys_that_are_not_text_fields`: Codex's jsonb reproduction, and a column holding a keyword key and a text key in one index. RED: fr1-c1-red.log (client backend terminated by signal 10, Bus error); the column variant alone, run without the C1 fix (reverse-applied): fr1-c1-red-column.log (planning took the keyword key, `invalid value for index option "tokenizer": ""`). GREEN: fr1-c1-green.log. Commits 48c23fe (RED), f8f7e4c (fix), fa2186c (the column variant corrected; see rulings).
- Fixed: C2, correlated outer columns dropped. Test `bound_correlated_outer_columns` (Codex's grouped and outer-joined shapes, each with and without `pie`; R17 (b) and (c) controls). RED: fr1-c2-red.log (grouped: `apple <b>pie</b>` for `<b>apple</b> <b>pie</b>`; F1's control `bound_sublink_outer_columns_available` passed). GREEN: fr1-c2-green.log (both tests). Commits 48c23fe, 081cdfa, fa2186c and b671820 (the test's names on Postgres 18; see rulings). CHECK17 runs 17's expectations (the grouped call binds `pie`) and passes.
- Fixed: C3, the jsonb column and its sub-field expression in one index. Test `bound_jsonb_subfield_prefers_the_expression_key` (both key orders). RED: fr1-c3-red.log (`running fast` for `<b>running</b> fast`). GREEN: fr1-c3-green.log. Commits 48c23fe, f8f7e4c.
- Fixed: I1, manifest and descriptor reads of a capture that began in recovery. Test `manifest_and_descriptor_reads_use_the_capture` (block_access_tests), through `verify_captured` and `open_captured`. RED: fr1-i1-red.log (all four "bitbm25 index page chain is corrupt", XX001). GREEN: fr1-i1-green.log (with `segment_reads_use_the_capture`); t/020_replica.pl passes (fr1-green-tap.log). Commits c5c3beb, 2c72ee9.
- Fixed: I3, highlight_ansi's line breaks beside marks holding whitespace. Test `highlight_ansi_breaks_beside_marks_holding_whitespace`. RED: fr1-i3-red.log ("byte range starts at 4 but ends at 2", "... ends at 3", "... ends at 2"). GREEN: fr1-i3-green.log. Commits ff8fc0d, adbba11.
- Fixed: I2, touching marks merged quadratically. Tests `highlight_ansi_touching_marks_are_linear` (pgrx), t/007_cancel.pl (8,000 adjacent tokens under a 50 ms statement_timeout), `merge_touching_is_linear` (engine). RED: fr1-i2-red.log (20,000 touching marks 86.8 s, apart 89.8 ms), fr1-i2-red-tap.log (test 9, 13,642 ms), fr1-i2-engine-red.log (8,000 touching 941 ms, apart 388 µs). GREEN: fr1-i2-green.log, fr1-i2-green-tap.log, fr1-i2-engine-green.log. Commits ff8fc0d, 302a6ee, 52afdaf (302a6ee did not compile; see rulings).
- Fixed: C4 = F6, highlight memory. Tests: `highlight_heap_per_document_byte` (ceilings per document, a one-letter document added), `highlight_reservations_fail_cleanly` (merge_memory), `highlight_out_of_memory_is_an_error` (pgrx). RED: fr1-c4-red.log = f6-red-memory.log (English peak 24.4x over 14x), f6-red-reservations.log ("highlights reaches no highlight reservation"), f6-red-pgrx.log ("the statement raised no error"). GREEN: fr1-c4-green.log = f6-green-memory.log, f6-green-reservations.log (43/43), f6-green-engine.log (every engine target), f6-green-pgrx.log (functions_tests 133/133, every highlight, snippet and highlight_ansi expectation unchanged). Commits 90edcbd, 26ba79b. The GREEN runs ran on the working tree that 26ba79b then committed unchanged; the final checks rerun all on the committed head.
- Fixed: I4, I5, I6, the A/B harnesses. Tests bench/ab_tests/concurrent.sh, lockfile.sh, multirow.sh (a stand-in cargo, private locks). RED: fr1-i4-red.log (run one measured run two's builds; its cluster deleted under it; a server left on 29891), fr1-i5-red.log (no pinned versions named; a side with unicode-segmentation 9.9.9 measured), fr1-i6-red.log (a multi-row statement read 4 instructions; a counter-like line not refused). GREEN: fr1-i4-green.log, fr1-i5-green.log, fr1-i6-green.log. Commits 04b16b8, e0dd448; d76ea6a brings in piece-wp-build's 8faf1e5 for bench/engine_ab.
- Fixed: the engine A/B's vendored stemmer (found running this round's A/Bs; not in the review). engine_ab's bench crate didn't repeat the engine's `[patch.crates-io]`, so its sides built the registry's unpatched rust-stemmers, and I5's pin check refused both (ab-fr1-engine-1-20261218-090201.log). Test bench/ab_tests/patched.sh (engine_ab on 36812b9 and d76ea6a, the stand-in cargo resolving rust-stemmers from the registry for a bench crate without the patch, as cargo does). RED: fr1-engine-ab-patch-red.log (the same refusal; neither side built with its vendored copy; no round). GREEN: fr1-engine-ab-patch-green-patched.log, and lockfile, multirow and concurrent again with the new stand-in (fr1-engine-ab-patch-green-*.log). Commits 90437bf, e33a65e.
- M4: the ledger's engine A/B claim corrected above (+0.101% and -0.102%). Commit ae6deae.

F6: follow-up (T8): windowed highlight matcher, heap O(window)

Heap per document byte, peak and held (tests/memory.rs, 1 MiB documents, the three analyzers alike):

| Document | Before (f6-before-heap.log) | After, with tokens (snippets) | After, marks alone (highlight, highlight_ansi, highlight_info) | Ceiling |
|---|---|---|---|---|
| English-like, 173,485 tokens, 13,396 marks | 24.4x, 13.9x | 13.3x, 5.3x | 12.9x, 1.4x | 14x, 6x (from 25x, 14x) |
| one-letter tokens, 524,288 tokens, 125,719 marks | 68.0x, 40.0x | 40.6x, 24.6x | 36.6x, 12.6x | 41x, 25x |

### Rulings

- fixes-fr1: Ruling: C1 and C3 are one fix — both were the highlight's key choice (find_index) not applying the scan's rule (`target_of`: a text-opclass key equal to the document first, then a jsonb column with the path), so the fix makes it apply that rule and reads options only of a text field — cost if wrong: a highlight binds a key the scan doesn't answer from; tests cover keyword keys beside a jsonb column and beside a text key on one column, and both key orders of a jsonb column and its sub-field expression.
- fixes-fr1: Ruling: C2 checks availability (R17) only for Vars of the junction level, the first level the call's argument is lifted to; Vars of levels above it are correlated references Postgres evaluates at the call — why: that is the only level whose Vars move; R17 (b) and (c) shapes are still unbound (F1's control and C2's own) — cost if wrong: a Var moved from a level above the junction binds where it isn't available.
- fixes-fr1: Ruling: I1 is proved through two seams (`verify_captured`, `open_captured`) in a pgrx test whose capture began in recovery after recovery ended (a promoted standby's state), not a TAP promotion — why: the seams are the paths the scan and verify take, and a pgrx test reaches them in seconds; t/020_replica still passes — cost if wrong: a reader outside the seams still says XX001 for a capture that began in recovery.
- fixes-fr1: Ruling: writers, planners and flush_all keep `read_manifest`/`read_descriptor` (no capture, began false) — why: none runs on a capture taken in recovery — cost if wrong: one more false XX001, on that path.
- fixes-fr1: Ruling: I2 also makes the engine's merge_touching linear (highlight with tags and highlight_info merged quadratically too) — why: the same input, the same cost, outside the ANSI function; outputs unchanged — cost if wrong: none found; tests/functions.rs merge_touching_is_linear and the TIN terms rule check it.
- fixes-fr1: Ruling: I3 orders the events at one byte as mark end, line break, mark start, and clips a break run to the edges of a mark inside it — why: a break never splits a mark or nests in one — cost if wrong: output changes only for marks holding whitespace inside a break run, which errored or lost marked text before.
- fixes-fr1: Ruling: 302a6ee does not compile (E0282, `first`'s type named after its first use); 52afdaf fixes it forward, and a bisect must skip 302a6ee — why: no rewriting of history — cost if wrong: none beyond that bisect step.
- fixes-fr1: Ruling: three of the RED commit's own assertions were wrong and were corrected after their fixes (fa2186c, b671820): C1's column variant used two indexes the planner refuses together; C2's grouped case and its R17 (c) control name the document or the outer column through Postgres 18's grouping — why: each assertion, not the fix, was at fault; the fixed behavior was checked by hand in a scratch cluster (EXPLAIN binds attno 2); on 17 the grouped call still binds `pie`, and CHECK17 passes that expectation as CHECK18 passes 18's (`pg_bound_correlated_outer_columns`, final-fr1-check17.log, final-fr1-check18.log) — cost if wrong: none left that the checks don't run.
- fixes-fr1: Ruling: the RED commits that hold several findings' tests (48c23fe: C1, C2, C3; ff8fc0d: I3, I2) were run once and split per finding (split_log.py) into the fr1-<item>-red.log files — why: one pgrx run per commit; each extract keeps the run's header — cost if wrong: none; the combined fr1-red-pgrx.log is kept.
- F6: Ruling: the engine's highlight functions that grow return io::Result (merge_touching, render_tags, mark_scores, fragments, top_fragments, fragment_html), and the existing tests gain `.unwrap()` at their 16 call sites in tests/functions.rs, the internal tests adapted to numbered terms, with no expected output changed — why: "unchanged" read as every expectation unchanged; an infallible signature can't report a refusal — cost if wrong: a reader wanting those files untouched gets mechanical edits only.
- F6: Ruling: the engine reservation test's RED covers `highlights` only, and its GREEN adds the six functions above — why: their signatures change, so a test of their refusals can't compile before the fix; the pgrx test compiles either way and was RED (no refusal at all), and GREEN it reaches the merge and tags through highlight and the fragments through snippet — cost if wrong: those six functions' engine-level refusals have no RED of their own.
- F6: Ruling: the heap test's GREEN adds the marks alone (`Highlighter::marks`, the same marks and parts, no more heap than with tokens) — why: option (3)'s API is new, so it has no RED; its numbers are in the table — cost if wrong: none beyond the missing RED.
- F6: Ruling: the reservation tests fail each reachable (pass, site) at its first and its last ordinal, as `analyzed_decoder_fallible` does — why: the first and last cover the empty and the grown buffer; every ordinal would multiply the test's time by the token count — cost if wrong: a refusal at a middle ordinal that leaks or aborts goes unseen.
- F6: Ruling: the span evaluator's interval scratch stays infallible — why: it is shared with the scan's hot path and bounded by the slot lists, which are reserved fallibly first — cost if wrong: a span highlight of a huge document can still abort there (T8 removes it).
- F6: Ruling: highlight_info's JSON tree stays infallible — why: serde_json has no fallible API; its size follows the merged marks, reserved fallibly before it — cost if wrong: a highlight_info of a document with millions of marks can abort while building the JSON.
- F6: Ruling: bitbm25.tokenize is not a highlight and stays as it was — why: f6-brief names highlights — cost if wrong: a tokenize of a huge value can abort (pre-existing).
- F6: Ruling: `Placed` keeps `Range<usize>` byte ranges — why: u32 offsets would set a 4 GiB limit no caller has today, for 8 bytes a token — cost if wrong: 8 bytes a token more heap than possible.
- F6: Ruling: stable sorts in fragments and top_fragments are in-place unstable sorts with a pointer tie-break (or none where equal keys are equal), and the marks of a fragment are no longer re-sorted (they arrive in event order) — why: a stable sort allocates scratch infallibly; the order is the same — cost if wrong: none found; every fragment and snippet test passes unchanged.
- F6: Ruling: a refusal inside `place` lets the analysis run to its end storing nothing — why: the analyzer's callback can't stop it — cost if wrong: the time of one analysis of the document after the refusal, no memory.
- F6: Ruling: an array highlight's element list is sized by a first pass over the array summing its elements' bytes, so its refusal names the document's bytes — why: the detail must name them — cost if wrong: one more pass over the elements' pointers.
- fixes-fr1: Ruling: the analysis corpora are written aside and renamed into place (English last) — why: I4's class covers two runs at once making them; without it the second reads one half written — cost if wrong: none.
- fixes-fr1: Ruling: a Postgres A/B whose port already answers fails before starting a server — why: psql would otherwise measure another run's server — cost if wrong: a run fails where it could have picked another port.
- fixes-fr1: Ruling: the Postgres A/B's result is the warm run's whole output, a CRC digest when it is more than one word — why: the first line of a multi-row result says nothing of the rest (I6's class; M3 for the analysis A/B stays deferred) — cost if wrong: none; single-value results read as before.
- fixes-fr1: Ruling: bench/engine_ab takes 8faf1e5 from piece-wp-build as is (d76ea6a, a cherry-pick) — why: the engine A/B below must use the fixed harnesses, and that commit is the approach I5 names — cost if wrong: none; its per-run directories (I4's class) are not changed here, and runs of it were made one at a time.
- fixes-fr1: Ruling: the highlight A/B gains case 5, binding (50 rows of 40 words in an index of three text keys, `highlight(body) ... WHERE body ==> 'apple'`, planned per statement), and case 6, a snippet (F6 changes fragments) — why: Codex's binding-cost gap, and F6's other caller — cost if wrong: case 5 uses text keys only, since a keyword key crashes the base (C1).
- fixes-fr1: Ruling: the engine A/B's refusal ("built not pinned: rust-stemmers 1.2.0", ab-fr1-engine-1-20261218-090201.log, ab-fr1-engine-2-20261218-090242.log) is a harness defect, fixed RED-first like I4–I6 (90437bf, e33a65e) — why: I5's pin check showed engine_ab's bench crate never carried the engine's [patch.crates-io] (cargo applies [patch] only from the root workspace), so each engine A/B since B2 built the registry's unpatched rust-stemmers on both sides, as the ruling above noted for its own run; an A/B must build what ships — cost if wrong: none; those runs compared like with like, and the vendored fix changes only the Greek stemmer's failing step.
- fixes-fr1: Ruling: the Postgres and analysis A/Bs ran with head d76ea6a, the engine A/B with e33a65e — why: the sources they build (src, pg, examples, tests, Cargo.toml, Cargo.lock, vendor) are identical at both and at the final head (git diff --quiet), and engine_ab measures only from e33a65e — cost if wrong: none.
- fixes-fr1: Ruling: the final checks ran on ae6deae and are not rerun on the final head — why: the commits after it change only bench/ab_tests/, bench/engine_ab/ab.sh and this ledger, which no check reads (neither manifest nor pg/check.sh names bench/; `git diff --stat ae6deae HEAD` lists only those); the harness tests that read them ran on e33a65e's tree (fr1-engine-ab-patch-green-*.log) — cost if wrong: about 1.5 hours to rerun the four checks on the final head.
- fixes-fr1: Ruling: the engine A/B's one median outside ±0.1%, the 4-thread merge's -0.208% in run 1 (the head cheaper; -0.064% in run 2), is the bench's noise, and is not rerun — why: no code the merge runs changed (the head's engine changes are highlight.rs, query.rs's new constructor, and reservation sites whose hook builds only under fail_reservation); the base's own median moved 0.255% between the two runs (14.1385 to 14.1026), and in run 1 each side's range spans the other's median; nothing measured is slower than +0.043% — cost if wrong: the head's 4-thread merge is really 0.2% cheaper, which no goal forbids.

### A/Bs (base 36812b9 against the head, built fresh both sides by the fixed harnesses, alternating order, instructions)

Highlight generation in Postgres (bench/pg_ab/ab.sh, release packages, head d76ea6a, 6 rounds, two runs: logs/ab-fr1-highlight-1-20261218-073526.log, logs/ab-fr1-highlight-2-20261218-080646.log; setup and cases fr1-ab-highlight-setup.sql, fr1-ab-highlight-cases.txt). Cases 1-4 as above; case 5 is new and measures binding; case 6 is new, a snippet (F6's fragments). Per case: median base [min-max] vs head [min-max], change; results equal on every case and run, each a single sum.

| Case | Run | Base | Head | Change |
|---|---|---|---|---|
| `highlight_ansi(body, 80, query => 'apple')`, 500 docs of 400 words | 1 | 1937.13M [1937.05-1939.25] | 1924.88M [1924.70-1925.21] | -0.632% |
| | 2 | 1938.36M [1937.42-1948.45] | 1924.32M [1924.17-1931.60] | -0.724% |
| `highlight_ansi(body, 0, ...)`, same docs | 1 | 1712.72M [1711.45-1714.82] | 1697.22M [1697.12-1697.65] | -0.905% |
| | 2 | 1712.74M [1712.06-1723.53] | 1697.37M [1696.84-1700.84] | -0.898% |
| `highlight(body, query => 'apple')`, same docs | 1 | 1711.98M [1711.83-1720.97] | 1712.48M [1712.30-1716.59] | +0.029% |
| | 2 | 1713.04M [1712.62-1715.78] | 1712.27M [1711.81-1713.02] | -0.045% |
| `highlight_ansi(body, 80, ...)`, 50 docs of 2,000 words, every other marked | 1 | 1312.49M [1312.31-1312.77] | 1081.88M [1081.75-1082.37] | -17.571% |
| | 2 | 1314.04M [1313.20-1315.19] | 1082.75M [1082.62-1083.87] | -17.602% |
| binding: `highlight(body) FROM hb WHERE body ==> 'apple'`, 50 rows of 40 words, three text keys | 1 | 26.98M [26.89-27.43] | 26.26M [26.12-26.67] | -2.671% |
| | 2 | 27.43M [27.01-27.85] | 26.25M [26.03-26.58] | -4.287% |
| `snippet(body, query => 'apple')`, 500 docs of 400 words | 1 | 1789.49M [1789.04-1789.72] | 1776.37M [1776.27-1776.90] | -0.733% |
| | 2 | 1789.64M [1789.10-1790.48] | 1776.25M [1775.71-1776.88] | -0.748% |

No row is slower than +0.1%: the largest is +0.029% (case 3, run 1; -0.045% in run 2). Case 4's drop is I2's linear merge. Case 5's sum is equal, so both sides bind and mark alike; the head's fewer instructions there are not profiled.

Analysis and engine highlight (bench/analysis_ab/ab.sh, head d76ea6a, 6 rounds, two runs: logs/ab-fr1-analysis-1-20261218-082850.log, logs/ab-fr1-analysis-2-20261218-085910.log). Both sides built with their vendored rust-stemmers (in each log's build lines) against their Cargo.lock's 32 registry packages; results equal on every case.

| Case | Run | Base | Head | Change |
|---|---|---|---|---|
| analyze, `standard stem=english`, English vocabulary | 1 | 2.5933G [2.5891-2.6010] | 2.5925G [2.5891-2.6057] | -0.032% |
| | 2 | 2.5892G [2.5891-2.5942] | 2.5891G [2.5891-2.5944] | -0.003% |
| analyze, `standard stem=greek`, Greek vocabulary and random Greek words | 1 | 8.7445G [8.7327-8.7462] | 8.7358G [8.7327-8.7426] | -0.100% |
| | 2 | 8.7361G [8.7359-8.7487] | 8.7364G [8.7360-8.7380] | +0.003% |
| analyze, `standard` | 1 | 0.3652G [0.3647-0.3656] | 0.3648G [0.3647-0.3657] | -0.113% |
| | 2 | 0.3647G [0.3647-0.3647] | 0.3647G [0.3647-0.3652] | +0.000% |
| engine highlights, `standard stem=english`, `tion OR "the house"` | 1 | 4.1515G [4.1480-4.1583] | 3.8910G [3.8881-3.8988] | -6.276% |
| | 2 | 4.1446G [4.1423-4.1450] | 3.8886G [3.8880-3.8905] | -6.176% |

No row is slower than +0.1%: the largest is +0.003%. The engine highlight's drop is F6's (numbered terms, no token clones).

Engine build and merge (bench/engine_ab/ab.sh as fixed in e33a65e, head e33a65e; both sides built with their vendored rust-stemmers against their Cargo.lock's 32 registry packages, in each log's build lines; phase instructions in billions, median [min-max]; 6 rounds, two runs: logs/ab-fr1-engine-patched-1-20261218-090756.log, logs/ab-fr1-engine-patched-2-20261218-094236.log). The two runs before e33a65e refused to measure (logs/ab-fr1-engine-1-20261218-090201.log, logs/ab-fr1-engine-2-20261218-090242.log).

| Mode | Run | Base | Head | Change |
|---|---|---|---|---|
| build 300,000 | 1 | 49.9418 [49.8833-49.9704] | 49.9237 [49.9075-49.9431] | -0.036% |
|  | 2 | 49.9201 [49.8992-49.9552] | 49.9355 [49.9140-49.9506] | +0.031% |
| merge 8 segments, 1 thread | 1 | 14.0196 [13.9974-14.0355] | 14.0256 [14.0211-14.0684] | +0.043% |
|  | 2 | 14.0249 [14.0069-14.0663] | 14.0247 [14.0140-14.0326] | -0.002% |
| merge 8 segments, 4 threads | 1 | 14.1385 [14.0935-14.1902] | 14.1092 [14.0754-14.1523] | -0.208% |
|  | 2 | 14.1026 [14.0876-14.1723] | 14.0935 [14.0511-14.1002] | -0.064% |

Nothing is slower than +0.1%: the largest is +0.043% (1 thread, run 1). One median lies outside ±0.1%, on the cheaper side: -0.208% (4 threads, run 1; -0.064% in run 2); see the rulings.

### Final checks, on the committed head ae6deae with no tracked change (logs/final-fr1-head.txt); the newest tracked source file is 07:34:23, every log below is later

- Engine `cargo test`: 533 passed, 0 failed, 1 ignored (logs/final-fr1-engine-test.log; the earlier 532 plus `merge_touching_is_linear`). `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`: 43 passed (logs/final-fr1-merge-memory.log; the earlier 42 plus `highlight_reservations_fail_cleanly`).
- CHECK18: pgrx 898/898, isolation 9/9, TAP Files=37 Tests=1172 PASS (logs/final-fr1-check18.log).
- CHECK17 (BITBM25_PREV_INSTALL unset): pgrx 896/896, isolation 9/9, TAP Files=37 Tests=1172 PASS (logs/final-fr1-check17.log).
- Warnings: every count equals the baseline (logs/final-warnings.log): engine 0 in all six; pg 11, 10, 11, 21, 11, 11, 11 and 11 with --tests (logs/final-fr1-warnings.log, each check's output in logs/warnings-fr1/).
- The commits after ae6deae (90437bf, e33a65e and this ledger's) change only bench/ab_tests/, bench/engine_ab/ab.sh and this directory, which no check reads; see the rulings.

## Fix round 2

Brief: fr2-brief.md (Codex re-check /Volumes/ExternalData/esd-logs/fixes-recheck.md, findings 1-9), from 98eb1cb, and a security review of finding 2's fix that the coordinator relayed. Logs in logs/, named `fr2-<item>-red.log` and `fr2-<item>-green.log`. Two subagents took parts: one did findings 5 and 7, the other findings 6, 8 and 9 (the A/B harnesses). Their commits are on piece-fixes with the rest.

### Fixed

- Fixed: finding 1, one binding rule. Test `one_binding_rule_in_every_key_order` covers the re-check's three-key example and the duplicate-column example, in both key orders, through scan, settings, join, cost and highlight. It runs on 17 and 18. RED: fr2-f1-red.log (14 cases bind another key, e.g. `o4 scan: ERROR 0A000: ==> can only be used with a bitbm25 index scan`). GREEN: fr2-f1-green-pg18.log (171 passed), fr2-f1-green-pg17.log (170). Commits fdf8594 (RED), b28b212 (fix).
- Fixed: finding 2, no backend abort from a large highlight.
  - The fix: before a highlight, snippet or highlight_info call allocates, pg computes the call's proven heap bound (src/heap_bound.rs). The bound counts the analyzer's worst case per byte (from the existing proofs), the query's span programs' interval lists, the matcher's scratch, the marks, and each output's own costs. A call past `bitbm25.highlight_memory_limit` is refused with ERROR 53400 naming the setting. Phrase and span marks, and snippet HTML, are charged against what is left of the limit as they are built. A refusal keeps the first error, stops the analysis (tokenizer callbacks return ControlFlow) and drops partial storage. The engine's out-of-memory error carries no payload.
  - Tests: `highlight_refused_past_its_memory_limit` (pgrx); `highlight_refusal_keeps_the_first_error`, `highlight_out_of_memory_carries_no_payload` and `highlight_refusal_stops_the_analysis` (merge_memory). Two tests are GREEN-only: `highlight_heap_within_its_bound` (tests/memory.rs: eleven adversarial documents, peak against bound, and a budget of bound-1 refused with nothing allocated) and `highlight_heap_within_what_its_budget_counts` (pgrx: each output's measured heap against what its budget counted).
  - RED: fr2-f2-red.log (no such setting). fr2-f2-red-engine.log: the out-of-memory error carried a payload (`out of memory highlighting a value (Placed)`); an overflow came back instead of the refusal; and the refusal came at the first term in 65.69 ms of a 75.28 ms highlight.
  - GREEN: fr2-f2-green-engine.log (lib 31, memory 2, merge_memory 4); fr2-f2-green-pg18.log (functions_tests, diag_tests, explain_error_pages: 148 passed); fr2-f2-green-pg17.log (148); fr2-f2-green-tap.log (t/007 PASS). Dev runs are in fr2-f2-dev-*.log; fr2-f2-dev-pg18-heap.log has the pgrx heap test's numbers (each output's counted heap is 4.3x to 14.9x its measured heap).
  - Commits 6432d8d (RED), 77ae644 (fix).
- Fixed: finding 2's review, the security review of 77ae644 relayed by the coordinator.
  - Two defects. A TINQL fuzzy distance (any u32) overflowed `pattern_heap`: a test build panicked and a release build wrapped. And, found while costing it: `Edits` held a term's rows to `MAX_EDIT_CELLS` by the last row's width only.
  - Tests (tests/memory.rs): `highlight_bound_of_far_fuzzy_terms` takes word~4000000000 and word~4294967295. Neither may panic, each bound must be at least word~2's, each must be refused under word~2's bound with nothing allocated, and the real peak must stay within its heap. `fuzzy_rows_within_their_cap` checks the edit rows' cap.
  - RED: fr2-f2-fuzzy-red-debug.log (`attempt to multiply with overflow` at heap_bound.rs:325, for both distances). fr2-f2-fuzzy-red.log is the release build, which passes (see rulings). fr2-f2-rows-red.log: a 256-letter literal at distance 99,744 against one 100,000-letter term peaked at 203,590,749 bytes.
  - GREEN: fr2-f2-fuzzy-green.log (test build, both tests); fr2-f2-fuzzy-green-release.log (all nine memory tests: the far terms' bound is 252.9 MB against word~2's 215.4 MB, with a peak of 30.1 MB); fr2-f2-saturate-dev-pg18.log (functions_tests 138 on 3b787d0).
  - Commits 7a0e924, 7c689cf (RED); 457faac (fix: the bound saturates, fuzzy terms are costed as `Edits` holds them, and `Edits` is capped by the band's width); 3b787d0 (pg's tag and fragment-HTML costs saturate).
- Fixed: finding 3, standby readers. Test `planning_and_inspection_read_as_their_metapage_did` (block_access_tests) runs costing, index_info, prewarm and the other chain reads on a capture that began in recovery. RED: fr2-f3-red.log (4 of 12 wrong), fr2-f3-red-generic.log (the generic-plan case raised no error). GREEN: fr2-f3-green-pg18.log (82 passed), fr2-f3-green-pg17.log (81). Commits af4d8f4, 9b6d746 (RED), 5e290e8 (fix), e047010 (drops the generic-plan case; see rulings).
- Fixed: finding 4, a linear merge for distinct parts.
  - Tests: `merge_touching_is_linear_in_distinct_parts` (engine, 32,000 touching marks of distinct parts); `highlight_merge_polls_for_interrupts` (pgrx: a cancel at each poll gives 57014); t/007_cancel.pl (the whole result or the timeout's cancel, never another error).
  - RED: fr2-f4-red-engine.log (269.48 ms touching against 356 µs apart); fr2-f4-red.log (`highlight cancelled at highlight:2: got "100007"`, no 57014).
  - GREEN: fr2-f4-green-engine.log, fr2-f4-green-pg18.log (137 passed), fr2-f4-green-pg17.log (137), fr2-f4-green-tap.log (007 PASS).
  - Commits 3188e14, a33fd1d (RED), a8f4bb2 (fix).
- Fixed: finding 5, Postgres 18's grouped control. Test `bound_correlated_outer_columns`: the grouped outer document resolves through its level's grouping expressions, `a.bio` stays unbound, and 17 and 18 give the same result. RED: fr2-f5-red.log (7 cases wrong on 18, e.g. R17 (c) `no query to highlight`); fr2-f5-red-pg17.log passes, since 17 already binds. GREEN: fr2-f5-green-pg18.log, fr2-f5-green-pg17.log. Commits 3fee7f9 (RED), 656b77f (fix).
- Fixed: finding 6, A/B isolation. Test bench/ab_tests/isolation.sh runs two A/Bs at once, including the engine A/B and identical labels; each run must keep its own sources, workspace and log. RED: fr2-f6-red.log (`1 logs of label eng, not 2`; `its log holds 12 measurements, not 6`). GREEN: fr2-f6-green.log, with lockfile, multirow, patched and concurrent (fr2-f6-green-*.log). Commits be627ff (RED), c596186 (fix).
- Fixed: finding 7, ANSI wrap width. Test `highlight_ansi_lines_fit_beside_marks_holding_whitespace`. RED: fr2-f7-red.log (95 wrong of 962 renders). GREEN: fr2-f7-green.log. Commits fd8f53a (RED), 8301a8f (fix).
- Fixed: finding 8, framed Postgres A/B results compared round by round. Test bench/ab_tests/framed.sh. RED: fr2-f8-red.log (`a run whose results differ succeeded`; cases 2-4 not reported different). GREEN: fr2-f8-green.log, with concurrent, isolation and multirow. Commits 0cc8e1a (RED), fb32a5f (fix).
- Fixed: finding 9, the analysis and highlight A/Bs compare a digest of their output outside the timed section, and the missing workloads are added. Tests bench/ab_tests/digest.sh and results.sh. RED: fr2-f9-red-digest.log (`the analyses of 'ab cd' and 'abcd' give one result`), fr2-f9-red-results.log (`a run whose sides' results differ succeeded`). GREEN: fr2-f9-green-digest.log, fr2-f9-green-results.log, with concurrent, isolation, lockfile and patched. Commits c113341 (RED), 7b27eaa (fix); 44551f8, 743f635 and 5f8b2e3 add the workloads and smoke runs (logs/ab-fr2-smoke-*.log).
- Fixed: the round's performance regressions. The first A/Bs, on 3b787d0, found three: highlight case 1 +1.410%, case 8 +0.962% and case 22 +0.537% against 36812b9 (logs/ab-fr2-highlight-36812b9-1-20261218-173913-Jz5vhB.log), and standard analysis +2.689% (dense) and +1.865% (en) (logs/ab-fr2-analysis-36812b9-1-20261218-173916-8Oheug.log). Two three-round A/Bs split them by commit: 98eb1cb to a8f4bb2 holds case 1's (+2.958%), and a8f4bb2 to 3b787d0 holds case 8's (+0.992%) and case 22's (+0.332%) (logs/ab-fr2-attr-*.log). The chains then running were stopped (logs/stopped-*).
  - Analysis, from finding 2's stoppable callbacks. The chain's push is out of line, so every analysis returned and tested a ControlFlow per token; and for_each_token's wrapper borrowed its callback, one more load a token in ngram's loop (seen in the disassembly). RED: fr2-perf-analysis-red.log (abench against 98eb1cb: standard +2.59% dense, +1.83% en, ngram +1.77%). Fix 4523077: the stop is a const parameter, a chain that can't stop checks nothing, each push is an inlined check around its out-of-line work, and the wrappers own their callback. Fix caf25b5: the chain takes its term buffer before the plain path's early return again, as 98eb1cb did (77ae644 had moved it, which cost about 4 instructions a token). GREEN: fr2-perf-analysis-green.log, against 98eb1cb: at caf25b5, standard -0.08% (dense) and -0.01% (en), english -0.01%, whitespace +0.02%; at 4523077, ngram -0.01%, edge_ngram +0.01%, greek +0.03%. The inlined check alone measured the same as the const parameter without it (cg against fin in that log); it is kept, and the A/Bs below measure the result. Compile checks fr2-perf-analysis-check.log, fr2-perf-take-check.log.
  - highlight_ansi's width pass, from finding 7's fix. RED: fr2-perf-ansi-red.log (a copy of each pass over hd's documents: 214M instructions at 98eb1cb, 252M after finding 7). Fix d19b1c5: 198M. Its breaks equal finding 7's on 400,000 random documents at seven widths (fr2-tools/wrapbench-main.rs, wrapbench-opt.rs). Compile check fr2-perf-ansi-check.log.
  - The budget check, from finding 2. RED: fr2-perf-bounds-red.log (a bound costs 572 to 739 instructions a call; cost::tags' four substring searches 2,939). Fix e95fd0c: `FieldHighlighter` remembers 64 bounds, each with every input of heap_bound::bound, so a value whose sizes it has seen pays 75 instructions; cost::tags searches for `$` first (105). GREEN: fr2-perf-bounds-green.log (`field_highlighter_remembers_exact_bounds`: bounds, highlights and refusals equal the Highlighter's). Compile check fr2-perf-bounds-check.log (the pg warnings are the baseline's).
  - The A/Bs on e95fd0c are below.

- Fixed: a stuck bench lock that I caused. /Volumes/ExternalData/bench.lock is a directory lock: mkdir, then owner.txt, released with rm and rmdir. To measure two engine variants and the snippet microbenchmark, I wrapped them in `lockf -k /Volumes/ExternalData/bench.lock`. At 23:37 the lock was free, so lockf created a plain zero-byte file in its place and kept it. After that no `mkdir` could take the lock, and the A/B runs fr2-highlight-36812b9-2 and fr2-engine-98eb1cb-1 waited from 23:20 until the coordinator removed the file at 01:11. Their timings are unaffected, since the runs only waited, and so are my two runs' instruction counts. Their logs no longer claim the bench lock (fr2-perf-stop-variants.log, fr2-perf-snippet-titles.log).
  - No tool file used lockf on it; fr2-tools/abs.sh, edited at 23:43, only formats the tables.
  - New: fr2-tools/benchlock.sh runs a command under the lock as bench/pg_ab/ab.sh takes it, and refuses to wait on a path that isn't a directory. Tested on scratch paths: a run takes the lock and releases it, and a plain file is refused with rc 2.

### Rulings

- fixes-fr2: Ruling: finding 3's test drops its generic-plan case (e047010) — why: 9b6d746's case raised nothing even with the manifest broken and the metapage read after recovery (fr2-f3-red-generic.log): a generic plan's costing never reads the manifest, so the case tested no reader; planning's own manifest reads (multi-index and aggregate costing) now take their metapage read's state like every read_manifest — cost if wrong: a planning path that reads a chain apart from read_meta reports corruption for a replay reused before a promotion; none is known.
- fixes-fr2: Ruling: the GUC is `bitbm25.highlight_memory_limit`: an integer in kB, default 1GB, minimum 64kB, SUSET, refusing with SQLSTATE 53400 (configuration_limit_exceeded) — why:
  - 1GB is Postgres's MaxAllocSize, the largest single allocation it makes. work_mem's 4MB would refuse documents of about 10 KB, at the bound's few hundred bytes per byte.
  - SUSET and 53400 follow temp_file_limit, which also stops one statement from exhausting a shared resource: a user can't lift the protection, and a superuser can (ALTER ROLE/DATABASE SET).
  - Postgres's own to_tsvector refuses a tsvector over 1MB, so a document of a few MB is already past what Postgres text search takes.
  - At the default, the proven bound admits about 1.5 to 4 MB of English-like or one-letter text (240 to 700 B per byte for the common analyzers). A stacking analyzer reads at most 349 KB (2^20 tokens), and that fits at ngram 1..3 (about 490 MB). Every test and A/B document fits.
  - cost if wrong: a deployment that highlights documents of tens of MB must raise the setting, which the ERROR's HINT names.
- fixes-fr2: Ruling: the bound counts what the engine allocates on the Rust heap, and not what Postgres allocates (the palloc'd copy of the result, jsonb_in). On the Rust heap that is analysis buffers, placed tokens and terms, the span programs' interval lists, the matcher's scratch, marks, merged marks, and the output's tags, ANSI lines, JSON and snippet HTML — why: palloc fails cleanly with ERROR 53200 past MaxAllocSize or the machine's memory, which is the convention the budget follows; the Rust heap is what aborts — cost if wrong: a result's Postgres copy can double the call's peak, which is still at most twice the setting.
- fixes-fr2: Ruling: phrase and span marks, the tokens a span holds, and each snippet mark's terms are charged as they are built, against what the bound leaves of the limit; they are not bounded upfront — why: their count depends on where the matches fall (up to quadratic in a document's tokens for nested spans), so an upfront bound would refuse ordinary documents. The charge refuses with the same ERROR before the allocation it counts, and a refusal drops all partial storage (the test's proximity case is refused with nothing held) — cost if wrong: a document is refused partway through, after work that the upfront check would have spared.
- fixes-fr2: Ruling: a snippet's fragment HTML is checked exactly before it is rendered (`html_room`: escaped text up to 6 bytes per byte, plus tags per mark), not bounded from max_num_chars — why: a fragment widens to whole tokens, so it can pass max_num_chars — cost if wrong: none found; the check is exact.
- fixes-fr2: Ruling: marks-only callers (highlight, highlight_ansi, highlight_info) build no mark terms and hold no tokens. tests/memory.rs's `highlight_heap_per_document_byte` compares marks without terms and requires `marks()`'s to be empty — why: those outputs never read them, and the bound is lower without them — cost if wrong: none; snippets (with tokens) keep them, and their outputs are unchanged in every test.
- fixes-fr2: Ruling: the engine's out-of-memory error is `io::Error::from(ErrorKind::OutOfMemory)` with no payload, and the budget's is `io::Error::from(ErrorKind::QuotaExceeded)` — why: `From<ErrorKind>` allocates nothing; pg formats its ERROR after the engine has returned and dropped its storage — cost if wrong: the engine's message no longer names the site; pg's ERROR names the call and the document's bytes.
- fixes-fr2: Ruling: per-call-site state stays outside the call's budget: the compiled Highlighter (its patterns' automata and span programs) and site.df, the per-site document-frequency cache. Regex patterns are costed at 24 MiB, which is the regex crate's documented default limits (size_limit 10 MiB plus dfa_size_limit 2 MiB), doubled — why: both are built once per call site and bounded by the query, not the document — cost if wrong: a query of very many patterns holds that state across rows, as before this round.
- fixes-fr2: Ruling: Lindera's reading forms have unbounded bytes per token, so their bound is unproven. It is taken as the largest token count the budget allows, and a document past that is refused as over the limit (QuotaExceeded), not admitted — why: no silent failure; no proof of a reading form's length exists — cost if wrong: Lindera reading-form highlights refuse sooner than a proof would.
- fixes-fr2: Ruling: n-gram analysis counts one character per byte (two under accents=ascii). This rests on the new exhaustive test `folding_keeps_a_character_per_byte`: for every scalar, the lowercase, the NFD without marks, and both together are at most one char per byte — why: the gram count is chars times grams, and one char per byte is what makes it a byte bound — cost if wrong: none while the test passes on every Unicode scalar.
- fixes-fr2: Ruling: third-party segmenters' internal buffers (jieba, lindera) are counted as a constant per token (64 and 256 B, tripled for growth), unmeasured — why: the feature builds are in neither the A/Bs nor the close checks (they compile clean: `cargo check --features jieba,icu,chinese-convert,lindera-ja`); the constants exceed their token structs — cost if wrong: a jieba or lindera highlight peaks past its bound by those crates' internals.
- fixes-fr2: Ruling: a snippet's per-term search statistics are a constant 512 B in `cost::snippet` — why: Search::stats holds a term's statistics and its name — cost if wrong: a snippet query of thousands of long terms is undercounted by their bytes past 512.
- fixes-fr2: Ruling: the peak-against-bound tests (engine `highlight_heap_within_its_bound`, pgrx `highlight_heap_within_what_its_budget_counts`) are GREEN-only — why: they call the new bound API, which has no RED. Finding 2's RED is the refusal (pgrx: no such setting) and the refusal path (three merge_memory tests), as fixes-fr1's F6 ruled for its marks-only API — cost if wrong: none beyond the missing RED.
- fixes-fr2: Ruling: the refusal stops the analysis through the tokenizers' emit callbacks, which return ControlFlow, and only a highlight's placement can stop: the stop is a const parameter of the chain (4523077) — why: a refusal at the first term must not analyze the rest of the document (RED: refused at the first term in 65.69 ms of a 75.28 ms highlight); a runtime test after each token cost standard analysis +2.6% (fr2-perf-analysis-red.log), and the builder never stops — cost if wrong: the chain is compiled twice for the highlight's analyzers, a larger binary.
- fixes-fr2: Ruling: the far-fuzzy RED is the test build's overflow panic; the release run of the same test passes (fr2-f2-fuzzy-red.log) — why: in release, the two distances' `pattern_heap` wrap to 1.5e19 and 5.2e11 bytes (the quadratic modulo 2^64). Both are above word~2's 215 MB bound, so both were refused under it. A wrap below a budget needs the quadratic to land within a budget of a multiple of 2^64; its steps near m = 2^32 are about 2^37.6 bytes, so no test distance shows it — cost if wrong: none now; every sum and product saturates, and the test build's panic was the reviewed defect.
- fixes-fr2: Ruling: a saturated value stays saturated through a division (`ceil_div`, `floor_div`), and the bound keeps its floor divisions where it had them — why: u64::MAX divided would be a finite number below the true value; floors keep every bound unchanged where nothing saturates — cost if wrong: none; for every input that fits u64 the bound is unchanged (the memory tests' numbers are equal before and after).
- fixes-fr2: Ruling: a fuzzy term's state is costed per call from the longest term the value can hold (min(`max_term_bytes`, the distinct terms' bytes)), not from the query alone — why: `Edits` reads a term to at most min(L + m, its characters) characters, so a far distance costs no more than the value's longest term. From the query alone, a distance of 4e9 would cost tens of MB for any document — cost if wrong: none found; on the test's document the far terms' bound is 1.17x word~2's.
- fixes-fr2: Ruling: `Edits` keeps a term's rows only while the band's width (min(2m + 1, L + 1)) times its rows fits `MAX_EDIT_CELLS`; it used the last row's width — why: earlier rows are the band's width, so the old check let a long term at a large distance keep up to 257 times the cap (203 MB measured). It is the same check with the right width: a fuzzy term whose rows fit 4 Mi cells is tested exactly as before, and past that the term is tested alone, with the same answer — cost if wrong: such terms lose row reuse with the terms after them, and only past 4 Mi cells.
- fixes-fr2: Ruling: of pg's output costs, only the tags' and the fragment HTML's saturate (3b787d0) — why: they multiply two input sizes (tag lengths by query parts or marks). The others multiply one input size, at most Postgres's 1 GB, by a constant, which stays far below 2^64 — cost if wrong: none while Postgres's text limit holds.
- fixes-fr2: Ruling: `FieldHighlighter` remembers a bound with every input it is a function of (the value's bytes, tokenized bytes and elements, with_tokens, the budget, the downstream costs), 64 slots chosen by the value's sizes, one bound per slot — why: a bound remembered by fewer inputs could admit a value past the limit; 64 slots hold a field's common sizes, and a miss computes the bound as 3b787d0 did — cost if wrong: a field whose values' sizes all differ misses each time and pays the bound plus a compare.
- fixes-fr2: Ruling: the width pass's equivalence with finding 7's is shown by a random differential run in the experiment folder (fr2-tools/wrapbench-*.rs: 400,000 documents at seven widths), not by a new repository test — why: finding 7's test `highlight_ansi_lines_fit_beside_marks_holding_whitespace` (962 renders, run by CHECK18 and CHECK17) and the functions tests pin the output; the differential run compared the passes directly — cost if wrong: a break that differs from finding 7's on an input neither generated.
- fixes-fr2: Ruling: the budget check's cost is measured as e95fd0c against a8f4bb2, finding 2's parent (logs/ab-fr2-budget-a8f4bb2-*.log) — why: that span holds finding 2, its review and the three performance fixes, so on every case but the ANSI widths it bounds the check's cost from above; case 1's width pass (d19b1c5) lowers it there, and case 2 (width 0) has no width pass — cost if wrong: on case 1 the check's own cost is hidden by d19b1c5's saving.
- fixes-fr2: Ruling: two medians above +0.1% against 36812b9 are noise: case 25 at +0.128% (run 1; +0.067% in run 2) and case 24 at +0.122% (run 2; +0.013% in run 1) — why:
  - Cases 23 to 25 build an index, insert, delete and vacuum; they run no highlight.
  - One A/B ran case 25's four steps as cases (logs/ab-fr2-case25-36812b9-e95fd0c-20261218-201345-07xszP.log): the insert -0.064%, with the delete -0.091%, with the vacuum +0.018%, and case 25 whole +0.029%.
  - Case 24's run 2 median comes from rounds whose pairs differ by -0.03% to +0.08%, except round 5, whose head is +0.63%. Its rounds spread 0.36% (3926M to 3940M).
  - In each case the other run, and both runs against 98eb1cb, are below +0.1%.
  - cost if wrong: an insert, delete and vacuum cycle about 0.1% slower than before round 1.
- fixes-fr2: Ruling: CHECK18's first run on e95fd0c failed isolation's facet_stale; the close check counts the rerun on the same head, which passed — why: in the merge permutation, s1_work read full_counts 1 and heap_fetches 2000 where the expected output has 2 and 0. VACUUM had marked no page all-visible, so another session's snapshot was holding the horizon back (CHECK18 runs on the pgrx server that other agents share). The 2026-12-04-execution-scale ledger records the same symptom, and ea8abf9 narrowed it by turning autovacuum off for those tables. No replication slot or prepared transaction was holding it. Nothing changed between the runs (logs/final-fr2-check18.log, logs/final-fr2-check18-rerun.log) — cost if wrong: a real fault in facet merges' use of the visibility map would look like this flake, and the next CHECK18 would show it again.
- fixes-fr2: Ruling: the engine A/B's dense highlight (`highlight:standard:a_OR_q:dense`) stays +0.86% against 98eb1cb; it is -33.9% against 36812b9 — why: the case is 20 documents of 120 KB with a mark on nearly every token, through `Highlighter::highlights`, which builds tokens and mark terms. Its cost is the early stop that finding 2 requires:
  - With place() at `place_each::<false>`, the case measures 3460.5M against 98eb1cb's 3461.2M; e95fd0c measures 3491.0M. So the stop costs about 31M, 8 instructions a token. The mark terms' charges cost 9M more, and the rest of finding 2 wins that back.
  - Four cheaper designs measured no better (logs/fr2-perf-stop-variants.log). The flow returned through push, with no stopped field: -2.7M, but standard analysis +0.44%. That with one charge a mark: the same. The field tested before each push: no change. The refusal arm cold: +5M.
  - Postgres reaches this path only through snippets, and every snippet case below is faster than 98eb1cb and than a8f4bb2. Postgres's dense highlight (case 18) builds neither tokens nor mark terms, and is -10.7%.
  - cost if wrong: a snippet of a long document with a mark on nearly every token costs up to 0.9% more than at 98eb1cb, and a third less than before round 1.
- fixes-fr2: Ruling: mixed case 2 (a bound snippet of 1,600 8-word jsonb titles) is about +0.11% against 98eb1cb by the engine's own count. The Postgres A/B measured +0.116% (run 1) and -0.396% (run 2) — why: the Postgres A/B can't resolve this case to 0.1%, so the engine's count decides it:
  - Each A/B runs fresh clusters, and the same commit measured 284.3M in one A/B and 286.6M in another. The chain 98eb1cb to a8f4bb2 to e95fd0c measured -1.404% and +0.751% (logs/ab-fr2-mixed2-*.log), 0.8% away from the direct A/B.
  - Counted in the engine alone (logs/fr2-perf-snippet-titles.log), a call costs about 41,570 instructions at 98eb1cb, 41,530 at a8f4bb2 and 41,760 at e95fd0c. That is +190 a call, 0.30M of the case's 285M (+0.107%).
  - Finding 2's budget check is the +230 over a8f4bb2 (+0.13% of the case): the remembered bound's lookup (75), the early stop (about 8 a token) and the mark terms' charges (about 33 a mark). No cheaper form of these was found; see the stop's variants above.
  - cost if wrong: a snippet of a short value costs about 200 instructions more than at 98eb1cb, 0.1% of a query that makes 1,600 of them.
- fixes-fr2: Ruling: the close checks on e95fd0c stand for the ledger commit after it — why: that commit changes only .superpowers/sdd/fixes/ (this ledger, its logs and its tools), which no build, test or check reads; e95fd0c is the round's last change to anything compiled, tested or benchmarked, and fixes-fr1 closed the same way — cost if wrong: none; every file the checks read is byte-identical in both commits.
- fixes-fr2: Ruling: the A/B chains first started on 77ae644 were stopped during their builds when the review came in, and restarted on 3b787d0. Their build-only logs are kept as logs/stopped-ab-fr2-*.log — why: the A/Bs measure the final code — cost if wrong: none; no round had run.
- fixes-fr2: Ruling: the mixed A/B runs against 98eb1cb only — why: its setup's header shows that on 36812b9 its keyword-key cases crash (fixes-fr1's C1) and its grouped case binds differently (C2) — cost if wrong: none; its paths did not exist correctly before 98eb1cb.
- fixes-fr2 (carried from the subagents): Ruling: the A/B harness choices are as follows — why: their reasons are in the commits — cost if wrong: as noted there.
  - pg ngram highlights are dropped (highlight-options-conflict); stacked analyzers are covered by analysis_ab.
  - the grouped correlated case is in the mixed set.
  - the stand-in cargo identifies builds by phase_instructions.
  - multirow results go through `\o`.
  - clusters use `initdb -E UTF8 --locale=C`, so they are not comparable with fr1's.
  - NULL is marked by a random string per run.
  - results compare round by round.
  - engine_ab makes fresh builds, with noclobber logs.
  - the DefaultHasher digest is not comparable across toolchains.
  - an analysis case's key is its whole line.
  - the median line is labelled "B vs A" but prints A first.
- fixes-fr2 (carried from the F5/F7 subagent): Ruling: as follows — why: their reasons are in the commits — cost if wrong: as noted there.
  - the grouped right side is renamed only in describe.
  - a nested `==>` naming the grouped outer document still misses on 18.
  - I3's break positions are kept.
  - trailing whitespace before a newline is not counted.

### A/Bs (head e95fd0c; both sides built fresh by the fixed harnesses, alternating order, 6 rounds; instructions, median [min-max])

Each table shows the head's change against each base and run, and the medians of its first column. The harnesses check that both sides' results are equal in every round (findings 8 and 9).

#### Highlight generation in Postgres (bench/pg_ab/ab.sh, release packages; setup fr2-ab-highlight-setup.sql, cases fr2-ab-highlight-cases.txt)

logs: ab-fr2-highlight-36812b9-1-20261218-195215-zWAdxJ.log (head e95fd0c), ab-fr2-highlight-36812b9-2-20261218-232004-REjKWh.log (head e95fd0c), ab-fr2-highlight-98eb1cb-1-20261218-201054-6xHSj9.log (head e95fd0c), ab-fr2-highlight-98eb1cb-2-20261219-011443-buEt4y.log (head e95fd0c)

| Case | 36812b9 run 1 | 36812b9 run 2 | 98eb1cb run 1 | 98eb1cb run 2 | base, head (first column) |
|---|---|---|---|---|---|
| case 1 | -2.485% | -2.476% | -1.832% | -1.845% | 1996.54M [1996.13-1999.07], 1946.92M [1946.73-1949.49] |
| case 2 | -2.132% | -2.119% | -1.365% | -1.268% | 1770.96M [1770.60-1772.05], 1733.21M [1733.13-1735.89] |
| case 3 | -1.837% | -1.827% | -1.862% | -1.807% | 1770.51M [1770.42-1771.02], 1737.98M [1737.89-1738.41] |
| case 4 | -27.685% | -27.719% | -13.059% | -12.927% | 1372.60M [1372.53-1373.28], 992.59M [992.55-993.20] |
| case 5 | -6.863% | -6.623% | -4.522% | -3.760% | 27.54M [27.54-27.98], 25.65M [25.56-25.88] |
| case 6 | -1.263% | -1.257% | -0.612% | -0.587% | 1791.61M [1791.46-1792.08], 1768.98M [1768.72-1769.40] |
| case 7 | -4.784% | -4.593% | -2.741% | -2.457% | 310.85M [310.78-311.49], 295.98M [295.95-296.41] |
| case 8 | -3.062% | -3.412% | -2.816% | -2.450% | 475.17M [475.06-475.39], 460.62M [460.51-460.97] |
| case 9 | -4.118% | -4.255% | -1.666% | -1.785% | 8848.07M [8847.16-8854.91], 8483.73M [8483.17-8484.32] |
| case 10 | -3.434% | -3.484% | -1.948% | -1.727% | 439.12M [438.91-439.16], 424.04M [423.89-424.14] |
| case 11 | -4.643% | -4.835% | -0.270% | -0.177% | 7659.97M [7659.59-7660.67], 7304.28M [7303.95-7304.78] |
| case 12 | -6.386% | -6.445% | -0.060% | -0.151% | 7609.24M [7608.01-7613.32], 7123.33M [7122.64-7124.07] |
| case 13 | -3.804% | -4.063% | -0.295% | -0.149% | 7882.16M [7881.79-7882.49], 7582.31M [7581.90-7584.07] |
| case 14 | -3.728% | -3.864% | -1.466% | -1.326% | 6825.47M [6825.11-6825.75], 6571.04M [6570.89-6577.21] |
| case 15 | -3.736% | -3.860% | -1.727% | -1.550% | 730.95M [730.64-731.06], 703.64M [703.38-704.08] |
| case 16 | -2.554% | -2.549% | -0.275% | -0.597% | 85.34M [85.33-85.51], 83.16M [83.15-83.51] |
| case 17 | +0.000% | -0.358% | -0.119% | +0.595% | 8.34M [8.33-8.73], 8.34M [8.32-8.55] |
| case 18 | -38.393% | -38.406% | -10.682% | -10.682% | 5094.36M [5092.48-5095.96], 3138.47M [3137.69-3139.31] |
| case 19 | -34.195% | -34.194% | -1.761% | -1.721% | 5100.09M [5099.31-5103.90], 3356.11M [3355.83-3356.93] |
| case 20 | -2.279% | -2.242% | -0.249% | -0.245% | 1733.85M [1733.63-1734.05], 1694.33M [1694.28-1695.32] |
| case 21 | -3.139% | -3.177% | -1.301% | -1.254% | 1084.60M [1084.59-1086.97], 1050.55M [1050.53-1051.25] |
| case 22 | -0.024% | +0.026% | +0.099% | -0.013% | 1562.23M [1560.07-1565.22], 1561.86M [1559.36-1564.08] |
| case 23 | -0.048% | -0.076% | +0.221% | +0.008% | 3831.66M [3827.79-3864.29], 3829.82M [3827.38-3854.95] |
| case 24 | +0.013% | +0.122% | +0.169% | +0.053% | 3931.37M [3924.92-3943.27], 3931.88M [3924.92-3958.71] |
| case 25 | +0.128% | +0.067% | +0.064% | +0.051% | 7745.15M [7735.88-7765.79], 7755.06M [7741.43-7765.39] |

largest change against 36812b9: +0.128% (case 25, 36812b9 run 1)

The cases, as fr2-ab-highlight-cases.txt has them (cut at 160 characters):

- case 1: `SELECT sum(length(bitbm25.highlight_ansi(body, 80, query => 'apple'))) FROM hd`
- case 2: `SELECT sum(length(bitbm25.highlight_ansi(body, 0, query => 'apple'))) FROM hd`
- case 3: `SELECT sum(length(bitbm25.highlight(body, query => 'apple'))) FROM hd`
- case 4: `SELECT sum(length(bitbm25.highlight_ansi(body, 80, query => 'apple'))) FROM hdd`
- case 5: `SELECT sum(length(bitbm25.highlight(body))) FROM hb WHERE body ==> 'apple'`
- case 6: `SELECT sum(length(bitbm25.snippet(body, query => 'apple'))) FROM hd`
- case 7: `SELECT id, bitbm25.highlight(body) FROM hs WHERE body ==> 'apple OR w12' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10`
- case 8: `SELECT id, bitbm25.highlight(title), bitbm25.highlight(body) FROM hs WHERE title ==> 't3' AND body ==> 'apple' AND tag = 'k2' ORDER BY id`
- case 9: `SELECT id, bitbm25.highlight(body) FROM hs WHERE body ==> '"apple pie" OR (w5 NEAR/3 w9)' ORDER BY id`
- case 10: `SELECT id, bitbm25.highlight_info(body) FROM hs WHERE body ==> 'apple w7' ORDER BY id`
- case 11: `SELECT id, bitbm25.snippet(body) FROM hs WHERE body ==> 'apple' ORDER BY id LIMIT 500`
- case 12: `SELECT id, bitbm25.snippet(body) FROM hs WHERE body ==> 'w1*' ORDER BY id LIMIT 500`
- case 13: `SELECT id, bitbm25.snippets(body, max_num_chars => 60, "limit" => 3) FROM hs WHERE body ==> 'apple OR w7' ORDER BY id LIMIT 500`
- case 14: `SELECT id, bitbm25.snippet_positions(body) FROM hs WHERE body ==> 'apple OR w7' ORDER BY id LIMIT 500`
- case 15: `SELECT id, bitbm25.highlight(meta->>'body') FROM hj WHERE meta->>'body' ==> 'apple' ORDER BY id`
- case 16: `SELECT a.id, (SELECT bitbm25.highlight(d.body) FROM hb d WHERE d.body ==> a.q ORDER BY d.id LIMIT 1) FROM hq a ORDER BY a.id`
- case 17: `EXPLAIN (COSTS OFF) SELECT bitbm25.highlight(title), bitbm25.highlight(body), bitbm25.snippet(body), bitbm25.highlight_info(body) FROM hs WHERE title ==> 't3' A`
- case 18: `SELECT id, md5(bitbm25.highlight(body)) FROM hl WHERE body ==> 'a OR q' ORDER BY id`
- case 19: `SELECT id, md5(bitbm25.highlight(body)) FROM hl WHERE body ==> '"a b" OR (c NEAR/2 d)' ORDER BY id`
- case 20: `SELECT h.id, md5(bitbm25.highlight(h.body, query => q.q)) FROM hm h, hmq q ORDER BY h.id`
- case 21: `SELECT id, bitbm25.highlight(arr) FROM ha WHERE arr ==> 'apple' ORDER BY id`
- case 22: `SET max_parallel_maintenance_workers = 0; DROP INDEX hx_idx; CREATE INDEX hx_idx ON hx USING bitbm25 (body) WITH (positions = true); SELECT count(*) FROM hx WHE`
- case 23: `DROP TABLE IF EXISTS hi; CREATE TABLE hi (id int, body text) WITH (autovacuum_enabled = off); CREATE INDEX hi_idx ON hi USING bitbm25 (body); INSERT INTO hi SEL`
- case 24: `DROP TABLE IF EXISTS hf; CREATE TABLE hf (id int, body text) WITH (autovacuum_enabled = off); CREATE INDEX hf_idx ON hf USING bitbm25 (body) WITH (max_mutable_s`
- case 25: `DROP TABLE IF EXISTS hv; CREATE TABLE hv (id int, body text) WITH (autovacuum_enabled = off); CREATE INDEX hv_idx ON hv USING bitbm25 (body); INSERT INTO hv SEL`

Against 36812b9, two medians are above +0.1%: case 25 at +0.128% (run 1) and case 24 at +0.122% (run 2). Both cases run no highlight, and both are noise; see the rulings. Highlight cases 1 to 21 are never slower than 36812b9. Against 98eb1cb, the only highlight case above +0.1% is case 17, an EXPLAIN of 8.34M instructions: +0.595% in run 2, against -0.119% in run 1. Cases 18 and 19 are the dense documents: marks-only highlights no longer build tokens or mark terms (see the rulings).

#### Mixed workloads in Postgres, against 98eb1cb only (see the rulings; setup fr2-ab-mixed-setup.sql, cases fr2-ab-mixed-cases.txt)

logs: ab-fr2-mixed-98eb1cb-1-20261218-204804-uAHgzZ.log (head e95fd0c), ab-fr2-mixed-98eb1cb-2-20261219-012335-VWMfR2.log (head e95fd0c)

| Case | 98eb1cb run 1 | 98eb1cb run 2 | base, head (first column) |
|---|---|---|---|
| case 1 | -4.455% | -5.001% | 256.80M [256.53-257.34], 245.36M [245.23-245.86] |
| case 2 | +0.116% | -0.396% | 284.34M [284.24-285.87], 284.67M [284.54-284.95] |
| case 3 | -2.797% | -2.893% | 773.45M [773.32-774.16], 751.82M [751.44-752.36] |
| case 4 | -35.095% | -34.828% | 6.81M [6.70-7.05], 4.42M [4.35-4.56] |
| case 5 | -2.938% | -3.145% | 96.33M [96.27-96.91], 93.50M [93.38-93.70] |

largest change against 98eb1cb: +0.116% (case 2, 98eb1cb run 1)

- case 1: `SELECT id, bitbm25.highlight(meta->>'title') FROM jk WHERE meta->>'title' ==> 'apple' ORDER BY id`
- case 2: `SELECT id, bitbm25.snippet(meta->>'title', max_num_chars => 30) FROM jk WHERE meta->>'title' ==> 'apple' ORDER BY id`
- case 3: `SELECT id, bitbm25.highlight(meta->>'title'), bitbm25.highlight(meta->>'body') FROM jk WHERE meta->>'title' ==> 'apple' AND meta->>'body' ==> 'w5 OR pie' ORDER `
- case 4: `EXPLAIN (COSTS OFF) SELECT bitbm25.highlight(meta->>'title'), bitbm25.snippet(meta->>'title') FROM jk WHERE meta->>'title' ==> 'apple'`
- case 5: `SELECT a.q, (SELECT bitbm25.highlight(d.body) FROM hb d WHERE d.body ==> a.q AND d.body ==> 'apple' ORDER BY d.id LIMIT 1) FROM hq a GROUP BY a.q ORDER BY a.q`

Case 2 is +0.116% in run 1 and -0.396% in run 2. By the engine's own count it is about +0.11%; see the rulings. The other cases are faster in both runs.

#### The budget check: e95fd0c against a8f4bb2, finding 2's parent (the highlight cases above)

logs: ab-fr2-budget-a8f4bb2-1-20261218-195219-ffM6jb.log (head e95fd0c), ab-fr2-budget-a8f4bb2-2-20261218-201435-LT3AOk.log (head e95fd0c)

| Case | a8f4bb2 run 1 | a8f4bb2 run 2 | base, head (first column) |
|---|---|---|---|
| case 1 | -4.645% | -4.638% | 2042.10M [2041.88-2060.80], 1947.24M [1947.13-1956.57] |
| case 2 | -1.303% | -1.280% | 1756.71M [1756.37-1764.84], 1733.82M [1733.53-1743.74] |
| case 3 | -1.864% | -1.853% | 1771.32M [1771.09-1792.48], 1738.31M [1738.21-1755.00] |
| case 4 | -14.988% | -14.958% | 1169.23M [1169.04-1181.70], 993.98M [993.80-1007.89] |
| case 5 | -4.263% | -4.410% | 26.74M [26.72-27.14], 25.60M [25.58-26.03] |
| case 6 | -0.528% | -0.533% | 1778.89M [1778.83-1792.07], 1769.50M [1769.47-1779.99] |
| case 7 | -2.750% | -2.622% | 304.38M [304.33-309.14], 296.01M [295.96-299.98] |
| case 8 | -2.853% | -2.796% | 473.82M [473.81-479.82], 460.30M [460.10-466.06] |
| case 9 | -2.011% | -1.946% | 8661.08M [8660.46-8703.69], 8486.94M [8486.35-8543.01] |
| case 10 | -1.987% | -2.082% | 432.81M [432.61-433.77], 424.21M [424.01-426.53] |
| case 11 | -0.250% | -0.128% | 7315.42M [7314.53-7323.50], 7297.12M [7296.70-7305.61] |
| case 12 | -0.175% | -0.030% | 7134.36M [7133.01-7138.64], 7121.86M [7119.62-7129.18] |
| case 13 | -0.190% | -0.021% | 7590.01M [7589.55-7593.29], 7575.60M [7574.39-7580.76] |
| case 14 | -1.569% | -1.470% | 6672.25M [6672.08-6674.23], 6567.55M [6567.31-6571.01] |
| case 15 | -1.972% | -1.789% | 717.00M [716.96-717.57], 702.86M [702.77-704.05] |
| case 16 | -0.609% | -0.692% | 83.68M [83.65-83.80], 83.17M [83.14-83.46] |
| case 17 | -0.239% | -0.824% | 8.37M [8.37-8.39], 8.35M [8.32-8.70] |
| case 18 | -10.778% | -10.766% | 3517.98M [3517.17-3521.48], 3138.81M [3137.98-3140.19] |
| case 19 | -1.780% | -1.763% | 3416.77M [3415.84-3426.70], 3355.95M [3355.54-3358.29] |
| case 20 | -0.277% | -0.262% | 1699.18M [1699.07-1699.76], 1694.48M [1694.38-1695.16] |
| case 21 | -1.310% | -1.251% | 1064.46M [1064.42-1066.15], 1050.52M [1050.33-1051.48] |
| case 22 | -0.079% | +0.075% | 1563.74M [1562.54-1568.48], 1562.51M [1561.54-1566.67] |
| case 23 | +0.036% | -0.047% | 3833.86M [3829.26-3843.30], 3835.25M [3829.51-3854.54] |
| case 24 | +0.159% | -0.013% | 3935.57M [3925.55-3948.70], 3941.81M [3925.05-3949.92] |
| case 25 | +0.041% | -0.026% | 7755.78M [7753.77-7767.31], 7758.99M [7751.92-7847.80] |

largest change against a8f4bb2: +0.159% (case 24, a8f4bb2 run 1)

Highlight cases 1 to 21 are all cheaper than at a8f4bb2 in both runs. The largest median, +0.159%, is case 24, which runs no highlight (run 1; -0.013% in run 2).

#### Analysis and engine highlight (bench/analysis_ab/ab.sh; both sides with their vendored rust-stemmers)

logs: ab-fr2-analysis-36812b9-1-20261218-195217-WddeNw.log (head e95fd0c), ab-fr2-analysis-36812b9-2-20261219-012033-qiF6qL.log (head e95fd0c), ab-fr2-analysis-98eb1cb-1-20261218-205343-qMGrkF.log (head e95fd0c), ab-fr2-analysis-98eb1cb-2-20261219-013459-mrGrFs.log (head e95fd0c)

| Case | 36812b9 run 1 | 36812b9 run 2 | 98eb1cb run 1 | 98eb1cb run 2 | base, head (first column) |
|---|---|---|---|---|---|
| analyze:standard_stem=english:en | +0.000% | -0.012% | +0.000% | -0.012% | 2.6076G [2.6075-2.6079], 2.6076G [2.6076-2.6076] |
| analyze:standard_stem=greek:el | +0.001% | -0.015% | +0.022% | +0.026% | 8.7585G [8.7584-8.7587], 8.7586G [8.7585-8.7589] |
| analyze:standard:en | +0.000% | +0.000% | +0.026% | +0.026% | 0.3831G [0.3831-0.3831], 0.3831G [0.3831-0.3832] |
| highlight:standard_stem=english:tion_OR_"the_house":en | -6.214% | -6.272% | +0.054% | -0.103% | 4.1468G [4.1449-4.1482], 3.8891G [3.8865-3.8896] |
| analyze:standard:dense | +0.000% | +0.000% | +0.000% | +0.000% | 1.6069G [1.6069-1.6069], 1.6069G [1.6069-1.6070] |
| highlight:standard:a_OR_q:dense | -33.886% | -33.899% | +0.858% | +0.840% | 5.2644G [5.2634-5.2658], 3.4805G [3.4798-3.4813] |
| analyze:standard_stem=english:distinct | +0.000% | +0.000% | +0.000% | -0.009% | 2.1785G [2.1785-2.1785], 2.1785G [2.1785-2.1785] |
| highlight:standard_stem=english:@many:distinct | -3.954% | -3.950% | -0.177% | -0.180% | 5.9441G [5.9434-5.9447], 5.7091G [5.7090-5.7107] |
| analyze:ngram_ngram=2,4:en | +0.000% | -0.004% | +0.000% | +0.004% | 2.7561G [2.7561-2.7564], 2.7561G [2.7561-2.7561] |
| analyze:edge_ngram_ngram=1,5:en | +0.000% | +0.011% | +0.011% | +0.000% | 0.9034G [0.9034-0.9034], 0.9034G [0.9034-0.9036] |
| highlight:ngram_ngram=3,3:house:en | -16.418% | -16.412% | -0.628% | -0.685% | 13.1710G [13.1703-13.1731], 11.0086G [11.0080-11.0123] |
| highlight:ngram_ngram=1,2:a_b:dense | -44.710% | -44.791% | -1.885% | -1.886% | 16.7089G [16.7005-16.7156], 9.2384G [9.2377-9.2395] |

largest change against 36812b9: +0.011% (analyze:edge_ngram_ngram=1,5:en, 36812b9 run 2)

Against 36812b9, the largest change is +0.011%. Against 98eb1cb, the dense highlight is +0.858% and +0.840%: that is the early stop, and pg reaches it only through snippets (see the rulings). Everything else is at most +0.054%.

#### Engine build and merge (bench/engine_ab/ab.sh; phase instructions in billions)

logs: ab-fr2-engine-36812b9-1-20261218-201155-ZHCluV.log (head e95fd0c), ab-fr2-engine-36812b9-2-20261219-012454-gK3r73.log (head e95fd0c), ab-fr2-engine-98eb1cb-1-20261218-232004-pfoyqb.log (head e95fd0c), ab-fr2-engine-98eb1cb-2-20261219-014528-nYqsAV.log (head e95fd0c)

| Case | 36812b9 run 1 | 36812b9 run 2 | 98eb1cb run 1 | 98eb1cb run 2 | base, head (first column) |
|---|---|---|---|---|---|
| build_300000 | +0.003% | -0.005% | +0.016% | +0.004% | 49.9242 [49.8955-49.9948], 49.9258 [49.8864-49.9385] |
| merge_600000_8_1 | +0.034% | -0.035% | -0.044% | +0.027% | 14.0099 [13.9892-14.0608], 14.0146 [14.0026-14.0214] |
| merge_600000_8_4 | +0.023% | -0.033% | +0.077% | -0.116% | 14.0803 [14.0669-14.1052], 14.0836 [14.0728-14.1043] |

largest change against 36812b9: +0.034% (merge_600000_8_1, 36812b9 run 1)

The largest change is +0.034% against 36812b9 and +0.077% against 98eb1cb.

### Final checks, on the committed head e95fd0c with no tracked change (logs/final-fr2-head.txt); the newest tracked source file is 19:39:50, every log below is later

- Engine `cargo test`: 540 passed, 0 failed, 1 ignored, rc=0 (logs/final-fr2-engine-test.log). `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`: 46 passed, rc=0 (logs/final-fr2-merge-memory.log).
- CHECK18: the first run passed pgrx 904/904, but isolation's facet_stale failed (8 of 9), so TAP did not run (logs/final-fr2-check18.log; see the rulings). The rerun on the same head, with no tracked change: pgrx 904/904, isolation 9/9, TAP Files=37 Tests=1173 PASS, rc=0 (logs/final-fr2-check18-rerun.log).
- CHECK17 (BITBM25_PREV_INSTALL unset): pgrx 902/902, isolation 9/9, TAP Files=37 Tests=1173 PASS, rc=0 (logs/final-fr2-check17.log). In both versions the Lead comparison tests skip without LEAD_PORT, as before.
- Warnings: every count equals the baseline (logs/final-fr2-warnings.log): engine 0 in all six; pg 11, 10, 11, 21, 11, 11, 11, and 11 with --tests (each check's output in logs/warnings-fr2/).
- The commit after e95fd0c (this ledger's) changes only this directory, which no check reads; see the rulings.

## Fix round 3

Brief: fr3-brief.md (Codex re-check /Volumes/ExternalData/esd-logs/fixes-recheck2.md: Important 1, Minors 2 to 4, and its performance finding), from 499142a. Logs in logs/, named `fr3-*`. Commits, in order: 1ff4d3e (RED, Important 1), bddb33f (Minor 4), 307f10e (Important 1), d85f110 (performance: the stop), e77c67d (Minor 2), 4bad9a6 (performance: the mark terms' charges), 73cf32f (the size the docs give), b369bd9 (Minor 3), daebcec (Minor 2's cost), and this ledger's.

### Fixed

- Fixed: Important 1, documents the base served are served again under the default limit. Test `highlight_serves_documents_of_a_few_megabytes` (pg) runs highlight, highlight_ansi, highlight_info, snippet and a bound highlight on a 3,500,224-byte English document at the default 1GB, and the same five at 64MB, where each must be refused with 53400 naming the setting. RED at 1ff4d3e (e95fd0c's behavior): fr3-i1-red.log, all five calls `ERROR 53400 ... (1048576 kB)`. Fix 307f10e: the worst-case bound stays the fast path. A value whose bound passes the budget is held to the budget as it is read instead: its most is the largest token count whose bound fits, over the proven distinct terms' bytes and the analyzer's worst-case buffers. Placement refuses the token past it as over the budget, so the heap never passes the budget. After placement the rest is held to the bound of the tokens placed, and the budget left past that goes to the marks. GREEN: fr3-i1-green-pg18.log (functions_tests, 139 passed), fr3-i1-green-engine.log (memory, release, 9 passed), fr3-i1-green-memory-debug.log, fr3-i1-green-lib.log, fr3-i1-green-merge-memory.log. `highlight_heap_within_its_bound` now runs every case at budgets of bound - 1 and bound / 8. Admitted: peak <= heap <= budget, with marks and tokens equal to the call without a limit. Refused: QuotaExceeded with nothing held and peak <= budget. A budget of 1 byte refuses with peak 0. The largest document the default admits (fr3-i1-maxdoc.log, Postgres's output costs): 11.1 MB of English in a snippet, 15.1 MB in a highlight. 73cf32f puts those sizes in the error page.
- Fixed: the performance finding, in two commits.
  - d85f110, the stop. A refusal during placement can come from the budget only where the budget set the most (`Most::held`). Placement checks for a stop only there. Where the most was proved, it runs `place_each::<false>`: the first refusal still lets go of what was placed and is the error returned, and every later token is refused at once with nothing stored, its refusal (`Refused`) built without allocating. `highlight_refusal_stops_the_analysis` is pinned to a value held to its budget (bound - 1). `highlight_refusal_keeps_the_first_error` runs both regimes: proved, the analysis runs on past the refusal to a position overflow and still returns the refusal; held, it stops. RED (analysis A/B at 307f10e against 98eb1cb, ab-fr3-i2-red-98eb1cb-*.log): dense highlight `a OR q` +0.901%, one marking nothing (`zz`) +0.759%. GREEN (d85f110, ab-fr3-i2-green-98eb1cb-*.log): +0.179% and +0.001%.
  - 4bad9a6, the mark terms' charges. The rest of the dense highlight's +0.18% was finding 2's two charges for each term copied into a mark (its string, then its bytes, each a saturating sum checked against the budget): a variant without them measured -0.221% (ab-fr3-i2-v1-nofinishcharges-*.log, measurement only, never committed). Each copy is a held token's term, once a mark, so when every held token at the row's longest term's charge fits what the budget leaves, no copy can pass it. The copies are then charged once, after, at their exact total (`terms_charge`, the sum of each term's charge, saturating alike). Otherwise each is charged before it is copied, as before. The variant measured -0.149% (ab-fr3-i2-v3-onecharge-*.log). Test `mark_terms_charged_exactly`: a budget of exactly the heap counted without a limit admits the snippet with that heap, and a byte less refuses it (fr3-perf-v3-test.log). It fails with the one charge at the bound (fr3-perf-v3-mut-over.log) and with the strings left out (fr3-perf-v3-mut-under.log). GREEN: fr3-perf-v3-lib.log, fr3-perf-v3-merge-memory.log, fr3-perf-v3-memory.log, fr3-perf-v3-pg18.log (highlight tests, 24 passed).
- Fixed: Minor 2, e77c67d. A one-element value under 1 KiB has a remembered bound for its byte length, so it misses once a length. Other values share the 64 slots. Evidence (fr3-m2-misses.log, fr3-tools/titles-main.rs, with a miss counter added for that run only): a bound snippet of 1,600 titles of 9 to 205 bytes (178 lengths) missed 12,160 times in 20 passes (608 a pass, 38%) at d85f110's slots, and 0 with the table (178 in the warm-up, one a length). The 8-word titles missed 0 in both. Exactness is `field_highlighter_remembers_exact_bounds` (fr3-m2-green-lib.log). daebcec builds the table only when a short value first displaces another's. e77c67d built it with every FieldHighlighter, and Postgres case 16 (50 correlated subqueries, each re-preparing its call site for one short value) went from below 98eb1cb in round 2 to +0.101% (the first pass on b369bd9, ab-fr3-firstpass-b369bd9-highlight-98eb1cb-*.log). Built lazily, case 16 is 0.756% faster (ab-fr3-attr-w12-vs-head-*.log: a variant that also left out a held value's stop, which case 16 never reaches). The varied titles still miss once a length: 18 misses before the table, 178 in it, then none in 20 passes (fr3-m2b-misses.log; tests fr3-m2b-lib.log).
- Fixed: Minor 3, b369bd9. Cases 1 to 6 of fr3-ab-highlight-cases.txt return `md5(string_agg(h, E'\n' ORDER BY id))` beside each sum. RED: round 2's case 1 and case 2 (ANSI at width 80 and 0) gave one result, `b2:afff6cfa...`, on both sides (ab-fr2-highlight-98eb1cb-2-20261219-011443-buEt4y.log lines 5 to 7). GREEN: on the head, case 1 returns `b2:b5353390...` and case 2 `b2:4c792262...` on both sides (ab-fr3-highlight-98eb1cb-1-20261219-102114-shDtWW.log).
- Fixed: Minor 4, bddb33f. The fake cargo's FAKE_ROUND_COUNTER gives each side a stand-in result keyed on round parity, equal on both sides, and results.sh requires the run to fail with `results DIFFER (round 2: a and its round 1; round 2: b and its round 1)`. GREEN: fr3-m4-green.log (PASS). RED: fr3-m4-red.log, with analysis_ab/ab.sh's line 226 (the check against a side's own first round) deleted, results.sh fails on that case alone.

### Rulings

- fixes-fr3: Correction of round 2's ruling on the limit's default: it cited `to_tsvector`'s limit as a precedent for refusing documents by size. That limit (1 MB of tsvector) counts the distinct lexemes' bytes and positions (`make_tsvector` checks their total), not the document's bytes, so a large document of few distinct words passes it. It was no precedent. The default stays 1GB (Postgres's largest single allocation). Since 307f10e it limits what a call holds. It no longer limits the worst case of the document's bytes.
- fixes-fr3: Ruling the owner must accept: Important 1 is fixed by a different design from the brief's. The brief proposed counting a value past the worst-case bound with an allocation-free pass, then recomputing the bound from the count. That runs the analysis, most of a highlight's cost, twice on every such value, where the base runs it once. 307f10e holds the value to the budget in one pass instead. Both of the brief's conditions hold. Every value whose real size passes the limit is still refused: its tokens past the most are refused as they come, and its marks are charged against what is left. A value admitted before (worst-case bound within the budget) takes the same path as before, with no stop and nothing more. Against the counting design, the held most is computed with the proven worst case of distinct terms' bytes and analyzer buffers, not the counted ones, so it admits a little less. On English at the default the snippet's limit is the same (11.1 MB, where its marks' charges bind first). The highlight's is 15.1 MB, where the count would reach about 17 MB (1 GiB at the 63 bytes a byte it counted, fr3-i1-maxdoc.log).
- fixes-fr3: A value held to its budget keeps the per-token stop, as the brief's item 2 says: there a refusal is the budget's, and the analysis must not run on past it. Such a value's placement pays about 8 instructions a token, the stop's cost in round 2. Only values whose worst-case bound passes the budget take this path, and the base refused none of them because it had no budget. The 3.3 MB A/B document takes it (cases 30 and 31).
- fixes-fr3: The DETAIL of a refusal past the worst-case bound still gives that bound, and now says the call was held to the limit as it read the document and its tokens or marks needed more. The bound is no longer the point where a call is refused, and the DETAIL says so.
- fixes-fr3: Minor 2's table is 1,024 remembered bounds of 112 bytes, 112 KiB a call site, held for the query. It is built only once two short values collide in the shared slots, so a call site that sees one value, or values that don't collide, never builds it.
- fixes-fr3: `highlight_heap_within_its_bound` requires a refused call to hold nothing more than before it (live <= 0), no longer exactly 0. The analyzer lends each thread a few buffers, and a refusal can hand them back smaller than they were lent, so live comes out a few bytes under 0 (-11 and -10 in the first run). That is memory handed back, not held.
- fixes-fr3: engine_ab was not run: this round changes no build, merge or scoring code (`git diff 499142a` outside the workspace: src/heap_bound.rs, src/highlight.rs, their tests, pg's highlight functions, docs and the A/B harness test).
- fixes-fr3: Reading the 0.1% bar. Two engine builds whose code differs only outside a case's path measure that case up to 0.12% apart: the dense highlight that marks nothing (`zz`) runs no mark code, yet the no-charge variant measured it -0.119% and the one-charge variant -0.101% against 98eb1cb, where d85f110 measured +0.001%. That is code placement and inlining between builds, deterministic for a build. The A/B tables below compare whole builds, so a case within about 0.1% of the bar is read with this in mind.
- fixes-fr3: Ruling the owner must accept: Postgres case 31, a snippet of the 3.3 MB English document, is +0.418% against 98eb1cb. That is the stop of a value held to its budget. The document's worst-case snippet bound (1,711,368,894 bytes, fr3-i1-maxdoc.log) passes the default limit (1 GiB), so it is held and its placement checks for a stop each token. A variant without that stop measured case 31 -0.454% and case 30 -0.423% against the head (ab-fr3-attr-w12-vs-head-*.log, measurement only). Over its 610,772 tokens that is 17.7 instructions a token in the snippet and 15.9 in the highlight. Without the stop case 31 would be about 0.04% under 98eb1cb. The brief's item 2 keeps the stop where the bound comes from the budget, and round 2's finding 2 requires a refused analysis to stop. Dropping it would let a refused document of any size run its analysis to the end. Its memory stays bounded either way, and the CPU spent is what 98eb1cb spends serving that document. The case shows the cost on English text, about twice the 8 instructions a token round 2 measured on one-letter tokens. Round 2 refused this document outright and 98eb1cb served it with no bound. The highlight of the same document (case 30) is -3.4%, since round 2's savings outweigh the stop there. The choice can be undone: removing the stop for held values is the variant's one-line change to `place`.
- fixes-fr3: Postgres case 17 is +1.078% against 98eb1cb in the table (-1.637% in the first pass on b369bd9). It is an EXPLAIN that plans four bound calls and runs none, 8.3M to 8.7M instructions. Both sides' counts fall in two clusters, about 8.31-8.45M and 8.6-8.73M, in either order of the rounds. This round changed no planner code. It is noise, as round 2 ruled for the same case.

### A/Bs (head daebcec; both sides built fresh by the round's harnesses, alternating order, 6 rounds; instructions, median [min-max])

Each table shows the head's change against each base, its percentages recomputed from the medians (fr3-tools/abtable.py), and the medians of its first column. Every run's results are equal in every round, between the sides and against each side's first round. engine_ab was not run (see the rulings). Drivers: fr3-tools/ab-pg.sh, ab-mixed.sh, ab-ana.sh (run-all order: Postgres highlight against 98eb1cb, then 36812b9; mixed against 98eb1cb; analysis against 98eb1cb, then 36812b9). A first pass on b369bd9 is kept as ab-fr3-firstpass-b369bd9-highlight-98eb1cb-*.log. It found case 16 (+0.101%, fixed by daebcec) and case 31.

#### Highlight generation in Postgres (bench/pg_ab/ab.sh, release packages; setup fr3-ab-highlight-setup.sql, cases fr3-ab-highlight-cases.txt)

logs: ab-fr3-highlight-98eb1cb-1-20261219-102114-shDtWW.log (head daebcec), ab-fr3-highlight-36812b9-1-20261219-102807-NdEN6m.log (head daebcec)

| Case | 98eb1cb run 1 | 36812b9 run 1 | base, head (first column) |
|---|---|---|---|
| case 1 | -1.844% | -2.483% | 2078.72M [2078.55-2079.34], 2040.39M [2039.99-2041.19] |
| case 2 | -1.377% | -2.102% | 1851.75M [1851.38-1853.02], 1826.26M [1825.99-1827.07] |
| case 3 | -1.892% | -1.879% | 1865.09M [1864.70-1865.75], 1829.80M [1829.61-1830.25] |
| case 4 | -12.097% | -26.036% | 1230.80M [1230.41-1231.78], 1081.91M [1081.74-1083.04] |
| case 5 | -4.174% | -6.740% | 28.99M [28.96-29.27], 27.78M [27.76-28.03] |
| case 6 | -0.593% | -1.328% | 1792.12M [1791.95-1793.28], 1781.50M [1781.38-1781.67] |
| case 7 | -2.830% | -4.851% | 304.55M [304.38-305.23], 295.93M [295.86-296.03] |
| case 8 | -3.183% | -3.450% | 474.36M [474.23-475.03], 459.26M [459.16-459.72] |
| case 9 | -2.061% | -4.254% | 8656.45M [8655.82-8658.39], 8478.04M [8477.11-8479.98] |
| case 10 | -1.931% | -3.401% | 432.45M [432.42-432.68], 424.10M [424.05-424.24] |
| case 11 | -0.218% | -4.923% | 7324.74M [7324.49-7325.17], 7308.79M [7308.36-7309.31] |
| case 12 | -0.228% | -6.463% | 7141.04M [7140.82-7145.20], 7124.74M [7124.39-7127.10] |
| case 13 | -0.218% | -4.139% | 7597.97M [7597.68-7600.34], 7581.44M [7581.03-7584.47] |
| case 14 | -1.746% | -3.997% | 6681.61M [6681.42-6682.26], 6564.95M [6564.80-6565.30] |
| case 15 | -1.957% | -3.971% | 716.97M [716.88-717.27], 702.94M [702.79-703.63] |
| case 16 | -0.645% | -2.762% | 83.78M [83.67-83.92], 83.24M [83.10-83.43] |
| case 17 | +1.078% | -1.651% | 8.35M [8.31-8.66], 8.44M [8.36-8.73] |
| case 18 | -11.424% | -38.927% | 3514.58M [3513.63-3515.25], 3113.06M [3112.71-3113.72] |
| case 19 | -2.550% | -34.711% | 3416.38M [3415.72-3416.91], 3329.25M [3328.59-3330.45] |
| case 20 | -0.325% | -2.285% | 1698.94M [1698.88-1700.27], 1693.41M [1693.25-1694.52] |
| case 21 | -1.399% | -3.247% | 1064.10M [1064.05-1064.69], 1049.21M [1049.06-1049.46] |
| case 22 | -0.062% | -0.035% | 1563.13M [1560.91-1576.28], 1562.16M [1560.45-1575.99] |
| case 23 | +0.054% | +0.015% | 3832.31M [3828.91-3857.73], 3834.37M [3828.74-3857.04] |
| case 24 | -0.073% | -0.090% | 3933.16M [3925.01-3940.41], 3930.28M [3926.00-3940.18] |
| case 25 | +0.042% | -0.033% | 7749.59M [7738.05-7764.52], 7752.81M [7739.61-7764.92] |
| case 26 | -0.178% | -34.947% | 3051.31M [3051.24-3052.54], 3045.89M [3045.14-3047.86] |
| case 27 | -0.201% | -34.934% | 3051.11M [3049.88-3052.81], 3044.97M [3044.38-3046.31] |
| case 28 | +0.071% | -2.317% | 462.67M [462.65-463.38], 463.00M [462.97-463.39] |
| case 29 | -2.862% | -4.256% | 432.92M [432.69-433.44], 420.53M [420.39-420.79] |
| case 30 | -3.426% | -33.341% | 2380.68M [2374.44-2382.53], 2299.12M [2292.16-2303.51] |
| case 31 | +0.418% | -30.928% | 2369.10M [2365.73-2375.93], 2379.00M [2373.11-2382.50] |

largest change against 98eb1cb: +1.078% (case 17, 98eb1cb run 1)

Against 36812b9 the largest change is +0.015% (case 23). Against 98eb1cb two cases are above +0.1%: case 31 at +0.418%, the stop of a held value, and case 17 at +1.078%, an EXPLAIN that runs no highlight. Both are in the rulings. What the round's cases measure:
- Cases 1 to 6 now digest their output (Minor 3). The digest changes their queries, so their counts are not comparable to round 2's.
- Case 16 (50 re-prepared call sites) is -0.646%. It was +0.101% in the first pass, before daebcec, and -0.275% and -0.597% in round 2.
- Cases 26 and 27, the long few-mark snippet (20 documents of 50,000 one-letter tokens, a mark in 1,000; not bound and bound), are -0.178% and -0.201%. Their placement runs without the stop (d85f110) and their mark terms are charged once (4bad9a6).
- Cases 28 and 29, short titles of 2 to 41 words, are +0.071% (bound snippet) and -2.861% (bound highlight). The snippet measures within the bar. The varied titles miss once a length (Minor 2), and the rest of the snippet's path is round 2's.
- Cases 30 and 31, the 3.3 MB English document (highlight and snippet), are each held to the default limit, since their worst-case bounds (1.22 GB and 1.71 GB) pass it. e95fd0c refused both. The highlight is -3.426% and the snippet +0.418%.

#### Mixed workloads in Postgres (setup fr3-ab-mixed-setup.sql, cases fr3-ab-mixed-cases.txt; against 98eb1cb only, as in round 2: 36812b9 crashes on keyword keys)

logs: ab-fr3-mixed-98eb1cb-1-20261219-105109-kgCunD.log (head daebcec)

| Case | 98eb1cb run 1 | base, head (first column) |
|---|---|---|
| case 1 | -5.113% | 258.38M [258.19-259.15], 245.17M [245.06-245.73] |
| case 2 | -0.252% | 285.41M [285.33-285.74], 284.69M [284.50-285.16] |
| case 3 | -3.050% | 774.65M [774.37-775.18], 751.02M [750.59-751.29] |
| case 4 | -35.127% | 7.06M [6.72-7.15], 4.58M [4.37-4.79] |
| case 5 | -3.164% | 96.41M [96.29-96.89], 93.36M [93.13-93.72] |
| case 6 | -0.294% | 489.16M [488.83-490.82], 487.72M [487.63-488.41] |
| case 7 | -2.973% | 455.77M [455.56-456.18], 442.22M [441.84-442.63] |

largest change against 98eb1cb: -0.252% (case 2, 98eb1cb run 1)

Cases 6 and 7 are the varied-length titles in jsonb (Minor 2's A/B case): the bound snippet -0.294%, the bound highlight -2.973%.

#### Analysis and engine highlight (bench/analysis_ab/ab.sh; the default cases and a dense highlight that marks nothing)

logs: ab-fr3-analysis-98eb1cb-1-20261219-105918-RuTd90.log (head daebcec), ab-fr3-analysis-36812b9-1-20261219-112742-rOmNL1.log (head daebcec)

| Case | 98eb1cb run 1 | 36812b9 run 1 | base, head (first column) |
|---|---|---|---|
| analyze:standard_stem=english:en | +0.004% | -0.004% | 2.6081G [2.6075-2.6129], 2.6082G [2.6076-2.6103] |
| analyze:standard_stem=greek:el | +0.098% | +0.001% | 8.7580G [8.7552-8.7724], 8.7666G [8.7599-8.7822] |
| analyze:standard:en | -0.052% | +0.000% | 0.3833G [0.3831-0.3838], 0.3831G [0.3831-0.3834] |
| highlight:standard_stem=english:tion_OR_"the_house":en | -0.110% | -6.349% | 3.8924G [3.8890-3.8968], 3.8881G [3.8860-3.8935] |
| analyze:standard:dense | +0.000% | +0.000% | 1.6070G [1.6069-1.6094], 1.6070G [1.6069-1.6087] |
| highlight:standard:a_OR_q:dense | -0.130% | -34.552% | 3.4527G [3.4499-3.4639], 3.4482G [3.4452-3.4610] |
| analyze:standard_stem=english:distinct | -0.046% | +0.000% | 2.1806G [2.1786-2.1905], 2.1796G [2.1785-2.1809] |
| highlight:standard_stem=english:@many:distinct | -0.234% | -3.989% | 5.7228G [5.7208-5.7299], 5.7094G [5.7079-5.7278] |
| analyze:ngram_ngram=2,4:en | +0.007% | +0.000% | 2.7562G [2.7561-2.7563], 2.7564G [2.7561-2.7607] |
| analyze:edge_ngram_ngram=1,5:en | +0.011% | +0.011% | 0.9036G [0.9034-0.9040], 0.9037G [0.9034-0.9039] |
| highlight:ngram_ngram=3,3:house:en | -1.363% | -16.986% | 11.0922G [11.0852-11.1133], 10.9410G [10.9387-10.9525] |
| highlight:ngram_ngram=1,2:a_b:dense | -4.527% | -46.038% | 9.4484G [9.4392-9.4642], 9.0207G [9.0176-9.0287] |
| highlight:standard:zz:dense | -0.101% | -40.665% | 2.8649G [2.8644-2.8670], 2.8620G [2.8608-2.8664] |

largest change against 98eb1cb: +0.098% (analyze:standard_stem=greek:el, 98eb1cb run 1)

Against 36812b9 the largest change is +0.011%. Against 98eb1cb every case is within the bar. The largest, Greek stemming at +0.098%, runs no code this round changed (`git diff 499142a` touches nothing under src/analysis, src/analyzer.rs or src/analyzed.rs). Its rounds spread 0.2% on each side (base 8.7552G to 8.7724G, head 8.7599G to 8.7822G), where round 2's spread under 0.01%. This run shared the machine with CHECK18. The dense highlight is -0.130% (+0.858% at e95fd0c) and the one marking nothing -0.101%. Both moved in d85f110 and 4bad9a6 (see Fixed).

### Final checks, on the committed head daebcec with no tracked change (logs/fr3-close-head.txt); the newest tracked source file is 04:28:51, every log below is later

- Engine `cargo test`: 541 passed, 0 failed, 1 ignored, rc=0 (logs/fr3-close-engine-test.log): round 2's 540 and `mark_terms_charged_exactly`. `cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1`: 46 passed, rc=0 (logs/fr3-close-merge-memory.log).
- CHECK18 (BITBM25_PREV_INSTALL as round 2): pgrx 905/905, isolation 9/9, TAP Files=37 Tests=1173 PASS, rc=0 (logs/fr3-close-check18.log). pgrx has round 2's 904 tests and `highlight_serves_documents_of_a_few_megabytes`.
- CHECK17 (BITBM25_PREV_INSTALL unset): pgrx 903/903, isolation 9/9, TAP Files=37 Tests=1173 PASS, rc=0 (logs/fr3-close-check17.log).
- Warnings: every count equals the baseline (logs/fr3-close-warnings.log): engine 0 in all six; pg 11, 10, 11, 21, 11, 11, 11, and 11 with --tests (each check's output in logs/warnings-fr3/).
- The checks ran in two parts (fr3-tools/checks.sh, PART=engine then PART=pg), both on daebcec with no tracked change. The commit after daebcec (this ledger's) changes only this directory, which no check reads.

## Fix round 4

Brief: fr4-brief.md (independent review /Volumes/ExternalData/esd-logs/fixes-review3.md: NOT ALIGNED, Important 1, Minors 2 and 3, a test gap, and case 17's reason), from ba57177. Logs in logs/, named `fr4-*` and `ab-fr4-*`. Tools in fr4-tools/. Commits, in order: 210fdc3 (Important 1), f00c89d (RED, Minor 3), c9fdbc8 (Minor 3), a50ca21 (Minor 2), e36984f (the test gap), 3261b26 and b5360be (Minor 3 again), and this ledger's.

### Fixed

- Fixed: Important 1, 210fdc3. A value held to its budget stops at its refusal by unwinding from it, with no per-token test.
  - The brief's two prototypes were measured against 98eb1cb as variants (stash commits, never on the branch). (B) a1e4f55 returns the callback's ControlFlow through emit, put and push in a register. (A) 9e656b9 runs a held value's placement under `catch_unwind` and unwinds from the refusal with `resume_unwind(Box::new(HeldStop))`.
  - The rule picks (B) only if every case is within +0.1% of 98eb1cb. (B) failed it: case 31 +0.439%, dense `zz` +0.135%. The pick is (A). See the table and the rulings.
  - 210fdc3 is (A) as the brief specifies it. `place` runs a held value's placement under `catch_unwind(AssertUnwindSafe(..))`. On the first refusal, the callback records the refusal, lets go of the tokens and terms placed, and resumes the unwind with the zero-sized `HeldStop`: no allocation, and `resume_unwind` skips the panic hook. `place` returns the refusal for that payload and resumes any other panic as it came.
  - The STOP parameter is gone from Chain, try_for_each_token (deleted), try_place_each and place_each, and so is the stop test in Long::Split. Every tokenizer file and Chain are back to 98eb1cb's exact text (`git diff 98eb1cb 210fdc3 -- src/analysis` is empty). The proved path calls the same `place_each` with no unwind around it, as d85f110 left it.
  - Unwinding is sound here. Every profile of both crates sets `panic = "unwind"` (Cargo.toml and pg/Cargo.toml, dev and release). No `extern "C"` frame sits between a tokenizer's callback and `place`: Lindera, Jieba, ICU, regex and the n-gram tokenizers call it from Rust loops, and zstd-sys appears only behind include-flate's dictionary load. Chain's Drop restores the thread's buffers, so an unwind leaves them as a return does.
  - Tests:
    - `highlight_refusal_stops_the_analysis` still passes (fr4-i1-merge-memory-highlight.log).
    - New, `highlight_held_placement_passes_a_panic_on`: an oracle hook (`panic_in_placement`, oracle feature only) panics at a held placement's tenth token. The caller must get that panic, payload intact. Unhooked, the same call is admitted. Passes (same log). With `Err(_) => Ok(())` in `place` (every panic taken for a refusal), it fails with "the panic came back as Ok(1)" (fr4-i1-mut-every-panic-a-refusal.log).
    - `highlight_refusal_keeps_the_first_error`'s comment now claims only what it asserts: the refusal is returned, not the later overflow, in both regimes. The stop is `highlight_refusal_stops_the_analysis`'s.
  - The subtraction also fixes a base problem: `cargo check --features jieba --tests` failed at ba57177 (src/analyzer.rs:1201 and 1203: the jieba tests' closures returned () where try_for_each_token wanted ControlFlow). At 210fdc3, `cargo check --features jieba,lindera-zh,icu,oracle,fail_reservation,negative_control --tests` is clean, with no warnings.
- Fixed: Minor 3, f00c89d, c9fdbc8, 3261b26 and b5360be. The token past a held most numbers its term before it is refused, and the bound now charges that. A held most of k tokens is admitted only if a most of k + 1 fits, and its bound is that of k + 1 (`heap_bound::bound`). The brief's literal form, testing first, was built and measured, then replaced. See the ruling.
  - f00c89d added `highlight_token_past_its_most_stores_nothing` (tests/memory.rs, counting allocator). 7,168 distinct terms fill a term table of 8,192 slots. The value is held to exactly that many tokens by the least budget a byte under the one that admits a token more. A value whose next token is a new term must peak no higher than one whose next token repeats a term. RED at 210fdc3 (fr4-m3-red-210fdc3.log): "refused at token 7169: a new term peaked at 886816 bytes, a repeated one at 589854". The 296,962 bytes are the table doubled (8,192 to 16,384 slots) and the term's copy. (The second test in that run failed only on the lock the first poisoned.)
  - c9fdbc8 is the brief's form. `add` tests a full token vector against `most.tokens` before the term lookup, so the token past the most stores nothing. GREEN (fr4-m3-green.log). It cost every placed token. The final A/B of e36984f put every Postgres highlight case 0.2% to 0.9% above 98eb1cb (ab-fr4-highlight-98eb1cb-e36984f-*.log, the run stopped there). The bisect from 210fdc3 to e36984f over round 3's cases 11, 26, 27, 30 and 31 measured +0.615%, +0.821%, +0.786%, +0.548% and +0.639% (ab-fr4-bisect-i2-*.log). Docs and tests change nothing a case runs, so the cost is c9fdbc8's.
  - Every other place for the test in `add` was counted on the engine's dense highlights against 98eb1cb (fr4-disasm-count1-4.log, binaries built by fr4-tools/disasm-build.sh and counted by disasm-count.sh, stash commits, measurement only). The test first in the new-term arm (I2b ac400c6) cost +0.27% on `zz` and +0.02% to +0.19% in Postgres (ab-fr4-bisect-i2b-*.log). Placed after the term-bytes test (I2f a09a486), or inside the table's growth (I2d 6773783), it cost +0.29% to +0.31%. A cold out-of-line new-term arm (I2c 8776061) cost +0.73% on `en`. The test never runs on a dense value, and it still costs about 0.15% wherever it reads the token vector or the most in the new-term arm, through the registers it keeps live across the arm.
  - 3261b26 put `add` back to 210fdc3's and charged the held most's term table for one term more in `cost()`. That branch ran in `cost()` for every value placed, about 0.1% on dense (fr4-disasm-count5.log and -count7.log: `zz` +0.237% and +0.247%, against 210fdc3's +0.153% and +0.129% in the same runs). Keeping `placed()` as it was (R2 c827c3b) or writing the charge without a branch (V3 e56cd53) counted the same (count6, count7).
  - b5360be moves the charge to `bound()`, which picks a held most once per value read. `cost()` and `placed()` are 210fdc3's again. Its code alone (V2 3225a21) counted against 98eb1cb (fr4-disasm-count7.log): `zz` +0.113% and `a OR q` +0.048%, with 210fdc3 at +0.129% and +0.074% in the same runs. Correction to its commit message: the extra token's place in the vector is 64 bytes, not 48 (`Placed` is 32 bytes, charged twice), plus that token's share of the later phases. The charge stays on the safe side either way.
  - Tests:
    - New unit test `held_bound_covers_the_token_past_its_most` (src/heap_bound.rs). It pins hashbrown's step (7,168 terms fill the table, and one more moves it to 14,336). It finds the least budget held to 7,168 tokens and requires that budget's bound to cover placing 7,169. With `bound()` as it was at 210fdc3 it fails (fr4-m3c-unit-mut-head-bound.log): "a most of 7,168 tokens bounded at 386641960 bytes; placing 7,169 takes up to 386949224". It passes at b5360be (fr4-m3c-unit.log).
    - The f00c89d test is now `highlight_token_past_its_most_within_budget`. A new term and a repeated one must each peak within the budget at the refusal. All 11 memory tests pass (fr4-m3c-memory.log).
  - maxdoc rerun at b5360be (fr4-m2-maxdoc-b5360be.log): the same figures to the byte, so the docs stand.
- Fixed: Minor 2, a50ca21. fr4-tools/maxdoc-main.rs (crate fr4-tools/maxdoc-Cargo.toml, serde_json pinned to pg's 1.0.154) finds the largest English document the default 1GB admits. It measures each of pg's functions with its own downstream costs, copied from pg/src/functions.rs `cost::tags`, `ansi`, `info` and `snippet`. The analyzer is pg's default field (`standard case=fold accents=fold maxtoken=256`), the document is the pgrx test's 383-byte paragraph repeated, and the queries are `river` (2 of the paragraph's 67 tokens marked) and `the OR river OR bridge` (16 of 67). Results (fr4-m2-maxdoc.log):

  | Function | `river` | `the OR river OR bridge` |
  |---|---|---|
  | highlight | 15.1 MB (63 B/byte counted) | 15.1 MB |
  | highlight_ansi(body, 0) | 15.1 MB (49 B/byte) | 15.1 MB |
  | highlight_ansi(body, 80) | 9.0 MB (119 B/byte) | 9.0 MB |
  | highlight_info | 8.2 MB (131 B/byte) | 8.0 MB (135 B/byte) |
  | snippet | 11.1 MB (97 B/byte) | 8.2 MB (130 B/byte) |

  highlight and unwrapped highlight_ansi stop at the held most's tokens, before the limit (63 and 49 B/byte of 1 GiB), so their marks never bind. The others stop at the limit itself. The error page now lists every function's size with this premise (default field analyzer, the two query densities). The highlight page and the README give the sizes for their own functions.
- Fixed: the test gap, e36984f. Test `snippet_refused_while_copying_terms_within_budget`: a phrase of 100 words of 2,000 bytes, over a value of 300 such words, copies 40,682,400 bytes of mark terms (over 40 times the value). Held to a budget that leaves room for half of their charge, the snippet must be refused with a heap peak within that budget.
  - Passes at c9fdbc8 (fr4-t4-test-c9fdbc8.log) and at b5360be (fr4-m3c-memory.log).
  - With `all_terms_fit` always true it fails: "refused copying the terms past a budget of 32309136 after a peak of 41230744" (fr4-t4-mut-always-fits-c9fdbc8.log).
  - Smaller designs (200-byte terms with 40 words, 2,000-byte terms over 500 words with 40) passed under the mutation (fr4-t4-*.log at ba57177). The bound's slack past the heap a snippet uses is about 19 bytes a value byte and does not grow with the phrase, so the copies must pass it before the mutation can show. That takes a phrase of at least 80 words here.

### Rulings

- fixes-fr4: Important 1, the pick is (A), by the brief's rule. Against 98eb1cb (ab-fr4-highlight-98eb1cb-varB-*.log, -varA-*.log, ab-fr4-stop-varB-*.log, -varA-*.log):

  | Variant | case 30 | case 31 | dense `a OR q` | dense `zz` |
  |---|---|---|---|---|
  | (B) a1e4f55, the flow in a register | -3.512% | +0.439% | +0.089% | +0.135% |
  | (A) 9e656b9, unwind from the refusal | -3.961% | -0.159% | +0.081% | +0.138% |
  | ba57177 (round 3's head, measured again) | -3.426% (round 3) | +0.418% (round 3) | -0.133% | -0.105% |

  - (B)'s case 31 is round 3's (+0.418%) within noise. So the cost was never where the stop's flag lived, a field reloaded each token or a value returned in a register. The cost is the test and branch in every tokenizer's loop, and the loop's second compiled copy.
  - (A)'s case 31 has no test per token: its held placement runs the proved loop. Its head counted 2366.56M against round 3's 2379.00M, 12.4M instructions fewer over the document's 610,772 tokens, 20 a token. That matches round 3's measurement of the stop alone (17.7 a token, ab-fr3-attr-w12-vs-head-*.log) and the review's estimate of about -0.04% against 98eb1cb, within the build noise below.
  - The two dense cases run no held value, so neither prototype changes what they execute. Both moved 0.2% against ba57177. That is code layout, examined in the next ruling.
- fixes-fr4: Important 1, the shape of (A). The dense highlights' 0.2% against ba57177 came from how the compiler laid out `place`, not from work done. Variants measured against 98eb1cb (ab-fr4-stop-F*-98eb1cb-*.log, stash commits, measurement only):

  | Variant | dense `a OR q` | dense `zz` |
  |---|---|---|
  | F1 91e1414: (A) with the STOP plumbing deleted (committed as 210fdc3) | -0.003% | +0.093% |
  | F2 80cf29c: every placement under `catch_unwind` | +0.063% | +0.124% |
  | F3 f4336cf: `place` generic over whether it is held | +3.130% | +3.762% |
  | F4 3db7395: F1 with the held branch in a function never inlined | +0.074% | +0.135% |
  | F5 abed147: F4 with its own copy of `place_each` | +0.525% | +0.757% |
  | F7 be8c228: F1 with no unwind at all (a held value reads to its end; wrong, measurement only) | +0.033% | +0.035% |

  - In the release LTO bench binaries, ba57177 inlines both `place_each` copies into a 15 KB `place`. The tokenizer's emit there calls `place`'s closure, which holds `add`.
  - In F1, `place_each` is a 6.6 KB function of its own. Emit calls try_place_each's closure, with `place`'s closure and `add` inlined into it.
  - Counted directly (fr4-disasm-count*.log, three alternating runs), F1 runs `zz` in 6.5M instructions more than ba57177, about 5 a token over dense's 1.2M tokens.
  - F7 places the same tokens with no held branch at all and sits 0.14% above ba57177. So most of ba57177's lead was the layout its plumbing happened to give, and the held branch's call site costs F1 about 0.06% more on `zz`.
  - A second copy of the loop (F3, F5) makes the proved path slower, not faster. F1 is the shape the brief describes and measured best of the shapes that stop a held value (-0.003% and +0.093% here). It is what 210fdc3 commits. The final A/B measured its `zz` at +0.147%: see the dense ruling.
- fixes-fr4: Ruling the owner must accept: 210fdc3 deletes more than the brief's list. Besides the STOP parameter on the four functions and the stop test in Long::Split, it removes the ControlFlow every tokenizer callback returned (`Chain::push`'s return, `put`, `emit`'s Break) and restores each tokenizer's callback to `FnMut(&str, Range<usize>)` returning nothing. Nothing reads a callback's flow once STOP is gone, so keeping the plumbing would leave a return value every loop computes and nobody uses. The diff of src/analysis against 98eb1cb is empty.
- fixes-fr4: Ruling the owner must accept: Minor 3 is closed in the bound, not in `add`. The brief asks `add` to test the token count before the term lookup, so the token past a held most stores nothing. That form (c9fdbc8) cost +0.55% to +0.82% on round 3's highlight cases in Postgres. Every other place for the test in `add` cost at least +0.13% on the dense highlights, past the round's +0.1% bar. b5360be leaves `add` as 210fdc3 had it, so the token past the most still numbers its term: one copy within `term_bytes`, and a term table that can double while it moves. The bound charges both, by bounding a held most as a most of one token more. No value passes the limit. The price is at most one token of reach on a held value, against charging the table alone, and a bound 64 bytes plus one token's later phases higher.
- fixes-fr4: Ruling the owner must accept: the engine bench's dense `zz` highlight is +0.147% against 98eb1cb, over the bar. Every other measured case is within it. The cost, explained down to instruction counts:
  - It is per token. The dense corpus is 20 values of 60,000 one-letter tokens. On half the tokens per value, the difference halves (fr4-disasm-slope.log, 5 alternating rounds). b5360be's code runs 795.74 instructions a token, against 98eb1cb's 794.40: +1.34 a token, nothing per value.
  - `Chain::push` and `Chain::emit` are instruction-identical to 98eb1cb's (address-normalized disassembly). The placement closure carries round 2's held-most bookkeeping, and it is identical to F7's. F7, which has no held branch at all, costs +0.15 a token.
  - The other +1.19 a token comes from where LLVM compiles the tokenizer loop (the Unicode word iteration, trim, and the call to push). 98eb1cb and F7 compile it into `highlights_of`. b5360be compiles it into the outlined `place_each`, because the held placement under `catch_unwind` is that function's second call site. The two loops differ in register allocation (stack reloads at different points), not in work.
  - Every shape that stops a held value measured higher on `zz` than F1 (F2 to F5, above). The Postgres cases run the same placement on real documents and are all within +0.056%. Dense `a OR q` is +0.087%.
- fixes-fr4: Against ba57177, the n-gram highlights are +0.743% (`ngram 3,3`, English) and +1.992% (`ngram 1,2`, dense). Counted directly (fr4-disasm-ngram.log, 3 alternating rounds), (A) 9e656b9 measures the same (+0.78% and +2.01%), and it keeps ba57177's tokenizer text and STOP plumbing. F7 measures the same too. So deleting the plumbing is not the cause. (A), F1 and F7 share one compiled placement loop. ba57177 compiled a second copy (STOP = true) for the held path and inlined both copies into `place`, and there the proved copy's n-gram loop ran 2% faster. Shapes with a second copy (F3, F5) measured slower on the dense highlights. Against 98eb1cb, the bar, both n-gram cases are faster: -0.588% and -2.464%.
- fixes-fr4: Minor 2's sizes are measured with the pg extension's own cost functions, copied into the tool (they are private to pg/src/functions.rs). A change to those costs would make the tool's figures stale. The pgrx test `highlight_serves_documents_of_a_few_megabytes` still pins a 3.5 MB document through all five functions.
- fixes-fr4: Case 17's ruling, corrected (round 3 gave the wrong reason). Round 3 said both sides' counts fell in two clusters, so the +1.078% was noise. The clusters don't explain it: in that run each side had one round in the high cluster (base 8.661M, head 8.725M), so they don't move the medians. The +1.08% came from the head's low rounds (8.360M to 8.449M) sitting above the base's (8.309M to 8.392M) in that run alone. The same head daebcec measured its low rounds at 8.334M to 8.337M in the next run (against 36812b9, ab-fr3-highlight-36812b9-1-20261219-102807-NdEN6m.log), about 1.2% lower. One build moving that much between runs, on an EXPLAIN that runs no highlight and whose code round 3 did not touch, is noise. No code changed for it.
- fixes-fr4: engine_ab was not run. The only change this round makes on the build path is the analysis and placement every path shares: the tokenizers, Chain, `for_each_token`, `try_place` and `try_place_each`. Their source is now 98eb1cb's exactly (`git diff 98eb1cb b5360be -- src/analysis` is empty, and src/analyzer.rs differs from 98eb1cb only by a `pub(crate)` and a test). The analysis A/B's `analyze` cases measure that path against both bases below. No build, merge or scoring code outside it changed.

### A/Bs (head b5360be; both sides built fresh by the round's harnesses, alternating order, 6 rounds; instructions, median [min-max])

Each table shows the head's change against each base, its percentages recomputed from the medians (fr4-tools/abtable.py), and the medians of its first column. Every run's results are equal in every round, between the sides and across rounds (checked per case in each log). The bar is 98eb1cb. ba57177 is round 3's head, shown so the round's own movement is visible.

#### Highlight generation in Postgres (bench/pg_ab/ab.sh via fr4-tools/ab-pg.sh, release packages; setup fr3-ab-highlight-setup.sql, cases fr3-ab-highlight-cases.txt)

logs: ab-fr4-highlight-98eb1cb-final-20261219-162744-ozgUof.log (head b5360be), ab-fr4-highlight-ba57177-final-20261219-164522-c1qQDK.log (head b5360be)

| Case | 98eb1cb run final | ba57177 run final | base, head (first column) |
|---|---|---|---|
| case 1 | -2.008% | -0.117% | 2080.54M [2079.51-2082.55], 2038.77M [2037.53-2041.59] |
| case 2 | -1.478% | -0.117% | 1852.91M [1851.45-1859.63], 1825.52M [1823.82-1828.22] |
| case 3 | -1.985% | -0.112% | 1865.23M [1864.71-1871.60], 1828.20M [1827.28-1830.67] |
| case 4 | -12.072% | -0.186% | 1230.31M [1229.82-1233.98], 1081.79M [1081.26-1082.29] |
| case 5 | -3.796% | +0.108% | 29.24M [29.02-29.63], 28.13M [27.75-28.30] |
| case 6 | -0.798% | -0.149% | 1792.95M [1792.53-1801.72], 1778.64M [1778.10-1779.81] |
| case 7 | -2.712% | -0.118% | 304.53M [304.19-306.79], 296.27M [295.91-297.09] |
| case 8 | -2.986% | +0.070% | 473.83M [473.54-474.23], 459.68M [459.41-460.15] |
| case 9 | -2.531% | -0.099% | 8683.57M [8678.04-8701.71], 8463.76M [8459.10-8526.94] |
| case 10 | -2.219% | -0.245% | 433.17M [432.47-436.74], 423.56M [423.44-424.49] |
| case 11 | -0.217% | +0.110% | 7313.60M [7312.46-7331.44], 7297.72M [7297.02-7309.55] |
| case 12 | -0.380% | -0.067% | 7138.95M [7136.93-7141.30], 7111.79M [7110.51-7117.30] |
| case 13 | -0.231% | +0.124% | 7589.82M [7589.67-7592.66], 7572.31M [7571.53-7574.26] |
| case 14 | -1.792% | +0.003% | 6679.12M [6678.80-6679.69], 6559.43M [6558.93-6560.83] |
| case 15 | -1.998% | -0.040% | 717.07M [716.89-717.34], 702.74M [702.53-703.32] |
| case 16 | -0.633% | +0.000% | 83.73M [83.62-84.35], 83.20M [83.01-83.62] |
| case 17 | -1.069% | +0.480% | 8.42M [8.37-8.54], 8.33M [8.29-8.76] |
| case 18 | -11.221% | +0.170% | 3514.42M [3513.98-3523.41], 3120.06M [3118.13-3129.88] |
| case 19 | -2.342% | +0.175% | 3416.19M [3415.46-3430.80], 3336.19M [3335.18-3339.50] |
| case 20 | -0.261% | -0.077% | 1696.85M [1696.69-1702.82], 1692.42M [1692.24-1714.09] |
| case 21 | -1.556% | -0.112% | 1064.56M [1064.27-1070.29], 1048.00M [1047.69-1050.47] |
| case 22 | -0.020% | +0.058% | 1563.71M [1561.87-1582.74], 1563.39M [1560.82-1576.82] |
| case 23 | +0.056% | +0.049% | 3838.00M [3830.39-3846.14], 3840.15M [3829.96-3858.62] |
| case 24 | +0.056% | -0.008% | 3928.84M [3926.02-3938.74], 3931.04M [3926.64-3948.71] |
| case 25 | +0.012% | -0.077% | 7748.35M [7737.99-7790.23], 7749.25M [7737.69-7838.82] |
| case 26 | -0.014% | +0.191% | 3052.27M [3051.52-3069.37], 3051.85M [3051.30-3057.00] |
| case 27 | +0.006% | +0.213% | 3052.18M [3051.16-3054.88], 3052.36M [3050.83-3059.72] |
| case 28 | -0.207% | +0.110% | 463.25M [462.91-464.71], 462.29M [462.10-467.06] |
| case 29 | -2.653% | +0.010% | 433.05M [432.62-435.85], 421.56M [420.33-422.57] |
| case 30 | -3.990% | -0.537% | 2379.72M [2376.25-2392.03], 2284.78M [2281.33-2297.04] |
| case 31 | +0.008% | -0.473% | 2371.62M [2364.93-2380.19], 2371.81M [2360.47-2377.44] |

largest change against 98eb1cb: +0.056% (case 23, 98eb1cb run final)

Against 98eb1cb every case is within the bar. The largest are the DDL cases 23 and 24 at +0.056%. Case 31, round 3's +0.418%, is +0.008%. Cases 11 to 13, which c9fdbc8 had moved to between +0.23% and +0.36%, are -0.22% to -0.38%. Case 17's -1.07% is the EXPLAIN noise its ruling describes. Against ba57177, cases 26 and 27 are +0.19% and +0.21%. That is the layout ba57177 happened to give the placement loop (see the n-gram ruling), and both cases are -0.014% and +0.006% against 98eb1cb.

#### Mixed queries in Postgres (fr4-tools/ab-mixed.sh; setup fr3-ab-mixed-setup.sql, cases fr3-ab-mixed-cases.txt)

logs: ab-fr4-mixed-98eb1cb-final-20261219-170214-XxDJNt.log (head b5360be), ab-fr4-mixed-ba57177-final-20261219-172207-KqvysS.log (head b5360be)

| Case | 98eb1cb run final | ba57177 run final | base, head (first column) |
|---|---|---|---|
| case 1 | -4.854% | -0.224% | 257.70M [257.53-257.90], 245.19M [245.07-245.75] |
| case 2 | -0.060% | +0.183% | 285.01M [284.81-285.41], 284.84M [284.79-285.10] |
| case 3 | -3.074% | +0.011% | 774.22M [774.11-775.15], 750.42M [750.10-750.65] |
| case 4 | -34.068% | -0.229% | 6.81M [6.71-7.15], 4.49M [4.34-4.94] |
| case 5 | -3.109% | +0.086% | 96.49M [96.38-96.94], 93.49M [93.19-93.73] |
| case 6 | -0.409% | -0.014% | 489.03M [488.64-493.34], 487.03M [486.83-487.58] |
| case 7 | -2.993% | -0.093% | 455.33M [455.14-456.14], 441.70M [441.23-442.08] |

largest change against 98eb1cb: -0.060% (case 2, 98eb1cb run final)

#### Analysis and engine highlight (bench/analysis_ab/ab.sh via fr4-tools/ab-ana.sh; the default cases and a dense highlight that marks nothing)

logs: ab-fr4-analysis-98eb1cb-final-20261219-175030-BQiegZ.log (head b5360be), ab-fr4-analysis-ba57177-final-20261219-175348-3Tkmpz.log (head b5360be)

| Case | 98eb1cb run final | ba57177 run final | base, head (first column) |
|---|---|---|---|
| analyze:standard_stem=english:en | +0.000% | +0.000% | 2.6075G [2.6075-2.6077], 2.6075G [2.6075-2.6076] |
| analyze:standard_stem=greek:el | -0.001% | -0.001% | 8.7549G [8.7547-8.7558], 8.7548G [8.7545-8.7549] |
| analyze:standard:en | +0.000% | -0.026% | 0.3831G [0.3831-0.3831], 0.3831G [0.3831-0.3831] |
| highlight:standard_stem=english:tion_OR_"the_house":en | +0.080% | +0.131% | 3.8878G [3.8873-3.8897], 3.8909G [3.8894-3.8916] |
| analyze:standard:dense | +0.000% | +0.000% | 1.6069G [1.6069-1.6070], 1.6069G [1.6069-1.6069] |
| highlight:standard:a_OR_q:dense | +0.087% | +0.223% | 3.4503G [3.4496-3.4517], 3.4533G [3.4527-3.4543] |
| analyze:standard_stem=english:distinct | +0.000% | -0.005% | 2.1785G [2.1785-2.1785], 2.1785G [2.1785-2.1786] |
| highlight:standard_stem=english:@many:distinct | -0.154% | +0.058% | 5.7194G [5.7190-5.7200], 5.7106G [5.7103-5.7108] |
| analyze:ngram_ngram=2,4:en | +0.000% | +0.004% | 2.7561G [2.7561-2.7589], 2.7561G [2.7561-2.7563] |
| analyze:edge_ngram_ngram=1,5:en | +0.000% | +0.000% | 0.9034G [0.9034-0.9035], 0.9034G [0.9034-0.9035] |
| highlight:ngram_ngram=3,3:house:en | -0.588% | +0.743% | 11.0831G [11.0821-11.0834], 11.0179G [11.0157-11.0194] |
| highlight:ngram_ngram=1,2:a_b:dense | -2.464% | +1.992% | 9.4290G [9.4149-9.4332], 9.1967G [9.1957-9.1988] |
| highlight:standard:zz:dense | +0.147% | +0.259% | 2.8648G [2.8639-2.8651], 2.8690G [2.8680-2.8705] |

largest change against 98eb1cb: +0.147% (highlight:standard:zz:dense, 98eb1cb run final)

Against 98eb1cb every case but one is within the bar. Dense `zz` is +0.147% (ruling below). Every `analyze` case is within 0.001%: the tokenizers are 98eb1cb's text. Against ba57177 the n-gram highlights are +0.743% and +1.992% (ruling below), and they remain -0.588% and -2.464% against 98eb1cb.

### Close (b5360be, the final code commit; fr4-close-head.txt: no tracked changes at start or end)

- Engine `cargo test` (fr4-close-engine-test.log): 544 passed, 0 failed, 1 ignored, rc=0. Round 3 had 541; this round adds `held_bound_covers_the_token_past_its_most`, `highlight_token_past_its_most_within_budget` and `snippet_refused_while_copying_terms_within_budget`.
- merge_memory, `--features oracle,fail_reservation,negative_control -- --test-threads=1` (fr4-close-merge-memory.log): 47 passed, rc=0. Round 3 had 46; this round adds `highlight_held_placement_passes_a_panic_on`.
- Warnings (fr4-close-warnings.log, warnings-fr4/): engine 0 in all six feature sets; pg 11, 10, 11, 21, 11, 11, 11, and 11 with `--tests`. Equal to the baseline.
- CHECK18 (fr4-close-check18.log, BITBM25_PREV_INSTALL set, port 29718): pgrx 905 passed, 0 failed; isolation 9 of 9; TAP 1173 tests in 37 files, PASS; rc=0.
- CHECK17 (fr4-close-check17.log, port 29717): pgrx 903 passed, 0 failed; isolation 9 of 9; TAP 1173 tests in 37 files, PASS; rc=0.
- The checks ran in two parts (fr4-tools/checks.sh, PART=engine then PART=pg), both on b5360be with no tracked change, the Postgres part while the final A/B measured. The commit after b5360be (this ledger's) changes only this directory, which no check reads.

## Fix round 5

Brief: fr5-brief.md (independent review /Volumes/ExternalData/esd-logs/fixes-review4.md: ALIGNED; Minor 1, the dense `zz` case at +0.147% against 98eb1cb; Minor 2, no guard for `panic = "abort"`; and one test comment). Round start 4c3bc7c, last code commit b5360be. Logs are in logs/, named `fr5-*` and `ab-fr5-*`. Tools are in fr5-tools/: round 4's harnesses with their paths moved to the exp folder bitbm25-fr5-bench, and the new ones named below. Commits, in order: a7c1a42 (Minor 1, shape C1), 4ba5f27 (Minor 2), 97567b9 (the test comment), e92ef98 (Minor 1, shape C2, which replaces C1), and this ledger's. Variants are stash commits, for measurement only. fr5b-brief.md added the floor measurement of Postgres cases 17, 25 and 28 (below), this ledger, and the teardown of bitbm25-fr5-bench. That folder held the builds, clusters and kept packages; `exp done` removes it after this commit. Its load.log is kept here as logs/fr5-load.log, which overlap.py reads once the folder is gone.

### Fixed

- Fixed: Minor 1, a7c1a42 and then e92ef98.
  - C1, a7c1a42. The catch for a held value's stop moved from `place` to `Highlighter::within`, around `highlights_of`, only when `most.held()`. `place` calls `place_each` once, as F7 did. The refusal travels in a thread-local, `HELD_REFUSAL: Cell<Option<io::Error>>`, set before the unwind and taken where it is caught, because unwinding out of `place` drops its `refused`. The payload stays the zero-sized `HeldStop`.
  - Thread-local or payload, two variants on b5360be: C1t 214c4b8 (thread-local) and C1b d2e40ac (`HeldStop(io::Error)`). Bench-binary instruction counts, one batch (fr5-disasm-count1.log, fr5-tools/batch1.sh, 3 alternating rounds, against 98eb1cb):

  | Case | b5360be | C1t | C1b |
  |---|---|---|---|
  | dense `zz` | +0.133% | -0.006% | +0.080% |
  | dense `a OR q` | +0.060% | +0.038% | +0.011% |
  | `tion OR "the house"` (en) | +0.087% | +0.041% | +0.177% |
  | `@many` (distinct) | -0.173% | -0.153% | -0.196% |

  - The payload's box adds an allocation and its failure path to the refusal arm, and the counts put C1b above C1t on `zz` and English. C1t went on.
  - C1t against 98eb1cb, round 4's harnesses, both sides fresh, alternating, 6 rounds (fr5-tools/batch2.sh): ab-stop `a OR q` +0.032%, `zz` +0.016% (ab-fr5-stop-C1t-98eb1cb-*); ab-ana `zz` +0.036%, `a OR q` +0.018%, English +0.052%, `@many` -0.161%, n-gram `3,3` -0.555%, n-gram `1,2` dense -2.429%, every `analyze` case within 0.022% (ab-fr5-analysis-98eb1cb-C1t-*); case 30 -3.872%, case 31 +0.040% (ab-fr5-held-C1t-98eb1cb-*, fr5-ab-held-cases.txt). C1 was within the bar on every case item 1 names, and was committed. Tests: fr5-c1-tests.log.
  - C1's final A/B (head 97567b9; ab-fr5-*-final-*.log, kept) found what item 1's cases did not. Against 98eb1cb: case 28 +0.268% and case 23 +0.247%; mixed case 2 +0.383% and case 6 +0.147%. Cases 28, mixed 2 and mixed 6 are `snippet(title, max_num_chars => 30)` over short titles. Against b5360be most highlight cases were +0.1% to +0.4%.
  - Where the loop went (fr5-tools/pgdylib.sh: each commit's Postgres library built under one path; sizes from nm). b5360be: `functions::highlights_of` 11,952 bytes, the loop in an out-of-line `place_each` instance, 6,632. C1: the engine's `Highlighter::highlights_of` out of line, 17,744 bytes, with `place` and the loop folded into it; the Postgres function 1,612. The catch gave `highlights_of` two callers, so LLVM kept it out of line and inlined `place` into it.
  - C2, a99b548 (stash on 97567b9): the catch in `highlights_of`, around `place`, only when held. `place` then has two callers and stays a function of its own with the loop: Postgres `highlights_of` 11,508 bytes, `place` 7,596, b5360be's structure. Against 98eb1cb (fr5-tools/batch3.sh, 6 rounds): ab-stop `zz` -0.123%, `a OR q` -0.152%; ab-ana every case within +0.027%, n-gram `3,3` -0.639%, `1,2` dense -2.713%; Postgres highlight within +0.085% on every case but case 28, +0.339% (case 30 -4.099%, case 31 -0.200%); mixed case 2 +0.257%, the rest below zero. Tests: fr5-c2-tests.log.
  - The placement closure (`try_place_each`'s closure for `place`; otool, padding left out) was 615 instructions in C2 and in C1 to b5360be's 567. The refusal arm made the error before its branch, so both branches carried `why.error`'s formatting (`format_inner` and `io::Error::new` twice each) beside the inline thread-local set, and the loop's registers moved.
  - C2h, 4ec600f: the set and the unwind in a `#[cold] #[inline(never)] fn held_stop(e)`. Closure 611. Cases 23, 28 and 29 (fr5-ab-layout-cases.txt, fr5-tools/ab-layout.sh): +0.102%, -0.097%, +0.126% against b5360be; -0.016%, +0.126%, -2.593% against 98eb1cb. ab-stop `zz` -0.111%, `a OR q` -0.139%. Tests: fr5-c2h-tests.log.
  - C2r, 30c944d, committed as e92ef98 with its docs: the arm stores the refusal in `refused` first, as b5360be's arm did, and `held_stop(&mut refused)` moves it to the thread-local and unwinds. Closure 559 instructions to b5360be's 567: the same code but for register assignment, two spills placed elsewhere, and `mov x0, x21; bl held_stop` where b5360be set up `resume_unwind`'s two arguments and called it. Cases 23, 28 and 29: -0.095%, +0.188%, +0.135% against b5360be; -0.020%, -0.121%, -2.631% against 98eb1cb.
  - Tests on e92ef98's tree (fr5-c2r-tests.log): merge_memory with the oracle features 47 passed (`highlight_refusal_stops_the_analysis`, `highlight_held_placement_passes_a_panic_on`, `highlight_refusal_keeps_the_first_error` among them), every memory test (11), and the highlight and heap_bound unit tests (13).
  - Release features (fr5-tools/ab-rel.sh: bench/analysis_ab/ab.sh with one line changed, the bench crate's dependency given packaging/build.sh's features `icu jieba chinese-convert lindera-ja lindera-ko`; e92ef98 against 98eb1cb, 6 rounds, the analysis A/B's default cases and dense `zz`; ab-fr5-rel-98eb1cb-clean-*.log, clean): dense `zz` +0.000%, dense `a OR q` -0.035%, English -0.046%, `@many` -0.218%, n-gram `3,3` -0.677%, n-gram `1,2` dense -2.304%. Every `analyze` case is within +0.041% (Greek), the rest within 0.005%. The shipped tokenizer set changes nothing the default build measured. An earlier run, overlapped by another agent's build (ab-fr5-rel-98eb1cb-last-*.log), read the same within 0.04 points on every case but n-gram `1,2` dense (-2.004%).
- Fixed: Minor 2, 4ba5f27. The unwind is gated on `cfg!(panic = "unwind")`. Built with abort, a held value reads on past its refusal as a proved value does, storing nothing, and returns the same error round 3 returned.
  - Program: fr5-tools/heldabort-main.rs, built by fr5-tools/heldabort.sh against a commit under each strategy (`CARGO_PROFILE_RELEASE_PANIC=unwind` and `=abort`, release profile). Its value has 2,000 distinct words. It finds the least budget that admits it, holds it a byte under, and requires QuotaExceeded.
  - RED at a7c1a42 (fr5-m2-red-a7c1a42.log): unwind, exit 0 with QuotaExceeded at 826,879 bytes; abort, the process died with SIGABRT (exit status 134) at the first held refusal of the search.
  - GREEN at 4ba5f27 (fr5-m2-green-4ba5f27.log): both strategies exit 0, find the same least budget (826,880 bytes), and are refused with QuotaExceeded a byte under it. On the final code commit, e92ef98, the same (fr5-m2-final-e92ef98.log).
  - Cost under unwind, none: a7c1a42 and 4ba5f27, built in turn under one path, give byte-identical `__TEXT,__text` (fr5-m2-samepath.log, fr5-tools/samepath.sh: digest 80c591f29bc2ae76, 1,604,160 bytes each). On e92ef98, against 674c0e0 (a stash commit of e92ef98 without the gate), the whole binaries are byte-identical (fr5-m2-samepath-e92ef98.log, fr5-tools/batch5.sh: digest 1185c45eb740f900, `__text` 1,603,584 bytes).
- Fixed: the test comment, 97567b9. `highlight_token_past_its_most_within_budget`'s comment says that it guards the real heap at a refusal, that it passes with the bound before fixes-fr4, and that `heap_bound::tests::held_bound_covers_the_token_past_its_most` pins the k + 1 charge.
  - Checked before the edit (fr5-t3-mut-old-bound.log, fr5-tools/mut-comment.sh): with `bound()` as it was at 210fdc3, the memory test passes and the unit test fails.

### Rulings

- fixes-fr5: Minor 1 is closed by e92ef98 (C2r). C1 (a7c1a42) was within the bar on every case item 1 named, and was committed. Its final A/B then put case 28 at +0.268%, case 23 at +0.247%, and mixed cases 2 and 6 at +0.383% and +0.147%. The catch gave the engine's `highlights_of` a second caller, so LLVM kept it out of line and folded `place` and its loop into it. C2r keeps b5360be's structure. `place` is a function of its own with the loop, and its placement closure is b5360be's code apart from register assignment (559 instructions to 567). On e92ef98's clean A/B against 98eb1cb: dense `zz` -0.105%, dense `a OR q` -0.159%, n-gram `3,3` -0.822%, n-gram `1,2` dense -2.574%, case 30 -4.080%, case 31 -0.154%. Every engine `analyze` case is within +0.011%.
- fixes-fr5b: Postgres cases 25 and 28 are within the bar against 98eb1cb. The clean run read them at +0.113% and +0.229%. Measured on one footing, five A/A runs against five A/B runs (below), case 25's D is +0.048% (SE 0.014%). Case 28's is -0.081% (SE 0.076%), and +0.089% (SE 0.064%) again with every round on a fresh server start.
- fixes-fr5b: Ruling the owner must accept: case 17, the EXPLAIN that the clean run read at +0.600%, is unresolved by the brief's rule. It is not shown to be a regression, and not shown to be within the bar. Its D is +0.251% (SE 0.286%) on the 6-round footing and +0.203% (SE 0.145%) with each of 12 rounds on a fresh server start. Both are above +0.1% and within 2 SE. 98eb1cb against itself moved from -0.822% to +0.504% across five runs. Read by build (fr5-tools/pool.py), the two footings put e92ef98's median at +0.068% (SE 0.137%) and +0.308% (SE 0.204%), and its least round at +0.044% (SE 0.124%) and -0.044% (SE 0.098%). A rank-sum over every round gives z +1.09 and +0.99, so no shift is detected. Each build's least round leaves out an upper tail of extra work that some rounds carry, whose source was not found. The case plans the query and runs no highlight, at 8.3M instructions. No code changed for it.
- fixes-fr5b: A run's offset is not the code change. It comes from the server start. With one library and one cluster's files, case 28 moved by up to 0.35% between postmaster starts and by at most 0.045% within one. The build path moves the code as well: two builds of 98eb1cb in one run differ in 79 functions. The clusters are identical apart from the index's random incarnation. Details are under the floor measurement below. This round's earlier claim, that one commit's count moves by up to 0.30% between runs because each run builds under a fresh path, had the right size but only part of the cause. A fresh path does change the code, through the crates' hashes rather than the path's length. But one build moves as far across server starts alone.
- fixes-fr5: Ruling the owner must accept: mixed case 2 is +0.260% in the clean run, and it was not measured on the floor's footing. It is case 28's workload, `snippet(max_num_chars => 30)` over short titles, on jsonb. The overlapped run measured it at -0.130%. e92ef98's four builds in this round's mixed runs (clean and `last`, against each base) read 284.84M, 284.88M, 285.63M and 284.30M (mean 284.91M). 98eb1cb's four (the clean, `last`, `final` and C2 runs) read 284.12M, 284.10M, 285.61M and 285.25M (mean 284.77M). That is +0.05%, with the same per-run swing as case 28. Inferred to be within the bar by the same mechanism, not measured.
- fixes-fr5: Against b5360be, the clean run puts highlight cases 7 to 17 at +0.04% to +0.29%, and mixed cases 1 and 2 at +0.217% and +0.284%. b5360be is not the bar. Against 98eb1cb, highlight cases 7 to 16 are -0.09% to -2.92% and mixed case 1 is -4.514%; case 17 and mixed case 2 have their own rulings. The same commit, e92ef98, built in both clean runs, moved by up to +0.194% between them (case 13, 7578.52M and 7593.24M). So gaps of that size between two builds sit inside what a build and a server start move on their own.
- fixes-fr5: The `last` runs (head e92ef98, ab-fr5-*-last-*.log) overlapped other agents' builds, checks and regression runs (overlap.py), or ran before load.log existed. Each stage was rerun with the build lock held around its whole A/B (fr5-tools/run-clean.sh), and every rerun's window is clean. No verdict rests on a `last` run. They are listed apart below. The `final` runs (head 97567b9, C1) predate load.log, and only C1's ruling uses them.
- fixes-fr5: Ruling the owner must accept: under `panic = "abort"`, a held value's refusal no longer stops its placement early. It reads on to the value's end, storing nothing, and returns the same QuotaExceeded that round 3 returned. The cost is time on a refused value, not memory. Under unwind the gate costs nothing, since the two trees build to byte-identical code (Minor 2, above).

### A/Bs (head e92ef98; both sides built fresh by the round's harnesses, alternating order, 6 rounds; instructions, median [min-max])

Each table comes from the clean reruns. Each stage ran with the build lock held around its whole A/B, build and measurement (fr5-tools/run-clean.sh, logs/fr5-clean-driver.log). overlap.py found no other build, check or regression run in any measuring window, from fr5-tools/loadlog.sh's sample every 15 s. Each table shows the head's change against each base, its percentages recomputed from the medians (`RUNS=clean fr5-tools/abtable.py`), and the medians of its first column. Every run's results are equal in every round, between the sides and across rounds. The bar is 98eb1cb. b5360be is round 4's head.

#### Highlight generation in Postgres (bench/pg_ab/ab.sh via fr5-tools/ab-pg.sh, release packages; setup fr3-ab-highlight-setup.sql, cases fr3-ab-highlight-cases.txt)

logs: ab-fr5-highlight-98eb1cb-clean-20261220-005109-3CChLt.log (head e92ef98), ab-fr5-highlight-b5360be-clean-20261220-005744-QdEdLM.log (head e92ef98)

| Case | 98eb1cb run clean | b5360be run clean | base, head (first column) |
|---|---|---|---|
| case 1 | -1.992% | +0.058% | 2078.64M [2078.59-2078.68], 2037.24M [2037.20-2037.93] |
| case 2 | -1.465% | +0.082% | 1851.56M [1851.54-1852.07], 1824.43M [1824.03-1825.92] |
| case 3 | -2.006% | +0.072% | 1865.07M [1864.76-1865.56], 1827.66M [1827.64-1827.87] |
| case 4 | -12.106% | -0.052% | 1229.29M [1229.07-1229.40], 1080.47M [1080.08-1080.84] |
| case 5 | -3.934% | +0.180% | 28.98M [28.95-29.32], 27.84M [27.83-28.09] |
| case 6 | -0.708% | +0.083% | 1791.83M [1791.79-1791.94], 1779.14M [1779.06-1779.46] |
| case 7 | -2.717% | +0.220% | 304.06M [304.03-304.53], 295.80M [295.76-295.96] |
| case 8 | -2.921% | +0.275% | 473.39M [473.32-473.60], 459.56M [459.54-460.29] |
| case 9 | -2.156% | +0.225% | 8649.68M [8649.53-8650.48], 8463.16M [8462.82-8463.52] |
| case 10 | -2.043% | +0.035% | 432.21M [432.19-432.43], 423.38M [423.35-423.54] |
| case 11 | -0.152% | +0.177% | 7311.76M [7311.68-7312.70], 7300.63M [7300.55-7300.87] |
| case 12 | -0.087% | +0.130% | 7127.58M [7126.35-7128.42], 7121.38M [7121.30-7121.61] |
| case 13 | -0.101% | +0.293% | 7586.16M [7586.09-7586.51], 7578.52M [7578.38-7578.72] |
| case 14 | -1.584% | +0.206% | 6665.46M [6665.40-6668.75], 6559.88M [6559.75-6561.76] |
| case 15 | -2.030% | +0.058% | 716.58M [716.53-718.67], 702.03M [701.96-702.18] |
| case 16 | -0.455% | +0.169% | 83.53M [83.52-83.67], 83.15M [83.12-83.34] |
| case 17 | +0.600% | +0.240% | 8.33M [8.33-8.51], 8.38M [8.37-8.56] |
| case 18 | -11.424% | -0.159% | 3514.42M [3513.99-3515.69], 3112.93M [3112.29-3114.11] |
| case 19 | -2.520% | -0.164% | 3415.69M [3415.13-3416.41], 3329.60M [3328.78-3330.83] |
| case 20 | -0.386% | +0.016% | 1698.72M [1698.67-1699.46], 1692.17M [1692.08-1692.46] |
| case 21 | -1.451% | +0.074% | 1063.64M [1063.54-1063.71], 1048.21M [1048.16-1048.27] |
| case 22 | -0.036% | +0.061% | 1562.84M [1561.37-1576.80], 1562.27M [1561.90-1577.46] |
| case 23 | +0.031% | -0.002% | 3831.35M [3829.13-3856.60], 3832.53M [3829.79-3855.55] |
| case 24 | +0.043% | +0.029% | 3925.51M [3923.45-3939.42], 3927.21M [3924.66-3940.68] |
| case 25 | +0.113% | -0.010% | 7738.98M [7736.85-7762.77], 7747.74M [7738.94-7762.84] |
| case 26 | -0.204% | -0.179% | 3051.48M [3050.90-3052.41], 3045.24M [3044.84-3045.96] |
| case 27 | -0.184% | -0.187% | 3050.57M [3050.18-3053.36], 3044.97M [3044.19-3045.86] |
| case 28 | +0.229% | +0.114% | 462.39M [462.38-462.42], 463.45M [463.44-463.47] |
| case 29 | -2.643% | +0.090% | 432.15M [432.14-432.32], 420.73M [420.72-420.76] |
| case 30 | -4.080% | -0.165% | 2380.35M [2377.06-2381.55], 2283.23M [2280.45-2284.68] |
| case 31 | -0.154% | -0.149% | 2368.49M [2366.11-2369.99], 2364.85M [2363.77-2366.12] |

largest change against 98eb1cb: +0.600% (case 17, 98eb1cb run clean)

Against 98eb1cb, three cases read over the bar in this run: 17 (+0.600%), 25 (+0.113%) and 28 (+0.229%). The floor measurement below puts all three within it. Every other case is at most +0.043% (case 24). Cases 26 and 27, snippets of long documents with few marks (`zz`), are -0.204% and -0.184%. Against b5360be, cases 7 to 17 read +0.04% to +0.29%. That is per-run movement (see the rulings).

#### Mixed queries in Postgres (fr5-tools/ab-mixed.sh; setup fr3-ab-mixed-setup.sql, cases fr3-ab-mixed-cases.txt)

logs: ab-fr5-mixed-98eb1cb-clean-20261220-010413-g2qAAh.log (head e92ef98), ab-fr5-mixed-b5360be-clean-20261220-010836-GyTE8Z.log (head e92ef98)

| Case | 98eb1cb run clean | b5360be run clean | base, head (first column) |
|---|---|---|---|
| case 1 | -4.514% | +0.217% | 257.19M [257.17-257.36], 245.58M [245.57-245.70] |
| case 2 | +0.260% | +0.284% | 284.10M [284.08-284.31], 284.84M [284.81-284.95] |
| case 3 | -2.756% | +0.061% | 773.10M [773.05-773.26], 751.79M [751.58-755.72] |
| case 4 | -34.277% | -0.229% | 6.71M [6.71-6.71], 4.41M [4.37-4.51] |
| case 5 | -3.014% | +0.032% | 96.23M [96.20-96.52], 93.33M [93.22-93.59] |
| case 6 | -0.045% | -0.018% | 487.68M [487.66-487.86], 487.46M [487.37-487.80] |
| case 7 | -2.786% | +0.054% | 454.43M [454.42-454.61], 441.77M [441.72-441.83] |

largest change against 98eb1cb: +0.260% (case 2, 98eb1cb run clean)

Case 2 is case 28's workload on jsonb short titles, at +0.260%. It was not measured on the floor's footing (see its ruling). Every other case is below zero against 98eb1cb.

#### Analysis and engine highlight (bench/analysis_ab/ab.sh via fr5-tools/ab-ana.sh; the default cases and a dense highlight that marks nothing)

logs: ab-fr5-analysis-98eb1cb-clean-20261220-003301-YH6nDZ.log (head e92ef98), ab-fr5-analysis-b5360be-clean-20261220-004359-z7tpHC.log (head e92ef98)

| Case | 98eb1cb run clean | b5360be run clean | base, head (first column) |
|---|---|---|---|
| analyze:standard_stem=english:en | +0.000% | +0.000% | 2.6076G [2.6075-2.6082], 2.6076G [2.6076-2.6086] |
| analyze:standard_stem=greek:el | +0.000% | +0.002% | 8.7589G [8.7548-8.7598], 8.7589G [8.7586-8.7598] |
| analyze:standard:en | +0.000% | +0.000% | 0.3831G [0.3831-0.3832], 0.3831G [0.3831-0.3832] |
| highlight:standard_stem=english:tion_OR_"the_house":en | -0.129% | -0.033% | 3.8890G [3.8876-3.8910], 3.8840G [3.8824-3.8858] |
| analyze:standard:dense | +0.000% | +0.000% | 1.6069G [1.6069-1.6070], 1.6069G [1.6069-1.6072] |
| highlight:standard:a_OR_q:dense | -0.159% | -0.235% | 3.4510G [3.4501-3.4527], 3.4455G [3.4447-3.4460] |
| analyze:standard_stem=english:distinct | +0.000% | +0.000% | 2.1785G [2.1785-2.1807], 2.1785G [2.1785-2.1795] |
| highlight:standard_stem=english:@many:distinct | -0.233% | -0.049% | 5.7192G [5.7190-5.7195], 5.7059G [5.7057-5.7066] |
| analyze:ngram_ngram=2,4:en | +0.004% | +0.000% | 2.7561G [2.7561-2.7563], 2.7562G [2.7561-2.7563] |
| analyze:edge_ngram_ngram=1,5:en | +0.011% | +0.000% | 0.9034G [0.9034-0.9035], 0.9035G [0.9034-0.9064] |
| highlight:ngram_ngram=3,3:house:en | -0.822% | -0.212% | 11.0826G [11.0823-11.0829], 10.9915G [10.9913-10.9943] |
| highlight:ngram_ngram=1,2:a_b:dense | -2.574% | -0.169% | 9.4254G [9.4170-9.4366], 9.1828G [9.1805-9.1840] |
| highlight:standard:zz:dense | -0.105% | -0.230% | 2.8641G [2.8639-2.8648], 2.8611G [2.8607-2.8620] |

largest change against 98eb1cb: +0.011% (analyze:edge_ngram_ngram=1,5:en, 98eb1cb run clean)

Against 98eb1cb, every case is within the bar. Dense `zz`, round 4's +0.147%, is -0.105%. Dense `a OR q` is -0.159%. Every `analyze` case is within +0.011%.

#### Postgres cases 17, 25 and 28 on one footing (fixes-fr5b: fr5-tools/ab-floor.sh, floor.py; setup fr3-ab-highlight-setup.sql, cases fr5-ab-floor-cases.txt)

The clean run read cases 17, 25 and 28 over the bar against 98eb1cb. Each was measured again against its own noise floor. There were five A/A runs (98eb1cb on both sides) and five A/B runs (base 98eb1cb, head e92ef98), interleaved AA, AB, AA, AB, and so on. Each run built both sides fresh at its own path and measured cases 17, 23 (a control), 25 and 28 for 6 rounds, with the build lock held around the whole run. The harness is bench/pg_ab/ab.sh with three lines added (ab-floor.sh prints the diff). HERE points at the repo's harness, each side's package is kept, and digests.sh runs after the rounds. Each run's delta is the harness's head median against its base median. D = mean(A/B deltas) - mean(A/A deltas), and its SE is sqrt(s_AB^2/5 + s_AA^2/5). By the brief's rule, D <= +0.1% is within the bar, D > +0.1% beyond 2 SE is a regression, and anything else is unresolved. Every run's results are equal in every round. The load logger had stopped at 01:13, before these runs, so overlap.py reports their windows as unrecorded. Each held the build lock throughout.

| Case | A/A deltas | A/B deltas | mean A/A | mean A/B | D | SE | D/SE | verdict |
|---|---|---|---|---|---|---|---|---|
| 17 (EXPLAIN) | -0.583%, -0.268%, +0.504%, -0.822%, +0.352% | +0.554%, +0.022%, +0.046%, -0.017%, -0.167% | -0.163% | +0.088% | +0.251% | 0.286% | +0.88 | unresolved |
| 23 (DDL, control) | +0.111%, +0.116%, -0.006%, +0.102%, +0.137% | +0.016%, +0.160%, -0.033%, -0.044%, +0.140% | +0.092% | +0.048% | -0.044% | 0.050% | -0.89 | within the bar |
| 25 (DDL) | -0.040%, -0.038%, +0.020%, -0.015%, -0.022% | +0.028%, +0.039%, -0.006%, +0.050%, +0.036% | -0.019% | +0.029% | +0.048% | 0.014% | +3.35 | within the bar |
| 28 (snippet, short titles) | -0.041%, +0.129%, -0.054%, +0.026%, +0.122% | +0.189%, -0.204%, -0.071%, -0.112%, -0.023% | +0.036% | -0.044% | -0.081% | 0.076% | -1.06 | within the bar |

Each side's median per run (M instructions; base is 98eb1cb in every run, head is 98eb1cb in A/A and e92ef98 in A/B):

| Case | aa-1 | ab-1 | aa-2 | ab-2 | aa-3 | ab-3 | aa-4 | ab-4 | aa-5 | ab-5 | spread of 98eb1cb (max/min - 1) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 17 (EXPLAIN) | 8.37 / 8.32 | 8.32 / 8.37 | 8.35 / 8.33 | 8.32 / 8.32 | 8.34 / 8.38 | 8.35 / 8.35 | 8.38 / 8.31 | 8.36 / 8.36 | 8.33 / 8.36 | 8.38 / 8.37 | 0.842% over 15 builds |
| 23 (DDL, control) | 3829.76 / 3834.02 | 3835.33 / 3835.93 | 3829.99 / 3834.44 | 3830.11 / 3836.22 | 3835.46 / 3835.21 | 3836.07 / 3834.79 | 3831.91 / 3835.80 | 3838.48 / 3836.79 | 3830.71 / 3835.96 | 3831.22 / 3836.57 | 0.228% over 15 builds |
| 25 (DDL) | 7746.77 / 7743.69 | 7743.73 / 7745.90 | 7745.18 / 7742.27 | 7743.75 / 7746.74 | 7745.64 / 7747.16 | 7746.57 / 7746.14 | 7749.75 / 7748.56 | 7749.55 / 7753.46 | 7746.49 / 7744.82 | 7746.44 / 7749.25 | 0.097% over 15 builds |
| 28 (snippet, short titles) | 463.05 / 462.87 | 462.57 / 463.45 | 462.29 / 462.89 | 462.30 / 461.36 | 462.54 / 462.29 | 462.66 / 462.33 | 463.03 / 463.15 | 462.96 / 462.44 | 462.77 / 463.34 | 462.80 / 462.70 | 0.227% over 15 builds |

- Case 28 is within the bar, with D -0.081% and SE 0.076%. 98eb1cb's own 15 builds spread over 0.227% (462.29M to 463.34M), the size of the clean run's +0.229%. e92ef98's five read 461.36M to 463.45M.
- Case 25 is within the bar, with D +0.048% and SE 0.014%. It is a real difference (3.4 SE) and below the bar.
- Case 23, the control, is within, with D -0.044% and SE 0.050%.
- Case 17 is unresolved on this footing, with D +0.251% and SE 0.286%. Its A/A deltas alone run from -0.822% to +0.504%, so 6 rounds of one server start cannot resolve 0.1% on an EXPLAIN of 8.3M instructions.
- Where a run's offset comes from, settled in three parts.
  - The library. Run aa-1 built 98eb1cb twice, at its run's base/ and head/ (ab-fr5-floor-aa-1-*.log; libraries kept in the bench folder until its teardown, compared with fr5-tools/libhash.sh and fr5-tools/fndiff.py, whose output is logs/fr5-fndiff-aa1.txt). The two differ. `__text` is 4,892,736 bytes against 4,892,992 (sha256 fe3e9f64fe67f075 and 4aea26ba2cf0c4d8 of `otool -t`). `__cstring` differs too, since it holds the run's path in panic locations, at equal length. The path enters the crate disambiguators of `bitbm25` and `pg_bitbm25` (`CshZVOCAUov98` against `CsclkssRqtF1w`, and `CsaRn5ZvdOvUO` against `Csg4tK9myTqwd`); std, core and hashbrown keep theirs. So every symbol of the two crates is renamed, and the fat-LTO build compiles differently. With addresses, LTO's numbered copies, the outliner's numbering and each crate's hash blanked, 79 of about 6,480 functions still differ in their instructions. Among them are `core::unicode::white_space::lookup` (46 against 40 instructions), `analysis::fold::fold_into` and `tin::Lower::word`, which the analysis runs. The highlight functions themselves (`Highlighter::highlights_of`, the placement closure, `Walk::span`) are the same. At one path the build is reproducible, since two trees whose code is the same gave byte-identical `__text` (fr5-m2-samepath.log). This round's earlier claim, that a fresh path moves the code, is shown. Which inlining choice a renamed symbol tips is inferred, not traced.
  - The cluster. digests.sh, after each run's rounds, hashes the pages of ht, ht_idx, hs and hs_idx through the buffer cache, from byte 11 on, and the planner statistics of ht and hs. The heaps and statistics are equal in every cluster. The indexes are not. ab-restart.sh compared two clusters page by page. One block differs, the metapage, in 10 bytes. Bytes 8 and 9 are the page checksum. Bytes 32 to 39 are the index's incarnation, which `random_incarnation()` draws from `pg_strong_random` at build time by design (pg/src/page/meta.rs). Nothing else in the clusters differs.
  - The server start. ab-restart.sh (ab-fr5-restart-aa1base-*.log) served one library, aa-1's base build, from two clusters at once, each started three times, with 3 rounds per start in ab.sh's protocol and order. Case 28 read 462.98M, 464.57M and 464.36M in cluster 1, and 464.61M, 463.07M and 464.14M in cluster 2. That is up to 0.35% between starts of one cluster, with one library and the same files. Within a start, its rounds agree to 0.045%. Starts measured at the same moment, alternating, differ just as much (c1s2 464.57M against c2s2 463.07M), so the cause is not drift. Case 17 does the same. Each start's rounds sit near one level, from 8.32M to 8.36M, apart from a high first round now and then. So the offset belongs to the postmaster's lifetime, to state every backend inherits from it at fork (its address layout and its shared memory, inferred). It is not the data load, ANALYZE's sample or the index (equal but for its random incarnation). In ab.sh each side has its own cluster and postmaster, so each side of every run carries an independent offset of this size.

#### Case 17 again, every round on a fresh server start (fixes-fr5b step 4: fr5-tools/ab-floor-restart.sh, floor.py, pool.py; cases fr5-ab-floorr-cases.txt)

Case 17 came out unresolved, and step 2 had found that a run's offset comes from the server start. A run measures one start per side, so that start's offset rides on all of its rounds. ab-floor-restart.sh is ab-floor.sh with one line more in the generated harness. Before each round, each side's postmaster restarts, and one unmeasured backend runs the round's statements once. The measured backends then find warm buffers, as in ab-floor.sh, and a run's 12 rounds sample 12 starts per side. It measures cases 17 and 28. There were five A/A and five A/B runs again, interleaved, each building both sides fresh with the build lock held throughout (logs/ab-fr5-floorp-*.log, logs/fr5-floorp-driver.log). Every round's results are equal. The load logger was running again, and overlap.py rates every window clean. A first form without the unmeasured backend measured each start's first, cold backend (logs/ab-fr5-floorr-aa-1-*.log). It was stopped after one run and is not used.

| Case | A/A deltas | A/B deltas | mean A/A | mean A/B | D | SE | D/SE | verdict |
|---|---|---|---|---|---|---|---|---|
| 17 (EXPLAIN) | -0.092%, +0.090%, -0.229%, -0.144%, -0.247% | -0.246%, +0.546%, -0.027%, +0.128%, -0.008% | -0.124% | +0.079% | +0.203% | 0.145% | +1.40 | unresolved |
| 28 (snippet, short titles) | +0.033%, -0.008%, -0.070%, +0.026%, -0.094% | +0.091%, -0.098%, +0.252%, -0.009%, +0.098% | -0.023% | +0.067% | +0.089% | 0.064% | +1.40 | within the bar |

Each side's median per run (M instructions; base is 98eb1cb in every run, head is 98eb1cb in A/A and e92ef98 in A/B):

| Case | aa-1 | ab-1 | aa-2 | ab-2 | aa-3 | ab-3 | aa-4 | ab-4 | aa-5 | ab-5 | spread of 98eb1cb (max/min - 1) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 17 (EXPLAIN) | 8.37 / 8.37 | 8.44 / 8.42 | 8.36 / 8.37 | 8.36 / 8.41 | 8.39 / 8.37 | 8.40 / 8.39 | 8.36 / 8.35 | 8.36 / 8.37 | 8.41 / 8.39 | 8.46 / 8.46 | 1.317% over 15 builds |
| 28 (snippet, short titles) | 462.87 / 463.02 | 462.38 / 462.80 | 462.13 / 462.10 | 463.23 / 462.78 | 462.39 / 462.06 | 461.79 / 462.95 | 462.78 / 462.90 | 462.73 / 462.69 | 462.85 / 462.42 | 462.34 / 462.80 | 0.312% over 15 builds |

Read by build instead of by run (fr5-tools/pool.py). Each side of each run is one build, so each footing has 15 builds of 98eb1cb and 5 of e92ef98. Each figure is e92ef98 against 98eb1cb.

| Case | footing | mean of build medians | mean of build minimums | every round pooled |
|---|---|---|---|---|
| 17 (EXPLAIN) | 6 rounds, one start (floor) | +0.068% (SE 0.137%) | +0.044% (SE 0.124%) | Hodges-Lehmann +0.078%, rank-sum z +1.09 |
| 17 (EXPLAIN) | 12 starts (floorp) | +0.308% (SE 0.204%) | -0.044% (SE 0.098%) | +0.133%, z +0.99 |
| 28 (snippet) | 6 rounds, one start (floor) | -0.068% (SE 0.075%) | -0.082% (SE 0.075%) | -0.064%, z -2.33 |
| 28 (snippet) | 12 starts (floorp) | +0.058% (SE 0.025%) | +0.012% (SE 0.036%) | +0.055%, z +2.83 |

- Case 28 is within the bar on both footings. Its D is +0.089% (SE 0.064%) here and -0.081% (SE 0.076%) on the 6-round footing. Every estimate in the table is under +0.1%. The pooled rank-sums point opposite ways on the two footings (z -2.33 and +2.83). Rounds of one build share its code, so pooling counts each build's offset many times.
- Case 17 is still unresolved, with D +0.203% and SE 0.145% (1.4 SE). A fresh start per round halved the SE, from 0.286%, but D did not fall under +0.1% or rise past 2 SE. Within one build, its rounds range over about 5% (8.29M to 8.78M), with a long upper tail. Some rounds do that extra work and others do not, and its source was not found. Each build's least round leaves the tail out, and on it the two commits agree, at -0.044% (SE 0.098%) here and +0.044% (SE 0.124%) on the 6-round footing.
- Each of the 6-round footing's 20 builds has its own code (sha256 of `otool -t`, logs/fr5-texthash.txt). 98eb1cb's 15 have `__text` of 4,892,672 to 4,893,312 bytes, and e92ef98's 5 have 4,910,016 to 4,910,336.

#### Runs listed apart: overlapped or unrecorded (not used for any verdict)

The first A/Bs of e92ef98 (`last`, logs ab-fr5-*-last-*.log) ran while another agent built and tested. overlap.py's verdicts are below. Each was rerun as a clean stage above.

| Run | overlap.py | Largest change against 98eb1cb |
|---|---|---|
| highlight 98eb1cb last | UNRECORDED (before load.log); fr5-m2-samepath-e92ef98.log written inside | +0.103% (case 25); case 28 -0.060%, case 17 -0.975% |
| highlight b5360be last | OVERLAPPED: 14 of 14 samples busy (rustc 2, cargo 2, check.sh 3) | - |
| mixed 98eb1cb last | OVERLAPPED: 2 of 2 samples busy (rustc 1, cargo 1, regress 2) | -0.130% (case 2) |
| mixed b5360be last | OVERLAPPED: 4 of 4 samples busy | - |
| analysis 98eb1cb last | OVERLAPPED: 8 of 8 samples busy (rustc 1, cargo 1, regress 2) | +0.025% (`ngram 2,4`, `analyze`) |
| analysis b5360be last | OVERLAPPED: 7 of 7 samples busy | - |
| release features 98eb1cb last | OVERLAPPED: 6 of 6 samples busy; t10-close-driver.log written inside | +0.021% (dense `zz`) |

### Close (e92ef98, the final code commit; fr5-close-head.txt: no tracked changes at start or end)

- Engine `cargo test` (fr5-close-engine-test.log): 544 passed, 0 failed, 1 ignored, rc=0. Round 4 had 544; this round adds no test (the abort evidence is a program, fr5-tools/heldabort-main.rs).
- merge_memory, `--features oracle,fail_reservation,negative_control -- --test-threads=1` (fr5-close-merge-memory.log): 47 passed, rc=0, as in round 4.
- Warnings (fr5-close-warnings.log, warnings-fr5/): engine 0 in all six feature sets; pg 11, 10, 11, 21, 11, 11, 11, and 11 with `--tests`. Equal to the baseline.
- CHECK18 (fr5-close-check18.log, BITBM25_PREV_INSTALL set, port 29718): pgrx 905 passed, 0 failed; isolation 9 of 9; TAP 1173 tests in 37 files, PASS; rc=0.
- CHECK17 (fr5-close-check17.log, port 29717): pgrx 903 passed, 0 failed; isolation 9 of 9; TAP 1173 tests in 37 files, PASS; rc=0.
- The checks ran through fr5-tools/checks.sh on e92ef98 with no tracked change. The newest tracked source file is src/highlight.rs at 22:19:58, and every close log is later. The commit after e92ef98 (this ledger's) changes only this directory, which no check reads.
- C1's close (fr5-close-c1-97567b9-*.log), run before C2 replaced C1, also passed. It is superseded.

## Fix round 6

Brief: fr6-brief.md (Codex's re-check of rounds 2-5, /Volumes/ExternalData/esd-logs/fixes-codex-recheck3-full.md: NOT ALIGNED; Critical C1, C2; Important I1, I2; Minor M1-M7; of 98eb1cb..e92ef98). Round start 45d7a51. Phase 1 wrote every test and fix without building; nothing below has compiled yet. Tools in fr6-tools/, logs in logs/ named `fr6-*`.

### Verdicts, fixes and data shapes (phase 1)

- C1 (true): a stemmer, stopword filter or accent fold normalized a word through unicode-normalization, whose decomposer buffers a whole run of combining marks (TinyVec of (u8, char)), and the charge cut the word at maxtoken. 8e03ccc RED (tests/memory.rs `folding_a_word_holds_no_run_of_marks`: U+0344 x 10,000 and "a" + U+0301 x 10,000 through literal maxtoken=4 with each filter, at its bound and at 64 KiB). df29bc6 fix: src/analysis/nf.rs, a bounded normalizer: `Run { starter, marks: [(u8, char); 32], n, long, from }` sorted by insertion; past 32 marks a long run is rescanned class by class (`present: [bool; 256]`), so scratch is fixed; `strip_marks_into` (per-scalar canonical decomposition, marks dropped, pairwise composition), `nfc_into`, `is_nfc` (quick check, then a streaming compare). `heap_bound::transient` charges 4 x the uncut word. Cost: the proven default analyzers' bound is unchanged (their term bytes + d already covered the word); a literal analyzer with a small cut gets a larger bound. Time: a long run costs O(K R), K <= 56 classes, only on adversarial input.
- C2 (true): the packaged tokenizers' heap was charged from the cut word and from guessed constants. 9a08b2b RED (packaged_within helper; Lindera NFKC map, OpenCC map, Jieba lists, ICU runs, each at its bound and at 64 KiB). 5614206 fix: Lindera tokenizes a chunk at a time, cut at its own sentence ends (`find_sentence_end`: \n, \t, 。, 、, forced at 32 KiB), with one reused `Lattice`; NFKC per grapheme cluster into the chunk's map; charges from the input (lindera_word, lindera_heap, convert_heap, JIEBA_CUT_HEAP, ICU_HEAP). 385f3ba (controller's first security review) raised each placeholder to its stated worst case and split `tokenizer_heap` out for `tokenizer_heap_within_its_charge` (each tokenizer's measured peak <= its charge, so a constant under its peak fails).
- Constants, 385f3ba (old -> new): ICU_HEAP 64 -> 160; LATTICE_CHAR 368 -> 768; LATTICE_EDGE 40 -> 240; OPENCC_CHUNK_HEAP 1024 -> 2048 (holds K' <= 51, unscanned); Lindera `starts` 128 -> 256 and `reading` 128 -> 256 (unscanned); readings x2; JIEBA_PREFIX_WORDS 32 -> 16 (proved: the longest word in jieba-rs 0.10.3 dict.txt has 16 characters, 侵华日军南京大屠杀遇难同胞纪念馆); ICU_FIXED 4096 kept. JIEBA_CUT_HEAP is now 751 a byte.
- Slot table (true, M7's tail): FieldHighlighter's 1,024 short slots (112 KiB) were built infallibly. 4ef0d68 RED (`field_highlighter_slots_within_budget`), a02af03 fix: `short_slots(need, budget)`, built only where need + the table fits the budget, `try_reserve_exact`, else values keep sharing slots.
- I1 (true): `elements_of` reserved a slice per element and `tagged_array` another per element, NULL or not, before the limit, and held both uncharged. 1490d23 RED (pg `array_preparation_within_its_limit`: 10,000 NULLs with and without one present element refused 53400 at 64kB, 100 NULLs and one present served, each call's measured Rust heap peak within the limit, both entry points). 3d93306 fix: `tagged_array(&pgrx::Array)` counts present elements and bytes in one pass, checks `held = present x 16` against the limit before reserving, `highlights_holding(.., held)` gives the engine `limit - held` and adds `held` to the noted heap and to a refusal's need; `elements_of` gone; output slots charged at 24 an element in `cost::tags` (56 before, for three vectors).
- I2 (true): a bound snippet's df lookup on a cold cache built the whole pending segment. aba58cd RED (`snippet_df_holds_no_pending_list`, 0/1k/10k pending rows, raw and analyzed, cold call heap within 64 KiB of the shortest). 2ea74f1 fix: `view::open_held` reads the cached pending parts without building; `pending::count_terms` streams one record at a time under capture. A cold call site re-streams per miss (no cache); the builder's cross-row limits aren't checked there.
- M1 (true): placeholders counted in both tags; only the opening tag is filled. 4716dba RED (`literal_closing_tag_charged_as_written`, the review's call at 64kB), 51104fb (the same placeholder in both tags, a pin), b976771 fix: count `$QUERY_PART`, `$QUERY_LABEL` and `$` in `begin` alone; both literal lengths stay.
- M2 (true): a convert= highlight converted up to three times (sizing, held placed bound, placement) and again for a refusal's DETAIL. 24638bd RED, then ed08cb4 bounded the converted length by CONVERT_BYTES = 4, a guessed ratio; reverted in b9c668b (second security review: two maps of about 2.25 each already make 5.06). bdc73bc sharpens the test (held one byte under its bound; refused under 1 KiB converts nothing).
  - Ruling (controller, citing the second and third security reviews): the target is a conversion-free upper bound charged before converting, then one conversion reused: per mode, the product over its maps of each map's largest value bytes over key bytes (an unmatched piece counts 1), proven by phase 2's scan of every dictionary entry, with a test failing if any entry or mode product passes the ratio in the code, multiplied with saturating_mul. No guessed constant, even for a while. Until the scan, the exact chunked count may stay on three conditions, met by the interim below. Cost if wrong: an unproven ratio lets a converted value pass the memory limit.
  - Interim, 3cba5ea tests and f286070 fix. Data shape: `type Size = (usize, u64, usize)`, computed once a call by `size_within` and passed through `within` and `highlights_of` (no recompute for a held value's placed bound); `Budget { bytes, then, stop: fn() -> bool }`, `Budget::NONE` never stops, Postgres passes `diag::engine_interrupt`; `convert_pieces(.., stop, ..) -> bool` polls before each chunk, `converted_len(.., stop) -> Option<u64>`, `Analyzer::tokenized_len_polled`; `heap_bound::opencc_work(bytes)` (convert_heap's OpenCC term) and a refusal before converting where that work alone passes the budget. Tests: `a_highlight_sizes_its_value_once` (at most 2 conversions, none refused; RED at 3), `a_conversions_length_within_one_chunks_work` (the count's peak <= opencc_work; a pin), tests/conversion.rs `a_conversions_count_polls_once_a_chunk` (RED by compilation). `a_highlight_converts_once` stays RED until phase 2 removes the count.
  - An alternative not taken (the review's own suggestion): convert each element into its map before the bound, each growth checked against the budget, tokenize that map, charge its measured length. Exact and one conversion with no scan, but it converts before the bound. The controller ruled for the ratio.
  - Refusal DETAIL: `FieldHighlighter::bound` counts the conversion unpolled on the refusal path (one chunk's work, outside the limit) until the ratio replaces the count.
- M3 (true): 519eebd RED (tests/parts.rs: a row numbers its parts without copying them; many distinct parts number in linear time, wall clock under 8x for 4P), 064d920 fix: `heap_bound::Parts { texts, ids }`, `Shape.numbered`, numbered once (linear scan to 16 parts, then a HashMap); `Walk` reads `ids` with a cursor.
- M4 (true, exact removal): 4ae4f4f: `read_meta_writing` (recovery state false, no `RecoveryInProgress()`) in `aminsert`; readers keep `read_meta`'s pre-read. Ruling: no test can see it; phase 2 measures case 25 and the insert phase. Cost if wrong: one extra call per inserted row stays.
- M5 (true, evidence): fr6-tools/m5-paired.sh, m5-ci.py, m5-cells.txt: randomized paired blocks for case 17 and mixed case 2 with isolation cells (full, nocalls, call1, calls_explicit, nopath, leaf1, leaf2; mixed2 full, plan_only, exec_only), a build-level t interval. Run: `python3 m5-ci.py selftest`, then `M5_HEAD=<head> M5_BASE=98eb1cb M5_K=6 M5_EPOCHS=4 M5_BLOCKS=3 M5_SEED=60612 M5_PORT=29766 M5_LIMIT=0.10 M5_CONF=0.95 M5_WORKLOADS="c17 mixed2" M5_DIR=<exp folder> sh m5-paired.sh fr6-m5` (K of 8-12 may be needed for power; 50-100 minutes).
- M6 (true): 0801428: the DETAIL holds before and during placement (fixed part, at least 24 MB a regular expression, or tokens and marks); HINT adds a simpler query; the error page, the highlight page and the README drop "can't run the server out of memory" and list what the limit doesn't cover (PostgreSQL's memory, dictionaries and per-site caches, Jieba's retained context, a bound snippet's one pending row, infallible small buffers); the engine doc stops claiming every growing buffer is fallible. Ruling: wording, no test.
- M7 (true): f8541df RED (bench/ab_tests: labels, lock, diag, keys), 23ecab1 fix: bench/ab_lib.sh; medians labelled `base <sha> V, head <sha> V, head vs base +x%`; a failure copies its log tail; analysis keys `N:percent-encoded-text`; AB_LOCK_SCOPE=run takes the bench lock before the first build. fr*-tools abtable.py/floor.py parse the old format; only `sh -n` checked.

### Phase 2 order

1. Builds, one at a time under the build lock; at each test commit its test fails (RED), at its fix commit it passes (GREEN): C1, slot table, C2, M3, M2 interim, M1, I1, I2, M7 (bench/ab_tests).
2. Scans under the lock (fr6-tools/c2-scans.sh: dictstats.py ipadic, kodic, cedict; jiebastats.py; nf_premises.py) and an OpenCC scan of every dictionary entry per mode. Each scanned value goes in with a test failing below it; `tokenizer_heap_within_its_charge` and the packaged tests pin the measured ones.
3. M2's target: the proven per-mode ratio replaces the count; `a_highlight_converts_once` GREEN at one conversion.
4. A/Bs against 98eb1cb as in round 5 (instruction counts; no regression), case 25 with M4, a converted-text A/B, then M5's protocol.
5. The full close, round 5's script.

Fix round 6: phase 1 done

### Phase 2: builds, RED/GREEN and scans

Phase 1's code compiled and passed in every feature set at 82fcba9 but for the expected RED (`a_highlight_converts_once`). Logs `fr6-p2a-*` (engine), `fr6-p2c-*` (M2 target), `fr6-p2d-*` (scans), `fr6-p2e-*` (pg).

- Fixups: a0164b5 (M7 diag.sh's helper overwrote the loop's `kind`); 48a7cc0, 5726544 (a failed test poisoned SERIAL for the rest of tests/parts.rs and tests/memory.rs); 95d9c96 (M2's tests measured without SERIAL); 32d1d92 (I2's `walk_records` page callback missing in pg's pending test helpers, so pg_test didn't compile); 9095dd3 (slot table: a refusal's DETAIL bound went through the remembered bounds with no budget and built the 112 KiB table; `FieldHighlighter::bound` now calls `Highlighter::bound`, remembering nothing; engine test `field_highlighter_refusal_bound_within_budget`, RED "peak 114688 of 65536"); ddc66f4 (pg/Cargo.lock gains lindera-dictionary).
- RED/GREEN (RED by reverting the fix, or at the test commit's tree where the revert conflicts; GREEN at HEAD):
  - C1 `folding_a_word_holds_no_run_of_marks`: RED at 8e03ccc "peak 422160 past its heap 60274".
  - Slot table `field_highlighter_slots_within_budget`: RED (revert a02af03) "peak 116894 of 65536".
  - C2 at 9a08b2b: `opencc_map_within_budget` RED "peak 38899345 past its heap 19922960"; `icu_runs_within_budget` RED "QuotaExceeded after a peak of 1012888"; `packaged_heap_within_their_charge` RED (convert=t2s, ICU); `lindera_nfkc_map_within_budget` and `jieba_lists_within_budget` pass there (no RED: the old bounds held those inputs). 385f3ba's `tokenizer_heap_within_its_charge` is a pin (old constants held every peak).
  - M3 (revert 064d920): "256 copies of a part made 271 allocations; of one, 16"; "16384 parts took 217.3ms; 4096 took 11.6ms".
  - M2: interim at 3cba5ea "held, a highlighter: 3 conversions", "refused: 1 conversions"; target b56f1ad RED (no `rounds`/`growth`/`tokenized_bound`; 2 conversions a call), dfbb084 GREEN: one conversion, `a_highlight_converts_once` passes.
  - M7 (revert 23ecab1): all four bench tests fail ("# median build_300000 b vs a", "build bench=free", ...).
  - I2 (revert 2ea74f1 with 32d1d92): "10000 filler rows: a cold call used 5811566 bytes of heap, 5797417 past the shortest list's".
  - M1 (revert b976771): "ERROR 53400: highlighting a document of 24 bytes would pass bitbm25.highlight_memory_limit (64 kB)".
  - I1 at 1490d23: "highlight of 10,000 NULLs at 64kB: ERROR 53400 ..., its heap peaked 330444 bytes past its start"; at 9c30ee7 still failed through the slot table (125,455), GREEN at 9095dd3.
  - M4: no test by ruling; the write-path tests pass.
- M2's target (f833635 scan tool, b56f1ad tests, dfbb084 fix). OpenCC (9dd99ec) runs per mode: s2t [st_phrases, st_characters]; t2s [ts_phrases, ts_characters]; s2tw ST then [tw_variants_phrases, tw_variants]; s2twp ST then [tw_phrases, tw_variants_phrases, tw_variants]; tw2s [tw_variants_rev, tw_variants_rev_phrases] then TS; tw2sp that, [tw_phrases_rev], TS. Each output byte is a copied character or part of a value replacing its key, so a round grows by at most max(1, worst value/key bytes). Scanned growth: t2s, s2t, tw2s, s2tw 4/3 (㑮 to 𫝈); s2twp 10/3 (ST x 外鍵 to 外部索引鍵, 5/2); tw2sp 28/9 (妥瑞症 to 抽動穢語綜合徵, 7/3, x TS). The runtime's embedded dictionary.json.zst holds the same entries as dicts/*.txt. `each_conversions_growth_holds_every_entry` reads every entry (via cargo metadata) and fails if an entry, a product or any key converted alone passes the code's growth (negative control: 85 entry, 112 runtime, 4 product violations). `tokenized_bound` = bytes x growth, rounded up, saturating. Removed: the interim count, `Budget::stop`, tests/conversion.rs, `opencc_work`. A 64 KiB value's bound grows 1.27x (t2s) to 3.10x (s2twp) over the exact count.
- OpenCC threads (145356f, ab14d01): opencc.rs:195 `PARALLEL_THRESHOLD = 5000` tests each round's input, which later rounds grow; `OPENCC_PIECE` = 2,142, derived at compile time from the rounds' growths (tw2sp's third round); a longer piece converts in parts cut at char boundaries. RED by compilation, GREEN `no_round_reaches_opencc_parallel_threshold`.
- Scans (c2-scans.sh, fixed in d94d405, cfb8041, aca6dc7; nf_premises.py 9bf9aa1): IPADIC starts 35 + 21 = 56, edges 53/3 a byte, details 9, reading 96; ko-dic 61 + 4 = 65, 64/3, 8, 51; CC-CEDICT 5 + 5 = 10, 4. JIEBA_PREFIX_WORDS 16 -> 7 as scanned (JIEBA_CUT_HEAP 751 -> 535). OpenCC's K' = 7, so OPENCC_CHUNK_HEAP 2,048 holds (9c30ee7, a compile-time assertion). nf: at most 3 nonstarters a scalar (2 under compatibility), 55 nonzero classes, against RUN = 32 (932b88f `run_premises`). 626bd46 `dictionary_values_at_least_scanned` fails one under any scan.
- Lindera's charge (36698a0): from the lattice, per character (488 bytes), per edge past a slot's 16 (a chunk's edges at most n E + n + 1, 3 x 20 bytes each), exact backtrace and matches, tokens at 3x, readings exact; `Lattice::shrink_to` before each later chunk so no slot carries edges between chunks (cuts unchanged; `chunks_tokenize_as_the_whole_text` passes in release). A full chunk is charged 58-63 MB (zh), 111-137 MB (ja), 126-147 MB (ko), was 2.06 GB; measured over charge ja 0.012-0.076, ko 0.005-0.077, zh 0.033-0.168. Largest Lindera document served at 1 GiB: ja 17.1 KB -> 12.16 MB, ko -> 13.81 MB, zh -> 12.21 MB (nfkc + reading 1.5 KB -> 7.6-8.7 MB).
- Review of 36698a0 (controller's check): readings charged once and the shrink hold in the pinned source. Its caveat, that details are reserved at max(the token's fields, the schema's custom field count) for known and unknown words: confirmed covered (708745a). IPADIC schema 13 fields, lexicon 13 columns, unk.def 11; ko-dic 12, 12, 12; so `details` 9 and 8 are the most for every row. dictstats.py now reports the max over known and unk.def rows.
- Checks: engine `cargo check --tests` 0 warnings in all six round-5 feature sets and the packaged set; clippy 97 warnings, all older than round 6. pg18 full check at 9095dd3 (logs/fr6-p2e-check18.log): pgrx 908 passed, 0 failed; isolation 9 of 9; TAP 1173 tests in 37 files, PASS.

### Phase 2: A/Bs against 98eb1cb (instructions; round 5's stages plus this round's case files fr6-ab-{c1,cjk-engine,cjk,i12}-cases.txt; build lock held around each whole A/B; private bench lock fr6-bench.lock; ports 29766/29767)

- Phase 2f, head 9095dd3 (tables logs/fr6-p2f-table-*.txt). Postgres stages all equal: highlight largest case 23 +0.184% (floor within), mixed case 2 +0.081%, held -0.068%, layout +0.048%, cjkpg -4.18%, i12 -0.27%. Engine stages found three real costs, confirmed by the same-path floor (byte-identical A/A copies at one path; fr6-p2f-table-efloor.txt): C1's fold +0.29% (analyze standard en), +0.46% (dense), +0.56% (ngram 2,4), +0.32% (edge_ngram 1,5); highlight dense `a OR q` +0.107%, `zz` +0.136%. Bisect: the analyze costs arrive at df29bc6 (C1's fix, fold_into's codegen); the highlight costs at f286070 + dfbb084 + 064d920 (carried sizes and the convert path inlined into place).
- M4 (no test; insert-phase A/B of aminsert's metapage read): +0.002% insert phase, full case D -0.008%, floor vs 98eb1cb +0.019%. Within.
- M5 under the old protocol (m5-paired.sh, one build directory a run): case 17 at K=8, E=16 gave D -0.085% [-0.137, -0.033]; mixed case 2 gave three narrow, mutually exclusive intervals (D from -0.34% to +0.32%) across runs of one contrast. Cause: every pair of a run shared one path, so the path's layout effect was common to all pairs and outside the interval. No old-protocol M5 result is used for a verdict; 4cd42f9 builds each pair at its own fresh path (selftest coverage 0.960 vs 0.070 over 300 synthetic runs).
- Phase 2g codegen fixes: 25bb836 (fold_into's non-ASCII paths out of line, `#[inline(never)] fold_wide`) and 4019f6f (no `Size` carried across placement; a held value re-sizes after placement, which converts nothing since dfbb084; `tokenized_bound` only under convert=). Same-path floor of 0ebad9b vs 98eb1cb (fr6-p2g-table-final.txt): the six costs now -0.14% (standard stem=english en), -0.82% (standard en), -1.12% (dense), -0.75% (ngram 2,4), -1.94% (edge_ngram), -0.90% (`a OR q` dense), -0.97% (`zz` dense). Largest over base in any engine case: `standard accents=preserve stem=french` fr +0.014% (SE 0.001%), under the 0.1% limit. Non-ASCII cases pay +0.3-0.6% against 9095dd3 for the out-of-line fold, and stay 10-29% faster than 98eb1cb. Tests after: default 554 passed, merge_memory 47, memory.rs packaged+oracle 22, lib packaged 231; 0 warnings in six feature sets.
- Phase 2h, head 4019f6f, every clean stage (916ddf8; tables logs/fr6-p2h-table-*.txt): every result equal. Postgres highlight 30 of 31 cases at or under +0.045% (case 25); case 17 (EXPLAIN of four bound calls, 8.3M instructions) +0.927% with overlapping ranges, M5's subject (the table first said +0.962%, recomputed from two-decimal medians; afea7a9 makes fr6-abtable.py take the harness's own percentage and regenerates every phase 2h table: largest shift 0.053 pp, no verdict changed); mixed largest -0.447% (case 2); held -0.643%; layout +0.046%; cjkpg -5.87%; i12 -0.232%. Engine: analysis largest -0.138%, rel -0.077%, stop -0.890%, cjkeng -6.01%, c1 +0.015% (fr, the +0.014% above). Overlap (logs/fr6-p2h-overlap.txt): highlight `final` OVERLAPPED another session's prove and held `final` went UNRECORDED (an 8 s window), so both reran as `final2`: highlight 0 cases over +0.1%, case 17 +0.054%; held -0.617%, clean. The final2 highlight window's one flag is the close's one-line head file at 16:53:08 (31 samples, none busy, build lock held).
- M5, phase 2h (head 4019f6f; code after it changes only comments). The restart killed r1 (logs/m5-fr6-p2h-r1-20261221-152510.log: 8 builds, 0 measurements, "Terminated: 15"): kept as a record, no numbers used; rerun as r1b, seed 61221, K=8, each pair at its own path.
  - Ruling (coordinator, 15:55, while r1b built its first pair; replaces e6ebb6e's three runs): sequential, stop at the first conclusive answer. (b) r1b's c17 interval excludes 0 with the head slower: a regression, fixed, no r2/r3. (a) it includes 0 and the spread between layouts (max - min of the 8 pair differences) is at least 0.96%, 916ddf8's difference (the rounded figure; the harness's is 0.927%, and r1b's spread is under both): a layout artifact, no r2/r3. (c) it includes 0, spread under 0.96%, upper end at or over +0.5%: r2 and r3, pooled. Includes 0, spread under 0.96%, upper end under +0.5%: conclusive, stop. Reported beside it: the pre-registered +0.1% decision and mixed case 2's D. Cost if wrong: if r1b's 8 layouts are unrepresentative, an artifact is called that a dedicated-machine gate catches later.
  - r1b result (logs/m5-fr6-p2h-r1b-20261221-155307.log; 8 distinct paths, 8 distinct __text hashes a side, every result equal): c17 full D = +0.063%, sd 0.248 pp, 95% interval [-0.145%, +0.270%], spread 0.801 pp (D_k -0.452, +0.100, +0.077, -0.084, +0.349, +0.305, +0.105, +0.102). Under the ruling: not (b) (the interval includes 0), not (a) (spread under 0.96), upper end under +0.5%: conclusive, no slowdown of 0.5% or more; r2 and r3 not run. The pre-registered +0.1% decision FAILS (upper end +0.270%): a cost between 0.1% and 0.27% on this 8.3M-instruction EXPLAIN is not ruled out. Mixed case 2, same run: D = -0.283%, sd 0.180, [-0.434%, -0.132%], PASS.
  - Diagnostic cell c17 nocalls (the same EXPLAIN, no highlight calls): +0.554% [+0.124%, +0.984%], one of ten cells, not a deciding cell. Its in-planner stages explain +0.070%; full contains nocalls' work and sits at +0.063%. Read as layout, not shown to be: a planner-path cost offset by faster highlight planning would look the same. Cost if wrong: about 0.5% of a plain bitbm25 query's planning (tens of thousands of instructions a plan), invisible in every executing case.
  - Overlap: the load logger orphaned by the restart (95842) failed every write from 15:49:13 ("Operation not permitted"), so r1b's window (16:27-16:36) is UNRECORDED by load.log. The helper held the build lock through r1b, and no file under /Volumes/ExternalData/exp or repos (depth 7) but its two logs was written in that window; load average 4.92 at the start (the builds' tail), 3.28 at the end. A fresh logger (33079) runs now.

### Phase 2i: the planning cost r1b's diagnostic cell showed

- Ruling (coordinator, after r1b): case 17 is settled at no slowdown of 0.5% or more, but the owner's bar is none; c17 nocalls' +0.554% [+0.124%, +0.984%] is evidence of a real cost on a plain bitbm25 query's planning and is settled now: read the code, fix a per-call cost with a test and re-measure nocalls and case 17 planner-only (a fresh path a pair) until each upper end is under +0.1%, or report the cost; call it layout only if an A/B with enough pairs clears +0.1%. Measurements after the close, under the shared lock.
- Finding (r1b's own in-hook stage counts, bitbm25.debug_timing, median a plan, seq 2-4): the planner hook costs +2.2K instructions a plan for nocalls (+0.5% of its 435K), positive in all 8 pairs (+642 to +8,061), so code, not layout. By stage: check +172 and desc +161, each holding exactly one metapage read and nothing else changed; choose +622 (four reads: `field_settings` twice a leaf); estimate +633 (`cost::estimate`'s read and `segments`'); paths +801. Outside the hook, `cost::selectivity` reads the metapage once a leaf. One `read_meta` costs about +160 instructions over 98eb1cb: since rounds 2-5 it calls `recovery_in_progress()`, a pgrx-guarded `pg_sys::RecoveryInProgress()` (sigsetjmp, thread check, exception stack swap), on every read. About 12 reads a plan, so about +2K of nocalls' 1.16M a statement (+0.17%), about +1.6K of case 17's 2.82M (+0.06%).
- The rest of the planning path from 98eb1cb to 4019f6f: `bind_on`/`bind_key` (fixes-fr2) replaces the key-matching loops: for a text key it tests opcintype and calls `match_index_to_operand` as often as before. For a jsonb path it builds the path's Vec<String> on every `leaf_matches` and `field_settings`: mixed2 plan_only's choose stage +6.5K a plan in all 8 pairs, offset there by a -26.5% plan overall (no case slower); not changed in this phase. `read_descriptor` and `read_manifest` take the recovery flag from `Meta` (no call). Query text analysis, C1's normalizer and fold_into do not run on a timed plan (selectivity's statistics cache hits; the hook's build stage, which parses the query, is -14 to +52).
- Fix: `recovery_in_progress()` asks Postgres until it says recovery is over, then answers false without a call (a backend never sees recovery resume; Postgres's own `LocalRecoveryInProgress` caches the same). Test `plan_tests::planning_again_reads_no_recovery_state`: ten plans of case 17's WHERE after the first make no `RecoveryInProgress()` call (a test counter in test builds).
- Planner-only A/B (a711b01: fr6-plan-cells.txt, fr6i-plan.sh): K=8, epochs 8, a fresh path a pair, against 98eb1cb; deciding cells full50 and nocalls50 (each EXPLAIN 50 times in a DO block, 150 plans a window), both upper ends at or under +0.1% to pass; diagnostic: full and nocalls as r1b measured them, nopath50. If a deciding cell's interval is only too wide (D at or under 0), a second independent run (new seed) is pooled; if D is over 0, the cost is reported with its numbers.
- Close incident (16:47-16:53): editing fr6-close.sh while the close's shell ran it changed the bytes that shell would read after its engine block (sh reads its script as it goes; the edit was reverted, but the running shell held the edited file). The shell (52245) was stopped after engine-test (rc=0, 7dc4ede) with merge-memory running; merge-memory ran on to its end, and the rest restarted from the committed script (5b8e048: FR6_CLOSE_SKIP="engine-test merge-memory", pid 43125, logs/fr6-close-driver2.log). The script now says not to edit it while a close runs. Code was unchanged throughout (only this directory's files changed).
- fr6i-chain.sh (25261fc, pid 45027) waits for the close, then makes the test commit and its RED, the fix commit and its GREEN, runs the planner-only A/B r1 (seed 61224) of the fix against 98eb1cb, and the Postgres part of the close and the warnings again on the fix (logs/fr6-close2-*). Its log: logs/fr6-p2i-chain.log.
- Close check18 (logs/fr6-close-check18.log, 17:03): pgrx 908 passed, 0 failed (its own cluster, valid); isolation and installcheck INVALID. The pgrx-wp servers on 29717 (pid 19039) and 29718 (pid 54010) were started under the Claude Code process that exited about 15:49, and macOS denied them the external volume from then on ("could not open file global/1262: Operation not permitted" each second in 17.log and 18.log), as it did the load logger. Isolation hung 25 minutes on DROP DATABASE; the coordinator killed both servers (SIGKILL; SIGQUIT ignored) and removed their postmaster.pid files, and check.sh's `cargo pgrx start` starts fresh ones from the current process tree (check17 did, pid 64074). Every isolation or installcheck result on 29717/29718 between 15:49 and 17:45 is invalid; TAP and pgrx pg_tests start their own clusters. check18 reruns in close2 (the chain's step 4, on the fix), which counts as the close's check18.
- Test and fix: 7afc918 (test) RED: "ten plans after the first asked for the recovery state", left 110, right 0 (11 guarded calls a plan); 5f44251 (fix) GREEN, 1 passed (logs/fr6-p2i-red.log, fr6-p2i-green.log).
- Planner-only A/B r1, 5f44251 against 98eb1cb (logs/m5-fr6-p2i-r1-20261221-181157.log; 8 pairs in 8 directories, 8 distinct __text hashes a side, results equal, order effect +0.002%): NOT CLEARED.
  - full50 (case 17, 150 plans a window) DECIDES: D = -0.077%, sd 0.027 pp, [-0.100%, -0.055%], PASS: case 17 is now faster than 98eb1cb.
  - nocalls50 DECIDES: D = +0.079%, sd 0.051 pp, [+0.037%, +0.122%], FAIL; 7 of 8 pairs positive. A cost of about 670 instructions a plan (843K a plan) is left, and the interval excludes 0, so it is code, not noise: by the pre-registration it is reported, not pooled.
  - nopath50 (no condition on the index) diagnostic: +0.033% [+0.011%, +0.054%], about 130 instructions a plan, so about 540 of nocalls' 670 come with its conditions. Single statements: full -0.035% [-0.252%, +0.182%], nocalls +0.062% [-0.398%, +0.523%] (r1b's noise; the x50 forms cut the per-pair sd from 0.25-0.55 pp to 0.03-0.05 pp).
- Close2 on 5f44251 (logs/fr6-close2-*; 0 tracked changes start to end): check18 pgrx 909 passed, 0 failed; isolation 9 of 9; TAP 1173 tests in 37 files, PASS (the close's check18); check17 pgrx 907 passed, isolation 9 of 9, TAP 1173 in 37, PASS; warnings engine 0 in all six sets and 0 in the packaged set, pg 11, 10, 11, 24, 11, 11, 11 and 11 with --tests. The first close's check17 (7163313, fresh server) also passed: 906, 9 of 9, 1173 PASS. Engine tests (unchanged since 0ebad9b; the fix is pg only): 554 passed, 1 ignored; merge_memory 47; packaged memory.rs 22; packaged lib 231.
- Localizing the rest (b70ca87: fr6-loc-cells.txt, K=3, epochs 4, seed 61225, pid 76288): each piece of case 17's WHERE as 50 EXPLAINs (leaf1, leaf2, nocalls, tag alone, nopath) and nocalls under bitbm25.debug_timing for the hook's stages.
- 161484e: testing.rs's recovery-read counter only in pg_test builds (7afc918 had put three dead-code warnings into injection_points builds: 24 against round 5's 21).
- What is left of nocalls50, read from the code and the A/B's own libraries (localization run's pair 1, 98eb1cb and 5f44251 built at one path; llvm-objdump): r1b's in-hook stage deltas (choose +622, check +128, desc +147, build +225, estimate +524, paths +74; sum +1723) are the eleven guarded RecoveryInProgress() calls at about 157 each, which 5f44251 removed. In 5f44251 every metapage read still costs about 50 instructions more than 98eb1cb's read_meta: read_meta_as builds `Meta { read_in_recovery, ..decode(..) }`, a 22-instruction copy of the whole struct, and read_meta, with recovery_in_progress's guarded call inlined, saves and restores six register pairs around its call to read_meta_as even when recovery is known over (about 25). Eleven reads a plan: about 550 of nocalls50's 670 instructions a plan; one read in filter_only_paths: about 50 of nopath50's 130. The rest (about 120 and 80) is spread over changed inlining (bind_on is 2,024 bytes against leaf_matches' 1,588; filter_only_paths +264, choose_index +988), not one call.
- Fix (fr6i-chain2.sh, pid 83687, after the localization run): decode takes the flag and builds Meta in place; recovery_in_progress is #[inline(always)] down to a load and a branch, its ask in a #[cold] ask_recovery. Then the recovery tests (planning_again_reads_no_recovery_state, block_access_tests), the planner-only A/B r2 (fr6-plan-cells.txt, K=8, epochs 8, seed 61226) and the Postgres close and warnings again (logs/fr6-close3-*). No new test: the change keeps every answer, and the A/B is its test.
- Localization run (logs/m5-fr6-p2i-loc-20261221-201422.log, 5f44251 against 98eb1cb, K=3, epochs 4; its verdict decides nothing): per plan, median of each pair, nocalls50 +239, +412, +366 (D +0.070% [-0.044%, +0.183%]); leaf2_50 (title and body ==>) +531, +404, +831; leaf1_50 (body ==>) +756, +225, -1; tag50 (the keyword filter alone, a filter-only path) +254, +71, +477; nopath50 -136, +3, +98 (D -0.013% [-0.065%, +0.039%], where r1's K=8 had +0.033% [+0.011%, +0.054%]). In-hook stages of nocalls, cumulative to multi, per pair: -152, -146, +1340. So the build pair moves a plan by several hundred instructions either way (the in-hook range of one side alone is 10K over a plan's seq 2-4), and K=3 can't split the rest between the hook and the statement around it; it does show a cost wherever a bitbm25 path is planned (tag50, leaf1, leaf2, nocalls) and none without one (nopath), as eleven reads of about 50 instructions each predict. The A/B r2 (K=8) of the fix decides.
- Second fix b88419b (chain2): compile check 11 warning lines per set, as before; GREEN planning_again_reads_no_recovery_state 1 passed; block_access_tests 12 passed (logs/fr6-p2i-check2.log, fr6-p2i-green2.log, fr6-p2i-blocks2.log). The A/B r2's own head library (pair 1) confirms the code: read_meta, when recovery is known over, is six instructions (load, branch, a tail call to read_meta_as), and read_meta_as is 644 bytes against 98eb1cb's read_meta's 640, with no copy of the struct: a metapage read costs about 6 instructions more than at 98eb1cb, about 66 a plan of case 17's WHERE, where 5f44251's cost about 550.
- Stall during r2 (coordinator, 12-22): the machine made almost no progress from about 20:55 on 12-21 to about 01:25 on 12-22 (asleep, likely lid closed). r2's log then held 5 builds and no measurement: its pairs are all built before any is measured (the k=3 base build straddled the stall and finished after it), so no timed window of r2 overlaps that period and none is thrown out. From 01:47 a heartbeat (logs/fr6-p2i-heartbeat.log, one timestamp every 20 s, pid 60936) records whether the machine sleeps again; any gap over 60 s inside r2's measurement phase throws out and reruns the pairs measured across it. A keep-awake hold for the session was refused by auto mode; a closed lid sleeps through one anyway.
- Planner-only A/B r2, b88419b against 98eb1cb (logs/m5-fr6-p2i-r2-20261221-204303.log; 8 pairs, 1920 measurements, measured 02:18-02:26 on 12-22, no heartbeat gap over 22 s): M5 VERDICT NOT CLEARED. full50 D -0.105% [-0.217%, +0.008%] PASS; nocalls50 D +0.119% [-0.064%, +0.302%] FAIL; nopath50 -0.115% [-0.282%, +0.052%]. The run is contaminated: the 5-minute load average was about 15 during its measurements (another session's iOS Simulator was running, not under the build lock), and each window's tail grew to max/median +2.8% (full50 base-1) and +8.3% (nocalls50 base-1) against r1's +0.13% and +0.43%, with the per-pair sd four to eight times r1's. The minima are what extra kernel work can't lower; by them (diagnostic only, not the pre-registered estimator) nocalls50 went from r1's +0.092% [+0.058%, +0.126%] to r2's +0.043% [+0.014%, +0.072%], about 420 instructions a plan less, as the disassembly predicted (about 480); full50 -0.042% to -0.125%; nopath50 +0.015% to +0.010%.
- Ruling: r2's verdict is not taken; r2b reruns it unchanged (same seed and cells, fresh builds) once close3 has ended and the 5-minute load average is under 4 (fr6i-r2b.sh), and decides by the pre-registered mean as r1 did. The heartbeat now logs the load average too (pid 47556). Cost if wrong: one more hour of builds; the minima already put the fix's residual under +0.1% if the contamination is only additive.
- Coordinator's ruling on r2b (12-22): keep the gate, no start at the present load; also no build-lock job running when r2b measures; no start more than 4 hours after close3 ends, else report the load history and its processes by name; r2's minima are a diagnostic, not a pass. Done in fr6i-r2b.sh: the start waits for a 5-minute load average under 4 and a free lock (lockf -k -t 0); fr6i-plan.sh then holds the lock across builds and measurements, so no other build-lock job runs while it measures; before measuring, m5-paired.sh (new, opt-in M5_QUIET_LOAD=4) waits, the lock held, up to 20 minutes for that load again (our own builds' load decays in minutes; r1 started measuring at 3.66 6.13 12.95, r2 at 12.44 15.56 22.34), and refuses the run otherwise, which fr6i-r2b.sh retries from its start gate until the 4-hour cap. Every 10 minutes of waiting it logs the load and the six busiest processes by name. At 02:40 the busiest were five node processes near 100% each, and the Simulator's; neither is ours, and neither is touched.
- Reboot (12-22 02:51; coordinator): the heartbeat logged load averages of 141 and 109 at 02:49 and 02:50, then the machine rebooted and every process died: close3 (its check18 log stops at 02:50: invalid, as is all of close3), the r2b gate script and the heartbeat. Nothing ran for about 12.7 hours. After it: tree clean at 84c844e; the bench folder held no run (no stale fr6 cluster on 29766/29767); nothing listens on 29717/29718; the coordinator removed pgrx-wp's stale postmaster.pid files.
- Restart (15:40, coordinator's ruling): the heartbeat again (pid 33845); close3 from the start as close3b (fr6i-close3b.sh: check18, check17, warnings, warn-pkg; logs/fr6-close3b-*), each step waiting for a 5-minute load average under 8 before it starts (fr6-close.sh FR6_LOAD_GATE, new, opt-in); then r2b with its gates (load under 4, a free lock, the quiet gate before measuring, no start more than 4 hours after close3b ends). The load at 15:34 was 19.03 27.32 59.21 (another project's local CI), so both wait.

## Fix round 7

Brief: fr7-brief.md (Codex's re-check of round 6, /Volumes/ExternalData/esd-logs/fixes-codex-recheck4.log: NOT ALIGNED; open C2, I1, I2, M2, M4, M6, M7 and a new short-slot finding; M5 is the controller's, r2b). Round start bcdc3b9.

### C2: the premise, per tokenizer

- The premise (failed two re-checks): a static bound for a third-party tokenizer's heap can be derived from the input's size. Both failures took figures from estimates (a full chunk's scratch divided by 4,000; "1.5 times its most" for a list reserved at half its most) and left out per-call fixed costs (Jieba's DAG for an empty element). Decision: a proof from the pinned source is achievable for all three. Method: every allocation on the call's path, from the pinned crate's source, each list at its own growth policy, fixed costs included; nothing is refused before the tokenizer and nothing is reimplemented.
- Growth lemma (`heap_bound::vec_peak`, `vec_kept`): std's `RawVec::grow_amortized` grows to max(2 cap, required, its least capacity <= 8) and a move holds old and new, so a vector reserved at c0 whose length stays <= n holds at most max(c0, 3n + 8) items at once and keeps at most max(c0, 2n + 8). The tests' counting allocator has no realloc, so a move counts old plus new, as the lemma does.
- Jieba (jieba-rs 0.10.3): achievable, proved. `jieba_cut` (lib.rs:815-876, 724-794, 581-635; sparse_dag.rs:69-103): words (&str), tokens (48 B) and route ((f64, usize), l + 1) reserved at l/2; DAG edges (u64) reserved at clamp(4 l/2, 32, 4M), at most (K + 1) a character with K = 7 prefix words (scanned, exact); starts (usize) filled at l/2 + 1; touched starts reserved at 32. At l = 0 the DAG alone reserves 520 B (the re-check's overflow). `jieba_hmm` (hmm.rs:143-174, thread-kept): (usize, char) C, f64 4C, a byte 4C, a byte C. Search mode (lib.rs:953-1013): the HMM context, the engine's kept default cut (vec_kept), then max(a second cut, its kept tokens + the search tokens reserved at the cut's count, at most 2 a character + a word's char offsets). RE_SKIP's lazy-DFA cache is kept with the thread (capped at 2 MiB a direction by `regex`), outside the call, documented.
- OpenCC (opencc-jieba-rs 9dd99ec): achievable, proved. `opencc_heap` (opencc.rs:1646-1690, 1713-1778, 2821-2934, 1412-1443, 31-66; jieba_rs/mod.rs:71-107, 957-961): the chunk's cut (ranges 16 B, tokens 48 B, pieces as String 24 B, each vec_peak, plus c bytes), then per piece each round's ranges, output reserved at I and grown to I times the round's growth, and the previous round's output (kept); the thread's retained Jieba scratch at the longest round input L: 303L + 496 at its peak (202 a character kept). At most, over every chunk of c <= 4,000 bytes (the ceilings included): 568c + 1200 (t2s, s2t, tw2s), 669c + 1402 (s2tw, s2twp), 972c + 1402 (tw2sp). M2's whole pieces (below) keep p <= c = 4,000.
- ICU4X (icu_segmenter 2.3.0, icu_segmenter_data 2.3.0): achievable, proved. `new_auto`: cjdict for Han and Hiragana, LSTM code-point models for Thai, Lao, Khmer, Burmese, hunits 27 each (fr7-tools/icu_heap_scan.py, logs/fr7-icu-scan.log; the least complex-property character is U+0E01, 3 bytes). Peak: the run's copy 3B + 8, breaks 8 (3C + 8), embedding ids 2 (3c + 8), backward hidden states 4h a character, 3 x 4h and 16h once: 49 B a byte + 844 (`ICU_HEAP`, `ICU_FIXED`, with a const assert on 4h/3).
- Charge changes: ngram's map 75n -> 75n + 200 (each list's vec_peak); convert's copy and map bytes + 75 text -> max(bytes, 3 text + 8) + 72 text + 192; the guessed OPENCC_CHUNK_HEAP, JIEBA_CUT_HEAP, JIEBA_SEARCH_HEAP removed; edge_ngram's word ends, reserved at min(max, 64) words of 8 bytes on every call (99d469e, found by this round's own empty-element test).

### Verdicts, fixes and tests

- C2 (true). 9f10904 RED (tests/memory.rs: `empty_elements_within_budget`, 4,096 empty elements for every packaged form at 64 KiB and at its own bound; packaged cases at each proof's worst list: a token a byte over an odd length, prefix words at every character, one HMM run, 1,333 U+34C6 and 714 U+3400 + U+3401 under conversion). Fix: the proved charges above.
- New, short slots (true). be5b1cb RED (`field_highlighter_slots_within_later_charges`: the review's sequence, a 67-byte nonmatch then "a b", 30,000 bytes a mark later, 128 KiB). Fix: the 1,024-slot table (114,688 B) is built after the highlight that displaced, only where it fits the budget past the heap the call reports (marks and later charges included), and added to that heap. Ruling: no budget is reduced for the table, so no call is refused because a cache was built (output unchanged). Cost if wrong: none to output; a site whose budget is tight never builds its table, and short values keep sharing 64 slots.
- M2 (true). fc87d8e RED (cjk `a_piece_converts_whole`: t2s spans 0..2145, s2tw 1,333 U+34C6 0..3999 and each its own conversion). Fix: each piece converts whole, as at 98eb1cb, on a one-thread rayon pool of the calling thread (`serial_rayon`: rayon-core 1.13.0 registry.rs:295-310 starts no thread; current_num_threads() is 1, so `use_parallel` is false; the serial output equals the parallel, opencc.rs:1412-1444). Guard: tests/opencc_threads.rs (rayon's global pool still unbuilt after converting rounds past 5,000 bytes). Cost if wrong: a thread-local registry a backend (leaked at exit).
- I1 (true). 8625c20 RED (pg `array_preparation_within_its_limit`: `array_fill(''::text, ARRAY[4096])` at 64 kB). Fix: the slices and the output's fixed part (`cost::tags`' slots) checked together before either is reserved; the DETAIL names both.
- I2 (true, ruling). The df lookup's index-dependent memory (manifest, parts list, pending rows one at a time: one row's stored text, fields and analysis) is read as a search for those terms reads it, once a term at a call site, and is documented as outside the limit (the error page says exactly what). Fixed: count_terms added every term's flag to df for every row (O(rows x terms)); now only the terms the row marked (`Holds::marked`), charged per term (+9 B). Ruling: a raw converted pending row converts twice (position bound, then tokenize), as the insert path does. Cost if wrong: a 128 KiB pending row passes a 64 kB setting outside it, as documented.
- M4 (true). Test `an_insert_checks_no_recovery_state` with a pg_test counter of every `recovery_in_progress()` call (the cold-ask counter can't see a cached answer). RED impossible at its commit: round 6's fix is in; negative control instead (am.rs back to `read_meta` in a snapshot).
- M6 (true). The DETAIL, the GUC's short and long descriptions, the limit's doc, highlight.md and pg/README.md: the regex claim (the largest pattern, once: patterns are tested one at a time), the refusal (the bound for a single token, a most of none charged as one token), "may use" -> "may count", and what outlives a call (Jieba at most 106 B a character, conversion 202 B a byte, RE_SKIP's cache, the rayon pool).
- M7 (true). dc157f9 RED (bench/ab_tests/exit.sh: a timed run exiting 3 under `set -e`; pg_ab's release order), eb703ef fix: each timed capture `|| refuse` with its status; pg_ab stops its servers before it releases the bench lock. RED logs/fr7-m7-red.log (FAIL on all three paths), GREEN logs/fr7-m7-green.log, logs/fr7-m7-green-all.log (every ab_test PASS).

### RED (8625c20: every test commit of the round, no fix; fr7-tools/fr7-red.sh, each in a copy of the tree, fr7-at.sh)

- C2: `empty_elements_within_budget` FAILED (logs/fr7-red-memory.log): 4,096 empty elements at 64 KiB admitted with peak 66,056 past the heap 65,536 for jieba, jieba search_mode=off and jieba convert=t2s (the DAG's 520 B), and 65,568 for edge_ngram ngram=2,4 (its word ends' reservation, 4 x 8 B, for an element of no byte: the same root, an uncharged fixed cost; closed at 99d469e, below). `packaged_heap_within_their_charge` and `tokenizer_heap_within_its_charge` passed with the old constants (guesses above these cases' peaks; the overflow was the fixed cost).
- New: `field_highlighter_slots_within_later_charges` FAILED: the 3-byte value after the 67-byte one peaked at 115,696 with heap 93,408 (per mark 90,000) and 3,408 (per mark 0): the table was built inside the call and counted nowhere.
- M2: `a_piece_converts_whole` FAILED (logs/fr7-red-cjk.log): t2s spans 0..2142 .. 2142..2145.
- I1: `array_preparation_within_its_limit` FAILED (logs/fr7-red-i1.log): 4,096 empty strings at 64 kB refused with 53400 after the call's heap peaked 76,239 bytes (`highlight_bound` 76,192) past its start.

### Fix commits and GREEN (each at its own commit, in a copy of its tree; fr7-tools/fr7-green.sh, logs/fr7-green*.log)

- c4a7e87 C2 (the proofs): Jieba's three forms pass `empty_elements_within_budget`; edge_ngram still fails (65,568 past 65,536: logs/fr7-green-c2-memory.log), so the fix was incomplete: edge_ngram is its own tokenizer (`Tokenizer::EdgeNgram`), whose word ends are reserved at min(max, 64) on every call (analysis/ngram.rs:117), an element of no byte too, and the charge gave it 0. heap_bound's unit tests pass (logs/fr7-green-c2-lib.log).
- 99d469e C2 follow-up: `edge_ends` charges that reservation (8 max bytes to 64, its growth past). GREEN: the memory binary passes whole, 24 of 24 (logs/fr7-green-c2b-memory.log); edge_ngram's 4,096 empty elements now bound at 65,568, admitted there at a peak of 65,568, and refused at 65,536 before allocating. heap_bound's unit tests pass (logs/fr7-green-c2b-lib.log).
- 8e68028 New: `field_highlighter_slots_within_later_charges` passes; the memory binary's one failure there is edge_ngram's (logs/fr7-green-new-memory.log).
- 1adadd0 M2: `a_piece_converts_whole` passes (logs/fr7-green-m2-lib.log), tests/opencc_threads.rs passes (logs/fr7-green-m2-threads.log); the memory binary's one failure is edge_ngram's.
- 9b57cee I1: passes, 1 of 1 (logs/fr7-green-i1-array_preparation_within_its_limit.log).
- eba58a1 I2: `snippet_df_holds_no_pending_list` passes (logs/fr7-green-i2-snippet_df.log).
- b9a6aeb M6, e1319ea M6 follow-up: the page listed Jieba's regular-expression cache with the scratch a call counts; no call counts it. The page now keeps the regular expressions' search caches (a `regex` tokenizer's too, which it had not named) apart, outside every call, sized by the expression, not the text (lazy DFA caches capped at 2 MiB a direction); Jieba's context and the conversion scratch stay counted whole by each call. Ruling: a `regex` tokenizer's cache is documented, not charged. Cost if wrong: a call site's first regex-tokenized highlight allocates its caches (a few MiB at most, by the expression) outside the limit.
- 3c26a2c M4: passes at its commit (logs/fr7-green-m4-an_insert_checks_no_recovery_state.log).

Tokenizer peak over its charge (`tokenizer_heap_within_its_charge`, the largest of each form's texts), at 8625c20 (old charges) and c4a7e87 (the proofs): every form stays under 1, and the proven charges sit closer to the peaks.

| form | old | proven |
|---|---|---|
| jieba (search) | 0.293 | 0.375 |
| jieba search_mode=off | 0.336 | 0.282 |
| convert=t2s | 0.185 | 0.338 |
| convert=s2twp | 0.185 | 0.320 |
| convert=tw2sp | 0.185 | 0.276 |
| icu | 0.252 | 0.822 |
| lindera (all forms) | unchanged | unchanged |

### close3b's check17: t/053_pending_parts.pl's timeout (the controller's question)

Verdict: slow under load. No hang, and no slowdown in this block from round 6's code (the baseline comparison is below).

Evidence (logs/fr7-053/: close3b's two logs, user name redacted; my runs' regress and server logs):
- The failing statement was the last block's reuse count, issued 16:45:11. At 16:48:12 the TAP timer fired and the node got an immediate shutdown. The server logs no error before it and no statement after it, so the count was still running when it was killed.
- 053 was the only TAP file still running. Every other file's logs in close3b's tmp_check end by 16:43, so check17 itself added one backend's load.
- The load came from outside (logs/fr6-p2i-heartbeat.log, 10 CPUs: 4 performance and 6 efficiency cores). The 1-minute average was 10-11 from 16:43 to 16:46:18. It then spiked: 25 at 16:46:38, 79 at 16:47:03 and 102 at 16:47:23, and it was still 61-72 through 16:48:43. The heartbeat's own 20 s interval stretched to 25 s.
- That run was already slow before the count began. Its fresh reference (ref0) took 123.1 s against 64-77 s in passing runs, and its insert took 24.9 s against 10-18 s. In passing runs the count takes 64-82 s on 17 and 64-66 s on 18 (fr7-tools/fr7-053-times.py over every logged run: 12-16 g4, 12-19 close17/audit18/run18a, 12-20 run17a/b/run18b, 12-21 wp, 12-22 upgrade).
- Charging the count the rate ref0 showed under the same load (about 0.55 of quiet) gives 87 s at load 11, about 48 s of quiet work. The next 94 s ran at a 1-minute load of 25 to 102, about 10-20 s of quiet work if the rate falls as 11/load. That totals 57-67 s of the 67 s the count's backend spends quiet (below), so it misses 180 s by a margin the spike alone explains.
- The block has no second actor: one session counts over a table only it wrote, with no injection point attached and autovacuum off, on deterministic data (`test_entropy_text`). A wait or spin in it would recur every run, not once in 29 (21 logged passes, close3b's check18, and the six repetitions below).
- Six repetitions of the block at c3e913b on 17 (fr7-tools/fr7_053_block.pl through fr7-053.sh under the load gate of 8, timer 900 s, a backend stack sample past 240 s) all pass (logs/fr7-053-r1.log, logs/fr7-053/regress_log_fr7_053_block-c3e913b). No rep reached the sampler. The count's wall time tracks its backend's CPU time, so it computes and does not wait:

| rep | load before -> after (1/5/15 min) | ref0 s | count wall s | count backend CPU s | ref1 s |
|---|---|---|---|---|---|
| 1 | 7.1 8.5 9.8 -> 22.1 11.9 10.8 | 72.9 | 109.6 | 92.8 | 121.4 |
| 2 | 13.5 16.4 13.4 -> 9.3 14.5 12.9 | 89.5 | 67.7 | 67.3 | 65.7 |
| 3 | 5.7 11.0 11.8 -> 9.4 10.9 11.6 | 67.1 | 76.6 | 75.0 | 71.5 |
| 4 | 15.8 11.4 11.6 -> 25.2 15.7 13.3 | 88.2 | 107.2 | 95.4 | 89.1 |
| 5 | 11.9 17.8 15.0 -> 8.2 15.4 14.3 | 65.5 | 70.3 | 67.9 | 133.9 (under a spike to 50) |
| 6 | 30.2 37.2 25.3 -> 15.5 31.0 24.0 | 103.0 | 75.7 | 74.5 | 86.5 |

  Even CPU time rises with load, from 67 s to 95 s, as the scheduler moves the backend to efficiency cores. Wall time is 1.01-1.18 times the CPU time.
- No slowdown in this block from round 6's code: three repetitions at 98eb1cb, the round's speed baseline, ran under the same gate (logs/fr7-053-base.log, logs/fr7-053/regress_log_fr7_053_block-98eb1cb). The count's backend CPU time is the same on both sides: 68.1 and 70.8 s quiet at 98eb1cb against 67.3-75.0 s at c3e913b. 98eb1cb's first repetition ran into a spike from outside the test (1-minute load 80) and took 138.6 s of wall time for 97.5 s of CPU, which is close to close3b's case at a smaller scale:

| rep | load before -> after | ref0 s | count wall s | count backend CPU s | ref1 s |
|---|---|---|---|---|---|
| 1 | 6.6 7.1 12.0 -> 80.0 29.6 19.8 | 68.7 | 138.6 | 97.5 | 129.4 |
| 2 | 17.2 26.6 21.2 -> 11.1 22.8 20.2 | 80.6 | 68.9 | 68.1 | 69.7 |
| 3 | 8.0 16.8 18.1 -> 7.5 14.7 17.2 | 66.8 | 73.6 | 70.8 | 68.4 |

  The spikes come from node processes outside these worktrees. They recurred at 20:17 (to 50) and 20:40 (to 77) during these runs, as at 16:47 in close3b's.
- Ruling: the 180 s timer and the test stay as they are. The timer leaves 2.7 times the count's quiet time. The coordinator's condition for changing it was a query shown making progress with load alone explaining the time, and that holds here. But the failure needed an outside spike to 100 on a shared laptop, and a longer timer would hide a real slowdown in this block. Cost if wrong: another loaded close loses 053 the same way and has to be run again.

### Negative controls

- M4 (fr7-tools/fr7-m4ctl.sh: 3c26a2c with the insert path's `read_meta_writing` put back to `read_meta`): the test FAILS, "100 inserted rows checked the recovery state" (logs/fr7-m4ctl.log), so it sees the check it guards.
- M2 (fr7-tools/fr7-m2ctl.sh: 1adadd0 with the `serial_rayon()` call removed): tests/opencc_threads.rs FAILS, "a conversion built rayon's global pool" (logs/fr7-m2ctl.log), so it sees the pool it guards.

### The close's first attempt (9fc0aba): the remembered-bounds test, and copies that shared builds

- engine-test FAILED (logs/fr7-close1-engine-test.log): `field_highlighter_remembers_exact_bounds` (fixes-fr2 F2) found a field highlighter's heap at 124,406 against its highlighter's 9,718. The 114,688-byte difference is the short slots, which 8e68028 counts in the heap of the call that builds them. The test required the two to be equal, heap included. The round's GREEN for that fix ran the memory binary alone, and the whole lib suite would have caught it. Bisect, each commit built from its own tree (logs/fr7-bisect-fh-*.log): the test passes at bcdc3b9 and c4a7e87 and fails at 8e68028 and 99d469e. Fix a893e4c: the test lets the one call that builds the slots report the highlighter's heap plus their bytes, and requires that call exactly once for each field highlighter, so it now also checks that the slots are counted. Their size is one constant (`SHORT_SLOTS`) shared by the builder and the test. GREEN: the whole engine suite, `cargo test --offline --no-fail-fast` on a893e4c's tree before its commit: 18 binaries, no failure, the lib 223 of 223 (logs/fr7-engine-all.log).
- Tooling: the round's copies of commits (fr7-at.sh, fr7-053.sh, the two controls) built into the worktree's target directories. Cargo names a path package's build by its path within its workspace, so a copy and the worktree share one build, and it takes that build as fresh where the sources' mtimes are older than it. The first bisect therefore ran bcdc3b9's binary for c4a7e87, 8e68028 and 99d469e (logs/fr7-bisect-fh-*-stale.log: "Finished" with no "Compiling"). Every RED, GREEN, control and 053 log of the round shows its own commit compiled ("Compiling bitbm25 v0.1.0 (fr7-red/SHA)"), so those results stand. The close was another matter. Its pg steps would have reused the last builds of their features: for check18 the M4 control's mutant (pg18 pg_test, 19:53), and for check17 98eb1cb (pg17 injection_points, 20:37). I stopped the close before them. Copies now build into target directories of their own (fr7-red/target, fr7-red/pg-target) with every file touched first, as bench/*_ab/ab.sh already did after Task 9's stale bisect. I also touched the worktree's tracked sources (21:17) so its builds compile them again. The second close runs on that.
- Gate (the controller, 21:35): correctness steps start at a 1-minute load average under 8 (fr7-run.sh replaced by /bin/mv; fr7-close.sh), timed A/B stages at a 5-minute one under 4; the load is checked before the build lock is taken.

### t/053 again: close18 (9c64ca4) lost the same count; the whole file measured

The controller withdrew the first answer because close18's check18 lost the same statement. Its count began at a 1-minute load of 5.6 (22:46:21) and was killed at 22:49:22, when the load stood at 27. My nine passing runs had run the block alone, not the whole file. So I ran the whole file alone with `make installcheck ISOLATION= PROVE_TESTS=t/053_pending_parts.pl` under the default timer (fr7-tools/fr7-053-alone.sh, fr7-053-file.sh). Each run's commit was built in its own copy and installed. fr7-053-mon.sh recorded every process of the cluster every 5 s and sampled a SELECT's stacks 30 s and 90 s in. The controller's watcher wrote /Volumes/ExternalData/esd-logs/t053-watch/ticks.log, which is outside the repo. Per run, logs/fr7-053/TAG/ holds procs.log, the samples, and the server and regress logs. fr7-tools/fr7-053-cpu.py reads the count's wall time from the server log and its backend's CPU time from procs.log:

| run | commit, Postgres | count wall | backend CPU over it | 1-minute load (start / middle / end) | result |
|---|---|---|---|---|---|
| alone18 | 9c64ca4, 18.7 | 85 s | 83.0 s | 7.7 / 7.0 / 8.0 | pass |
| fixes17-a | 9c64ca4, 17.12 | 172 s | 107.5 s | 15.4 / 25.7 / 23.6 | pass, 8 s short of the timer |
| wp17-a | piece-wp 5c5b94b, 17.12 | 73 s | 69.3 s | 9.1 / 7.9 / 8.1 | pass |
| fixes17-b | 9c64ca4, 17.12 | 72 s | 65.9 s (to 4 s before its end) | 6.9 / 8.2 / 6.9 | pass |
| wp17-b | piece-wp 5c5b94b, 17.12 | killed at 181 s (timer #13, exit 29 after 202 tests, close18's failure) | 71.5 s at the kill | 62.1 / 86.3 / 88.2 | FAIL |

- The backend computes the whole time. In every 5 s sample it is runnable (state R), and its CPU time rises by about 1 s a second at load 7. At load 15-26 it rises by about 0.62 s a second (fixes17-a), and it needs more of it: 107.5 s against 66-70 s, because work on the efficiency cores takes longer.
- Where it computes, from fixes17-a's samples at 30 s and at 90 s (sample-15643-30.txt, -90.txt): `scan::count::count` -> `view::open_view` -> `open_parts` -> `open_captured` -> `pending_parts` -> `build_pending`, the build of the backend's parts over the 12,000 pending rows of 9,000 bytes.
  - At 30 s, 80% of the stacks are in `pending::add_pending` -> `PendingRow::add_to` -> `OwnedRow::add_to` -> `bitbm25::seg::Builder::add_row`, and 27% are in `Builder::commit`'s `sort_unstable_by`.
  - At 90 s, every stack is in `Builder::finish` -> `Builder::assemble`, which sorts the terms (`sort_unstable` of (Vec<u8>, usize)).
  - It is an unoptimized build (check.sh installs the dev profile), so the core library's precondition checks show among the hottest frames.
- piece-wp's code fails the same way under the same kind of load. wp17-b ran into a spike from outside (1-minute load 62 to 88): its fresh reference took 262.8 s, and its count was killed at 181 s with 71.5 s of CPU. That is close18's and close3b's failure on the branch whose kept runs had all passed. The stacks at 30 and 90 s are in the same build, `build_pending` into `Builder::commit` (wp17-b/sample-79812-*.txt).
- No regression from piece-wp. At the same load, piece-fixes' code and piece-wp's take the same time (fixes17-b 72 s / 66-70 s CPU, wp17-a 73 s / 69 s), as 98eb1cb and c3e913b did with the block alone (68.1 s against 67.3 s CPU).
- What differs between the runs is the load. The same code on the same file took 72 s at load 7 and 172 s at load 15-26. close18's count ran under the second kind of load: 5.6 at its start, 21 by 22:47:48, 27 at the kill. Its CPU time at the kill was not recorded; no watcher was running then. On fixes17-a's figures, by 181 s at that load it would have had about 110 s of CPU, against the 66-70 s the count needs quiet and the 107.5 s it needs at that load. close3b's count ran into the spike to 102. The load comes from another project's node processes, outside these worktrees: at 23:10 there were 67 of them (eslint, tsc, test runners) and the 1-minute load reached 168.
- Answer: slow under load, now shown on the whole file. The backend is computing, not waiting, in the parts build (`view::build_pending` into `seg::Builder`). No hang and no slowdown against piece-wp or 98eb1cb. The timer and the test stay as they are. Cost if wrong: a close on this laptop under that load loses 053 again and reruns it alone. The controller's rule is to record both runs. Fedora's quiet x86 times will show the margin on a machine without that load.

### The close (second attempt, 9c64ca4) and the A/Bs

- Head 9c64ca4 (code a893e4c), after touching the worktree's sources so every step compiled them (fr7-close-*.log, fr7-close-head.txt):
  - engine-test passed: every binary ok, the lib 223.
  - merge-memory, pkg-memory, pkg-lib and pkg-threads: rc 0.
  - check18: pgrx 910 passed (close3b: 909), isolation 9/9, TAP 36 of 37. t/053 timed out in its last block (logs/fr7-053/close18/), under the load above. The controller's rule says to rerun the file alone: alone18 PASS, count 85 s (logs/fr7-053-alone18.log). Both runs are recorded.
  - check17: not run on the Mac, at the controller's word. Fedora runs check17, check18 and the engine tests on 9c64ca4.
  - warnings: the same counts as close3b's, 14 feature sets (engine 0 each; pg 11, 11, 11 and the rest as before; logs/fr7-close-warnings.log). warn-pkg: 0 warnings, 0 errors.
- A/Bs: none ran. The Mac had no quiet window on 12-22: fr7-ab-clean.sh waited from 21:51 and was stopped at the controller's word. fr7-tools/fr7-ab-linux.md sets out the six stages (pg, i12, cjkpg, eng, cjkeng, ana against 98eb1cb) for the Fedora container from the public branch, with the following, all checked with `sh -n` and `dash -n`, the Rust copy type-checked:
  - fr7-tools/linux/make-linux.py, which writes Linux copies of the two harnesses (perf_event_open, `perf stat`, or callgrind for macOS's proc_pid_rusage; `date -r`, a portable `sed` and /proc/loadavg for BSD's `stat -f`, `sed -i ''` and `sysctl`);
  - the copies themselves, and the Lindera-free CJK setup, cases and corpora;
  - a driver, fr7-tools/linux/fr7-ab-linux.sh.
  Expected cost against 98eb1cb, from the code, unmeasured:
  - C2: arithmetic in the bound, once a call.
  - New: the same table, built later.
  - M2: OpenCC took the serial path at 98eb1cb too (chunks under its parallel threshold), so only a thread-local lookup is added, and the one-thread pool is built once a thread.
  - I1: one more pass over an array's elements before reserving.
  - I2: less work a row (only the marked terms).
  - M4: test-only.

## Fix round 8

Brief: fr8-brief.md (Codex's re-check 5, /Volumes/ExternalData/esd-logs/fixes-codex-recheck5.md: NOT ALIGNED; open C2, I2, M2, M6, M7, the short slots, and small reservations under I1), with two additions the controller sent while the round ran: item 9's two security fixes, and item 10 (the counting tests on Linux). Round start 4c01169, last code commit a893e4c.

### The ruling (controller, 2026-12-22)

- The premise that failed three re-checks: `bitbm25.highlight_memory_limit` counts every byte a call allocates, one-time work included.
- The limit covers memory that grows with the document or the query. It doesn't cover state of a fixed size that is built once, for a session or for a call site. Postgres treats `work_mem` the same way: caches, plans and a value's detoasting are outside it.
- Inside the limit, every estimate is exact or a proven upper bound (the owner's rule, unchanged).
- Outside the limit, every item is listed on the error page with its exact size or a proven upper bound, and with when it is built. An item that can grow without end isn't allowed outside.
- No call may be refused because of an item outside the limit. The same call gives the same answer at a fresh call site and at a used one.

### Verdicts, fixes and tests

Every build and test here went through fr7-tools/fr7-run.sh (the shared build lock, a 1-minute load under 8), so the logs are named logs/fr7-r8-*. RED runs are at the test commits, in copies of their trees (fr7-at.sh) or, for bench/ab_tests, in the experiment checkout bitbm25-fr8-red. GREEN runs are at 917d164 or later. From 02:12 on 12-23 the remaining runs went to Fedora at the controller's word (the table sent for b88c31d; "Fedora's rows" below, whose results the controller adds). This Mac kept what needs Lindera or macOS.

- **1, Jieba's first use (true).**
  - RED 8c3c77e: `jieba_compiles_nothing_in_a_later_call` in tests/one_time.rs, a new binary whose tests each run in a process of their own. `x` loads the dictionary, then `zz` peaked at 335,394 bytes over a heap of 2,938, and `a1` after it at 9,016 (logs/fr7-r8-red-1.log).
  - Fix 97fb128: the thread's first use of Jieba makes one more cut. It compiles RE_SKIP and takes its lazy DFAs through every state they have over the characters Jieba gives it. fr8-tools/reskip found those states: every text of up to 5 characters over one of each kind (22 kinds), where length 5 added none that shorter texts had not; then each of the 68,127 characters Jieba hands it in 507 contexts, which added none (logs/fr7-r8-reskip.log). The compiler peaks at 334,722 bytes and keeps 13,908; the search caches keep 24,494 more.
  - RE_SKIP is a thread-local, so the cut is made once a thread: a second thread of a library's caller makes it at its own first use, and the test runs one.
  - GREEN: every call within its heap, `zz` at 1,152 (logs/fr7-r8-green-1.log).
- **2, the short slots (true).**
  - RED 07a28fd: the engine's `field_highlighter_remembers_exact_bounds` (strict equality again, heap included) and `field_highlighter_slots_outside_every_call`, and pg's `snippet_refuses_nothing_for_a_sites_cache` (Codex's sequence: ERROR 53400 at the used site, 30,001 characters at a fresh one). Logs fr7-r8-red-2-lib, fr7-r8-red-2-5-memory, fr7-r8-red-snippet_refuses_nothing_for_a_sites_cache.
  - Fix bbe58e9: no call's heap counts the table. It is built where a short value displaces another's remembered bound, before its call allocates anything, and only where the limit could hold it by itself.
  - GREEN: the engine tests, logs/fr7-r8-green-lib.log and fr7-r8-green-memory.log. pg's is Fedora's row 6.
  - Ruling: built before the call, not after it. The brief allowed a simpler rule that keeps the promise. Waiting for the end, with rendering, would need every SQL function to report back, and would gain nothing: from the next call on, the site holds the table beside every call anyway. Cost if wrong: the one call that builds it can hold 114,688 bytes beside its limit, as every later call does.
  - Ruling: the table stays. Measured first, as the brief asks: 4c01169 as it is, against 4c01169 never building the table, instructions a call, the mean of three runs on a loaded machine (fr8-tools/fr8-titles.sh, logs/fr7-r8-titles.log):

    | 1,600 titles | with the table | without | change |
    |---|---|---|---|
    | varied lengths, snippet | 82,827 | 82,860 | +0.04% |
    | varied lengths, highlight | 72,330 | 72,427 | +0.14% |
    | varied lengths, highlight, no match | 59,301 | 59,513 | +0.36% |
    | 8 words, snippet | 41,420 | 41,518 | +0.24% |
    | 8 words, highlight | 33,748 | 33,792 | +0.13% |
    | 8 words, highlight, no match | 26,541 | 26,495 | -0.17% |

    The 8-word titles do the same work on both sides, so these runs resolve about 0.25%, and they don't show the table's gain clearly. Round 3 counted the misses instead: 38% of the varied titles' calls, about 410 instructions each, so about 156 a call, 0.2-0.3% of the engine's share. The bar has been 0.1%, so removing the table could show in the A/B. Cost if wrong: 114,688 bytes a call site, one item on the page and about 25 lines of code, for a gain no one sees.
- **3, `site.df` (true).**
  - RED 41169b5 (pg `snippet_df_kept_within_the_limit`) passed with the fault in place: its statement searched for the prefix, and that scan's 1,501 expanded terms held more heap than the table (logs/fr7-r8-red-snippet_df_kept_within_the_limit.log). b05f2c8 takes the search out. The corrected test in 70d3039's tree fails: a peak of 202,890 bytes at 64 kB, 168,608 past 100 terms' (logs/fr7-r8-red-3.log).
  - Fix ceedfd3: `Dfs` knows its heap exactly (`bitbm25::table_heap` of the map's capacity, and the terms' bytes) and shares the limit with each call at three points: while the document is read (`FieldHighlighter::highlights_beside`, which refuses before it allocates where the value's bound says so), while the table grows (old and new together), and while the fragments are rendered. Where the two don't fit, the table goes and its terms are looked up again, before anything is refused.
  - GREEN is Fedora's row 6.
- **4, the index reads.** The page says it in one sentence, the last item of its second list.
- **5, `map`'s byte premise (the premise was false, the charge was not).** ngram's folded text of U+0130 has 3 bytes for each 2. It is reserved at the value's n bytes and folding at most doubles those (`folding_at_most_doubles`), so it grows once at most and holds n and 2n bytes at once, within the 3n + 8 charged. 5b7d88c says so beside `map`; the formula is unchanged. 171a8a7's `folded_map_within_its_charge` passes before and after, so it has no RED. Its negative control, 917d164 with the text charged at that premise, fails: a peak of 2,424,844 past 2,392,402 at 32,770 bytes, where the real charge is 2,457,950 (logs/fr7-r8-m5ctl.log).
- **6, small reservations (true).** RED 70d3039 (pg `reservations_take_what_they_count`): Fedora's row 4, cancelled here before it ran. Fix 2e0d347: `reserve` is exact. Merged marks and a snippet's new terms are reserved once, at the most they can be. Three lists of a wrapped `highlight_ansi` still double, in a charge that holds a short list's four items. GREEN is Fedora's row 6.
- **7, rayon.** 917d164: the README's analyzer section (the engine's API page), `Analyzer`'s doc and `serial_rayon`'s doc say both things. No code change: rayon 1.13.0 gives a thread no way out of a pool it built on itself. Entering the pool only for a piece long enough to convert in parallel would make the wait rare, not gone, and harder to find.
- **8, the page.** The "covers" part is two lists. Its sizes are measured, and tests hold them: `first_uses_are_what_the_page_says` (each dictionary tokenizer's first use, in a process of its own, against the page's own lines) and `a_prepared_query_is_what_the_page_says`. Codex's three points: the scratch of an earlier, longer call is listed as what it is; the lazy DFA's 2 MB is said to count entries, not heap; Jieba's search mode is in the stacking list. Three items don't meet the ruling's letter; the next section says so.
- **9, the benchmark scripts (true).**
  - RED c37a434 (bench/ab_tests/exit.sh: a pg_ctl that fails to stop one server), logs/fr7-r8-red-9.log. Fix c1fce73: where a server still runs after the stop, the run names it (side, pid, data directory, what pg_ctl said) on standard error and in its log, keeps its directory and the bench lock, and exits nonzero. GREEN logs/fr7-r8-green-9.log.
  - The two security fixes: RED ceb750d (bench/ab_tests/socket.sh; 4b808ff committed a truncated copy of it, my mistake), logs/fr7-r8-red-9b.log; fix c865850. The Postgres A/B's servers listen on no TCP port and are reached through a Unix socket in a 0700 directory under /tmp. The Linux instructions.py keeps perf's output and pid in the run's own directory (AB_PERF_DIR), the pid file made with O_CREAT|O_EXCL|O_NOFOLLOW, 0600; that half has no test here, since it needs perf.
  - Every test of bench/ab_tests passes on c865850's bench (logs/fr7-r8-abtests.log, 13 of 14; fr7-r8-abtests-digest.log, the 14th).
  - My mistake: digest.sh takes the build lock for its own build, and I ran it inside a step that held that lock without saying so (FR6_LOCK_HELD). The step waited for its own lock from 01:50 to 02:07, and the other agents' builds waited too. I ended the wait; fr8-abtests-at.sh sets the variable now.
- **10, the counting tests (true).** tests/memory.rs counted every thread of the process, so libtest's own threads went into a test's peak. caa044f: the counters are const-initialized thread-locals.
  - Before (4c01169, --test-threads=5, logs/fr7-r8-item10-before.log): 12 of 15 runs failed on the Mac too, each in `empty_elements_within_budget`, 48 to 571 bytes past its bound in the failures the log kept. After: the file passes at 1 thread (25 of 25, logs/fr7-r8-green-memory.log); the repeated runs at 5 threads, before and after, are Fedora's rows 1 and 2.
  - One test measures other threads' work, `merge_heap_within_budget` (4 merge workers). It counts the whole process on purpose, with counters of its own (`all`). Its peaks are 8.5 and 10.5 MB under needs of 26.0 and 84.8 MB, so libtest's few hundred bytes decide nothing. Everything else a test measures runs on the test's thread.
  - tests/parts.rs had the same weakness: it counts allocation calls over the process and allows 4 more than expected. 200 runs at 5 threads never failed, but libtest starting a thread makes more than 4, so it could. The same commit fixes it.
  - tests/covering_memory.rs counts the process too, and is left alone: it has one test, so libtest has nothing to start or report while it measures.
  - tests/merge_memory.rs counts the process, by site, and is left alone: its merges run on several threads, its header says to run it with --test-threads=1 (the closes do), and 3 runs at 5 threads passed.
  - tests/write_path.rs already counts by thread.

### Where the ruling doesn't give a size (for the controller)

- **A `regex` tokenizer's search state has no useful proven bound.** It is built at the call site's first document, and only the expression sizes it. Its lazy DFAs can be bounded: from regex-automata 0.4.19's hybrid/dfa.rs, at most about 7 times the 2 MiB each accounts (14 MB), since its lists keep their capacity when the cache is cleared. Where they can't run (`\b` beside a character past ASCII), the crate falls back on engines whose lists follow the expression: a slot table of every state by every capture group, and a backtracker's stack with no limit of its own.
  - Measured: an expression of 1,511 bytes, `(a)` 500 times or `\b\w{50}\b`, keeps 279,561,288 bytes (logs/fr7-r8-mac-sizes.log). Any caller can pass one to a standalone `highlight(... regex_pattern => ...)`. The backtracker's stack is my reading of the source; the one expression I built to grow it kept 247,720 bytes, so I haven't shown it.
  - I stopped there, as the brief says. The page says that no bound is proved, gives the measured case and tells the reader to write `(?:...)`.
  - A remedy, not made: `which_captures(WhichCaptures::Implicit)` in `analysis::words::Pattern::new`. The tokenizer uses whole matches only, so the slot table would hold 2 slots a state. It would also let in the few expressions that now pass the 8 MiB program limit only because of their groups. The backtracker's stack would still have no proven bound.
  - ca5cf9b and 466434c are a test I wrote for a 160 MiB bound and took out, once the reading showed that no such figure can be proved.
- **The prepared query** is sized by the query's text and its limits (64 patterns, the `regex` crate's 10 MiB program limit for each), never by a document, and each new text replaces the last. The page gives measured sizes, not a proven bound. Ruling: it is a plan in the ruling's sense. Cost if wrong: a query of many large regular expressions holds them all, prepared, outside the limit, as the search for the same query does.
- **Jieba's scratch** follows the longest run of Chinese the backend has ever cut, 106 bytes a character, so its bound is a formula, not one figure. jieba-rs keeps it in a thread-local it doesn't export, so nothing here can release it. Cost if wrong: a backend that cut one very long run holds that much until it ends.

### Found on the way, not fixed: a query's regular expression can pass the limit

`heap_bound::pattern_heap` counts a query's regular expression as 24 MiB and 4 bytes a byte of it, "counted twice over for its meta engine's other caches". That is an estimate, not a proven bound, and the slot table above passes it. `MATCHES` with `(a)` 500 times or `\b\w{50}\b`, over one word of 50 Thai letters: the call peaks at 282,447,144 bytes and reports a heap of 25,199,566, under a budget of 64 MiB as under none (logs/fr7-r8-mac-batch.log, a probe since removed). TINQL accepts the expression. The code is older than this round (fixes-fr2), and no item of the brief covers it, so I changed nothing but the page, which now says that this one part is an estimate and gives the case. It breaks the owner's rule for what is inside the limit, so it needs a decision before the page can say "each part". A remedy: build the pattern with regex-automata's meta engine, as the `regex` tokenizer does, with captures off, and charge what is left from its program's size.

### What each fix adds to a call

| fix | adds | takes away |
|---|---|---|
| 1 | a read of one thread-local for each text Jieba cuts | a OnceLock's check |
| 2 | nothing | a flag returned and tested, an addition to the heap |
| 3 | for a bound snippet, a load, an addition and a comparison at each of three points; for a new term, the size of the grown table; for every highlight, a copy of the 48-byte budget | nothing |
| 6 | nothing | the reallocations of `highlight_ansi`'s and `snippet_positions`' merged marks |
| 4, 5, 7, 8, 9, 10 | nothing (docs, tests, scripts) | nothing |

The timed A/B on the final head is the controller's, on Fedora under callgrind (perf isn't in its container). The engine stages reach item 1 only. Items 2 and 3's engine part is reached by fr8-tools/fr8-titles-linux.sh (short titles through a field highlighter, two commits, callgrind). The rest of items 3 and 6 is in the extension, which only the Postgres stages reach, and those need perf.

`AB_COUNTER=callgrind` needs no perf: linux/analysis_main.rs opens perf_event_open only where the variable isn't `callgrind`. fr8-tools/fr8-callgrind-check.sh runs that route here with a stand-in valgrind and the stand-in cargo: 8 of 8 measurements take callgrind's count, and a valgrind that fails or writes no summary is refused (logs/fr7-r8-callgrind.log). The real valgrind has not run it.

### The close

- The head is the commit that adds this section. Its last code commit is the page's (item 8), the one before it.
- This Mac, on the worktree at b88c31d with the page and its tests as committed but for the page's two sentences on a query's regular expression, which came out of this run (logs/fr7-r8-mac-batch.log, every packaged tokenizer, Lindera's too, one test at a time): --lib 231 passed, tests/memory.rs 25, tests/one_time.rs 4 (the probe among them), tests/opencc_threads.rs 1. fr8-tools/titles type-checks.
- An earlier --lib run (logs/fr7-r8-green-lib.log, 917d164) lost one test of 231, `query::tests::wildcards`: it allows 2 seconds of wall time and took 2.38 at a load of 39. It passed in the run above. This round doesn't touch query.rs.
- bench/ab_tests: all 14 pass (item 9). The callgrind check passes.
- Not run here: engine-test without features, merge_memory, the pgrx tests on the fixes, check.sh 17 and 18, the warning counts, and the A/Bs. The controller has the first three for Fedora, and runs check.sh and the A/B on the final head.
- Fedora's rows for b88c31d, sent 12-23 02:14; the controller adds the results:

  | # | commit | command | expected |
  |---|---|---|---|
  | 1 | 4c01169 | fr8-loop.sh memory oracle 30 5 | runs fail, only in `empty_elements_within_budget` |
  | 2 | b88c31d | the same | none of 30 fails |
  | 3 | b88c31d | fr8-loop.sh parts oracle 200 5 | none of 200 fails |
  | 4 | 70d3039 | pgrx pg18 `reservations_take_what_they_count` | fails, (4, 4) against (1, 1) |
  | 5 | 70d3039 with b88c31d's functions_tests.rs | pgrx pg18 `snippet_df_kept_within_the_limit` | fails, past 64 kB |
  | 6 | b88c31d | pgrx `functions_tests`, 18 and 17 | all pass |
  | 7 | b88c31d | --lib, memory, one_time, opencc_threads with icu, jieba, chinese-convert, oracle | all pass |
  | 8 | b88c31d | cargo test | all pass |
  | 9 | b88c31d | merge_memory with its features | all pass |

  The pgrx rows take piece-wp's link fix (d977530's pg/src part) in their throwaway checkout only.

## Fix round 9

Brief: fr9-brief.md (the controller's message of 12-23, after it accepted round 8 at bacac3a): fix both regular-expression gaps that round 8 reported. Round start bacac3a. Codex reviews rounds 8 and 9 together.

### What was wrong

- A query's regular expression counted 24 MiB whatever it was. One of 500 capture groups took 282 MB, past the call's own count, and a simple one over three words was refused under any limit below 24 MB.
- A `regex` tokenizer kept a slot of every group for every state, 280 MB for the same expression, outside the limit and with no bound.
- Both came from groups that nothing reads.

### The fix

- src/regexes.rs compiles both, on regex-automata's meta engine with the `regex` crate's syntax, flags, limits and error text. A query's expression has `WhichCaptures::None`, in two configurations (`regexes::For`, the controller's change after 59419b2): a search's keeps every engine the `regex` crate uses, the backtracker included, since no limit covers a search; a highlight's has no backtracker, so its bound holds. A tokenizer's has `WhichCaptures::Implicit`, and the backtracker only where its stack over one window stays within 8 MiB.
- A highlight call compiles nothing now. It reuses the expression that its prepared query compiled, with a search state of its own. Before, each matched row compiled each expression again, so the compiled program was inside the call too. This is my ruling: with it, what a call must count is the search state alone, and the program is the prepared query's, which the page already lists. Cost if wrong: none found; the program is shared and never written.
- `heap_bound::regex_state` replaces the estimate. It follows the program's states, the pushes of its unions, the lazy DFA's stride, and the number and bytes of the terms that the call tests.

| part (regex-automata 0.4.19) | counted as | where it is proved |
|---|---|---|
| the pool a clone makes, one cache in place | the cache's size and 672 bytes | util/pool.rs; `search_pool` |
| forward lazy DFA | at most a state for each byte and each end of the terms tested, and never more than its cache's limit holds; each list at its own most, since clearing keeps capacity | hybrid/dfa.rs, util/determinize; `lazy_dfa` |
| reverse lazy DFA | as it is made: a test for a match never runs it | meta/strategy.rs, `Core::is_match` |
| one-pass and dense DFAs | part of the program; no group, so no slot to keep | dfa/onepass.rs, meta/wrappers.rs |
| PikeVM | two sparse sets, two slot tables of 2 slots in all, a stack of the unions' pushes | nfa/thompson/pikevm.rs; `pike_vm` |
| backtracker, a highlight's | off: its stack has no useful bound for every expression | nfa/thompson/backtrack.rs |
| backtracker, a tokenizer's | on where 48 bytes for each push at each position of a window fit 8 MiB, positions as its visited set allows | `backtrack_stack` |

- `heap_bound::tokenizer_state` bounds a tokenizer's search state for every expression: 99.5 MiB, from the most states and pushes that the 8 MiB program limit allows. The page says 100 MB, and a test holds the two together.
- regex-automata is pinned to 0.4.19, as the other crates with proofs are. The `regex` crate is now a test dependency only: it is what both engines are held to match as.

### Tests

- RED 7a7502b: tests/memory.rs `a_querys_regular_expression_within_its_bound` and `ordinary_regular_expressions_fit_a_small_limit`, tests/one_time.rs `a_regex_tokenizers_search_state_within_its_bound`, pg `regular_expressions_fit_the_limit`. Fedora's rows 1, 2 and 4: they were not run here.
- In the same commit, two tests of equal results: `regular_expressions_match_as_the_regex_crate_does` (24 expressions, for a search and for a highlight, over 6,062 terms) and `a_regex_tokenizer_takes_the_regex_crates_whole_matches`.
- Mistake: the first of them had no term that `[ab]*a[ab]{10}` matches, so it failed on its own guard, at 7a7502b too, and compared nothing it could report. The Mac batch showed it. The terms are corrected with the fix for searches.
- With the fix f268f02: tests/memory.rs `a_regular_expressions_search_state_within_its_count` holds the search state's measured peak to its count alone, so no slack elsewhere in a call can hide a part: 11 expressions over few terms, 4,000 ASCII terms and 4,000 past ASCII, among them a DFA whose cache fills and is cleared, and programs that reach the one-pass DFA and the PikeVM.
- With the change for searches: `a_search_keeps_every_engine` (RED eab422f6: its search half) and `an_expression_compiles_once_a_search_and_never_a_row`.

Mac, one batch with Lindera's features, on the change for searches before it was committed (logs/fr7-r9-mac-batch2.log): --lib 234 passed and the equality test above failed on its terms; tests/memory.rs 28 passed; one_time 4; opencc_threads 1. An earlier try (fr7-r9-mac-batch.log) didn't compile, from an error in my new test. Measured there:

| case | peak | counted or bound |
|---|---|---|
| highlight, 500 groups over 50 Thai letters | 1,686,940 (282 MB before) | 5,268,887 |
| highlight, `[ab]*a[ab]{14}` over 3,000 terms | 3,028,344 | 19,788,846 |
| highlight, `foo.*bar` over three words | 2,513 | 68,027 (25 MB before) |
| highlight, `\w+` over three words | 39,496 | 355,275 |
| tokenizer, 500 groups | 2,210,924 (280 MB before) | 100 MiB, for any expression |
| a search state alone, closest to its count: `[ab]*a[ab]{14}`, 4,000 terms | 3,302,456 | 7,880,242 |

Not run: the equality test for queries with its terms corrected, the pgrx tests, and every speed measurement. Fedora has them.

### What changes in speed

- **A term, in a search:** the same engines as before, without the `regex` crate's thin wrapper and without groups.
- **A term, in a highlight:** the same, but where the lazy DFA stops (`\b` beside a byte past ASCII, or an expression whose cache keeps filling) and there is no one-pass DFA, the PikeVM runs where the backtracker ran for terms of up to 128 bytes. That is the one path that can get slower. Fedora measures it against the compile that each row no longer does (`\b\w+e\b` in `highlight`).
- **A highlight call:** it no longer compiles each expression again for each row that matches.
- **Preparing a highlight:** each distinct expression compiles its two programs once more, to count them. A search doesn't.
- **An analyzer with a `regex` tokenizer:** its program compiles once more when the analyzer is made, to decide on the backtracker.
- The engine A/B has a `search` mode for this, with a vocabulary of 60,000 words (fr9-tools/fr9-ab-engine-cases.txt; the Linux kit's `regex` stage).
- Mistake: f268f02 took the backtracker from searches too, because a search and a highlight compiled through the same `Query::pattern`. RED eab422f6 is the test for it.

### The controller's two questions

- **Is a search's expression compiled once a search?** Yes: once in each `Search`, when its patterns are expanded, before the loops over the segments and their terms. `an_expression_compiles_once_a_search_and_never_a_row` counts it over 1 and 4 segments. A statement compiles it more often, as it did before this round: reading the query text compiles it twice (the lowering's check and the whole query's), planning reads the text and builds a `Search` for its statistics too (unless this backend planned the same text on the unchanged index before), and a scan that matches heap rows itself builds a `Search` for each batch of 1,024 rows. I read those paths; no test counts them.
- **Does a highlight over many matching rows compile once a call site?** All of it is at the site's first call, and again only when the call's query or options change; then no row compiles anything, which the same test counts over 50 matching rows, for a pattern and for a span's slot. The first call compiles an expression more than once: twice to read the text, twice to make the matcher (a check, then the one kept), and its two programs once more for the bound.

### Left as they are

- The prepared query's measured sizes and Jieba's formula, accepted by the controller.
- The page's figures for `\w+` and `\b\w{50}\b` were measured in round 8, with the groups' engine. Neither has a group, so they should hold; no test holds them.

### Commits and what is still to run

7a7502b (RED), f268f02 (no groups, the bound), 609640e (the page), 59419b2 (the A/B's `search` mode), eab422f6 (RED for searches), 9b5e6351 (two configurations), 5bb43940 (the A/B's highlight case). Type checks pass at 5bb43940 (logs/fr7-r9-check3.log).

With Fedora: the REDs at 7a7502b and eab422f6; --lib, memory, one_time and opencc_threads without Lindera; the pgrx tests on 17 and 18; plain `cargo test` and merge_memory; the A/B's `regex` stage against bacac3a. If the A/B shows `\b\w+e\b` slower in a highlight than at bacac3a, with the compile a row counted there, the tokenizer's rule (the backtracker where its stack stays small) can serve highlights too.

## Fix round 10

Brief: fr10-brief.md (the controller's message after the review of rounds 8 and 9: safe to merge, no critical or important finding). Four minor points, on top of 66395373. The rule for the first two: nothing slower than on main. I checked all four against the code, and all four are right.

| point | what was wrong | what it does now |
|---|---|---|
| 1. A snippet's df table | A document whose worst case passes the limit is held to it, with a bound that fills it. `highlights_beside` compared that bound with what the table leaves, so such a row always let the table go and looked up its terms again. | The bound is computed again within what the table leaves, and the document is read held to that. The table goes only if that refuses. |
| 2. A `regex` tokenizer's backtracker | Its stack was held to 8 MiB, which about 170 alternatives pass. | It keeps the backtracker as long as its whole search state is within the page's 100 MB, which leaves the stack about 57 MiB. |
| 3. The page | It left out the site's own analyzer and what compiling an expression takes, gave no upper figure for a compiled expression, and said the short table needs two short documents. | It has all four. |
| 4. Two comments | "At most 2 entries for each of those states" is false for `(?:ab\|a\|a\|...){1000}`: a literal trie pushes its end once for every repeated literal, with no state of its own. And a cleared term is looked up in the index as it is then. | `heap_bound::largest` has the argument: only a byte leads to a trie's node, so one closure meets one node's ends. `Dfs` says that one statement can see two counts for a term. |

- **What still loses the backtracker:** an expression with over 1,200 pushes and, in a program of up to 100,000 states, more than one for every two states. A push is an alternative after the first, or an optional part, with repetitions counted out. No list of words of two letters or more is one. An example is `(?i)\b(?:a|b|...|z|é|ü|ñ|ø|ch|th){1,64}\b`.
- The corrected argument also gives a smaller bound: without the backtracker, no expression's search state passes 66.1 MiB (99.5 before, with 8 MiB of it the stack).
- A query's compiled expression keeps at most 33 MiB, proved at `regexes::QUERY_PROGRAM`. For a tokenizer's I proved no upper figure, since its literal prefilters aren't bounded, so the page gives none.
- **Cost of point 1:** a document that fits the limit but not beside the table is now read twice, once until it is refused and once after the table is let go. Before, it was refused unread the first time. The table then starts again from that document's own terms.

### Tests

- RED 642ea11d: `a_held_value_fits_beside_what_its_host_keeps` and `a_list_of_words_keeps_the_backtracker` (--lib), and pg `snippet_df_looked_up_once_over_large_documents`, which counts the terms looked up.
- tests/one_time.rs: `a_compiled_expression_is_what_the_page_says` holds the page's new figures; `a_regex_tokenizers_search_state_within_its_bound` has the list of words and the expression that loses the backtracker.
- `a_regex_tokenizer_takes_the_regex_crates_whole_matches` has both too.
- The engine A/B has both over the vocabulary (fr9-tools/fr10-ab-engine-cases.txt, the Linux kit's `words` stage).

Not run: every one of these. This Mac only type-checked them (logs/fr7-r10-check.log). The page's 14 MB for compiling `\b\w{50}\b` isn't measured on this code: round 8 measured 11.0 MB, and round 9 compiles the programs once more while 2.7 MB are held, so at most 13.7. The test accepts 10 to 14 MB.
