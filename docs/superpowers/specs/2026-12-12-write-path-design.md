# Write path: analyze at insert, read only what's new, merge in bounded steps

**Date:** 2026-12-12, revised 2026-12-14 with your direction (below). **Status:** approved for
planning; you review the plan. The plan's adversarial review (Codex, round 1, 2026-12-14) found
four places where this spec was wrong; §2 G3, §4.2's switch, §4.3, §5, §6 and §9 call 6 are corrected.
Round 2 (same day) corrected §4.1's format hook, the record's column count and its descriptor,
§4.3's equality contract, merge memory and segment accounting, §5's WAL and read rows, and §6's
default selection. Round 3 (2026-12-15) corrected how §5's WAL row bounds its scan: sampled
flushed positions can fall inside a record, and a record split between two scans was counted by
neither. Round 4 (2026-12-15) shortened §4.3's poll interval so a released lock is seen promptly,
and named in §9 call 5 the waiting-insert cost that polling can still leave. Round 5 (2026-12-15)
made §4.1 refuse at INSERT any raw row the builder would refuse, and say what happens to such a
record an earlier binary already wrote (§7 tests it), and stated §4.3's and §9 call 5's polling
guarantee exactly: no queue position.
**Code it starts from:** `piece-es-d` at `3896a05` (wave 4's D3 and D4 with their review fixes).
**Evidence:**
- open-search-bench `research/fts/write-path-techniques.md`, the survey of 29 techniques and three ranked designs;
- `research/fts/write-path-checks.md`, the measurements this design rests on;
- D3's write-benchmark reruns (`.superpowers/sdd/2026-12-04-execution-scale/d3.md`).

**Supersedes** the "Background merging, decided by the write benchmark" paragraph of
`2026-12-04-execution-scale-design.md` §9. That paragraph planned a dynamic background worker. This
design does the same job without one.

## Your direction

Given on 2026-12-14. It governs every call in this design:

> My goal is to not reinvent the wheel and follow the best practices for extensions. But at the
> same time, we want to reinvent how cleverly data is organized and queried.
>
> So, I want to do whatever makes this the quickest as possible, regardless of how much work it
> takes. But never at the cost of causing regressions in other aspects of the system.
>
> We can also be clever with providing feature flags so that if it is impossible to have one and
> the other, then a feature flag should, in theory, allow users to control if they want to
> optimize for fast searches or fast inserts, for example.

What it changes here:
- **Work is not a reason to stop.** The options this design first set aside as too large for
  their gain (Design 1 option c, Design 2 option A, a shared pending tail) are now committed
  follow-on stages (§8). Only a measurement showing nothing left to gain retires one.
- **No regression is accepted.** Where a gain for one operation cannot come without a cost to
  another, the trade goes behind a switch the user controls, with both sides' numbers in the
  README (§6). The one such trade in this design is analysis at insert: faster searches and
  insert tails, slower single-row insert medians.
- **Postgres's own mechanisms first.** No background worker, as before. Index options settable
  by `ALTER INDEX`, as GIN's `fastupdate` is. Shared memory, if a later stage needs it, through
  PG17+'s `GetNamedDSMSegment`, which needs no preload and no setting.

## 1. Why

bitbm25 has to match pg_search and TIN feature for feature without losing speed. Steady inserts are
where it loses most today. D3's rerun at 8 readers × 8 writers, 1,600 rows/s, pending reuse on:

| | `fsync = off` | `fsync = on` |
|---|---|---|
| Read throughput, readers alone ÷ during inserts | 4.0× | 4.3× |
| Insert p50 / p99 | 1.64 / 339 ms | 1.52 / 207 ms |
| Flush p50 (paid inline by one inserter) | 235 ms | 224 ms |

Three causes, all measured:

1. **Readers.** Every reader re-indexes the pending list from raw text (`view::build_pending` →
   `Builder::add_row`). With reuse on (base plus delta), each new tail re-indexes everything since
   the base. Any `generation` bump forces a full rebuild, even one from a merge or an exclusion
   swap that left the pending list alone. At the 4 MB threshold this takes 84% of a reader's
   samples.
2. **Flushes.** The inserter that crosses the threshold builds the segment inline. Analysis is
   85–88% of the flush's CPU.
3. **Segments.** Only VACUUM merges. At a 4 MB threshold readers saw up to 30 segments, which costs
   8% of reader samples. At 512 KB–1 MB they saw 116–165, which costs 39–44%. So the threshold
   cannot be lowered to shorten the flush stall.

**Constraint from you:** fold work in the background only if that is best practice for Postgres
extensions, because of side effects, untimely garbage collection, crashes and delays between nodes.
The survey found that **no core index access method uses a background worker.**
- GIN's pending list is cleaned by autovacuum (`ginvacuumcleanup`) and by the inserter that crosses
  `gin_pending_list_limit`.
- nbtree, GiST and SP-GiST do their structural work inline or in VACUUM.
- BRIN's `autosummarize` queues autovacuum work items, an enum of core-only types that extensions
  cannot add to.

So this design keeps to Postgres's model: inserters and (auto)VACUUM do all the work, and nothing
runs on its own.

## 2. Goals, non-goals, anti-goals

**Goals**, measured on the write benchmark (`bench/writes.py`, 8 × 8, 1,600 rows/s, 500k rows) at
`fsync = on` and `off`:
- G1. Read throughput during inserts within **1.5×** of readers alone (today 4.0–4.3×).
- G2. Insert p99 **≤ 50 ms** (today 207–339 ms). Bounded extra work:
  - a row's insert does at most one flush, as today;
  - a statement does at most one capped merge, at its end.
- G3. Segment count between VACUUMs bounded for the scheduler this design actually runs (§4.3),
  and measured on adversarial workloads, not left to how often VACUUM runs.
- G4. The cost analysis adds to a single-row INSERT cut as far as the work allows. The reference
  is built-in FTS on the same rows (`to_tsvector` plus GIN), which pays analysis in every INSERT
  too. The §5 single-row limits are the ceiling, not the target.

**Non-goals**
- A shared pending tail in shared memory (the survey's stage 1b), in this design. The checks put
  its value at 0.5–1.35 cores saved across 8 readers. It is a follow-on stage (§8), since
  `GetNamedDSMSegment` removes the preload objection.
- A merged read view in the cache (the survey's Design 3), in this design. It is a follow-on
  stage if G3's bound still costs reads (§8).
- Any change to the segment format, the scoring or the planner.

**Anti-goals.** Doing any of these would mean failure even if the goals were met:
- A background worker, a preload requirement or a required shared-memory setting.
- Any change to results. Rows and scores must equal the single-pending-segment plan bit for bit,
  as the execution-scale spec's Exactness section already requires.
- A failure that is silent. A bad record, a wrong version or a skipped step either errors or
  is visible in a counter.
- New durable state that crash recovery must interpret beyond what exists today: the manifest
  swap, in-flight claims and retire-then-recycle.
- Regressing any other operation past the limits in §5. A trade between two operations ships
  only behind a switch, with both sides measured (§6).

## 3. Approaches considered

**Design 1, making the pending list cheap to read.** Inserters store each row already analyzed.
How readers use those records was the choice:

| Option | Measured cost of a new row to a reader | Search-path change | Verdict |
|---|---|---|---|
| a. Today's base plus delta, fed pre-analyzed records | 1.39× from rebuilds at 4 MB with synchronized commits. Saturates at 2–4 MB with unsynchronized ones. | none | rejected: still O(delta) per new tail |
| b. **Per-backend parts built only from records new since the last look, merged geometrically in memory** | 1.06–1.16× (synchronized), 1.10–1.23× (unsynchronized), 1.18–1.20× (single-row inserts) | none: parts are ordinary segments | **chosen** |
| c. A private appendable postings structure (Earlybird-like) | about 1.01× | a new part kind in every search operator | **next stage after b** (§8): the last 5–15%, behind its own switch |

**Design 2, keeping the flush stall short and segments bounded:**

| Option | Insert worst case | New durable state | Verdict |
|---|---|---|---|
| A. Resumable, credit-paced steps (the survey's Design 2): every flush and merge split into P-page steps with a cursor in the metapage | a few ms | task descriptor, cursor and output block list in the metapage; deterministic re-encode after a crash | **next stage after B** (§8): from tens of ms to a few, on GIN's incremental-cleanup model |
| B. **Bounded whole operations:** a smaller flush unit (cheap with Design 1) plus at most one capped merge by the flusher, under a lock it skips if busy; large merges stay in (auto)VACUUM | one flush unit plus one capped merge, tens of ms | a merge lock, which is not durable | **chosen** |
| C. A dynamic background worker (the spec's `background_merge`) | none | none | rejected: not the Postgres model, and your concerns stand |

B keeps every structural change atomic, as today: one manifest swap, retire, and a recycle in
VACUUM. Only who does the work and how much changes, so the crash and replication behaviour is
what VACUUM's merges already have.

## 4. The design

### 4.1 Pre-analyzed pending records (Design 1, write side)

**What the inserter stores.** `aminsert` analyzes its row with the descriptor's build-time
analyzers. It gets them from `engine_schema_of` (descriptor.rs:821), cached per descriptor, never
from the current options. It appends one record instead of `OwnedRow::encode`'s raw texts. The
record keeps today's 24-byte head and trailing CRC32. Its body holds:
- **Per non-NULL text field**, by engine field number:
  - the doc length `dl`;
  - the extent, when it exceeds `dl` (as `commit` records it, seg.rs:3119);
  - the sorted, de-duplicated `(term bytes, tf)` list, front-coded;
  - every position, when that field stores positions.
  - An empty string or empty array is non-NULL with `dl = 0`. NULL fields are absent, as today.
- **Covered values and impure columns**, encoded exactly as `OwnedRow::encode` does today. Index-only
  output and `partition_by` routing (pending.rs:202) read them unchanged.
- **jsonb paths found mid-stream** keep today's rule: a path's field number is appended at the end,
  and a record written under fewer paths decodes NULL for the later ones.
- **A record's columns** are the declared covered columns plus the sub-columns of the paths it was
  written under (`Descriptor::path_columns`: one for a text path, two for a Boolean one, three for
  a number). Readers validate values and impure-column references against that count and fill the
  later columns with NULL. One path is not one column.
- **One descriptor per pending build.** A reader decodes every record of a build (full,
  incremental, straddling or reference) under the descriptor it captured with its view, never one
  read afresh from the metapage. W0's serial `read_pending` reads it afresh, so a jsonb path
  published between the capture and the decode hands the builder more fields than its schema; this
  design fixes that race for both record kinds.

**Format hook.** Bit 31 of the head's `paths` field marks a pre-analyzed record. No W0 writer sets
it (the descriptor caps paths at 1,000), so the body length keeps its range: bit 31 of the length
stays `OVERFLOW`. The limit is on the encoded record: one whose body can't be represented is refused
while it is encoded, and no oversized entry or overflow chain is ever published. A raw record that
fits can have an analyzed record that doesn't.
- **Every published record can be built.** The builder refuses a field whose positions reach 2^32
  and a row whose span total does, where W0 narrowed them silently. So a raw INSERT checks the same
  limits before it publishes anything: a cheap conservative bound from the text lengths, and the
  full checked analysis only where the bound can't prove the row safe. A refused row raises a named
  error; nothing reaches the list. A raw record an earlier binary already published past the limits
  raises that named error wherever it is read (query, flush, VACUUM), naming the TID and REINDEX as
  the remedy; REINDEX refuses the row too while it is live, so it is deleted first. It never wraps.
  The upgrade note says so.
- Raw and pre-analyzed records can share a list. Readers and the flush accept both.
- So turning the option on or off (§6) needs no REINDEX and no conversion.
- No `layout_version` bump.
- A binary that predates this design must fail loudly on a flagged record. W0 reads the body
  first (following an overflow chain if there is one), then rejects the record on its path count,
  before decoding it. Tests run the previous release's binary against a flagged list, with an inline
  record and with an overflow record.
- The upgrade note says to upgrade standbys before the primary, Postgres's usual order for
  extension upgrades under physical replication.

**Engine API.** Add `Builder::add_analyzed(id, fields: &[Option<AnalyzedField>], values: &[Value])`,
where an `AnalyzedField` carries `dl`, the extent, the `(term, tf)` list and the positions. The
inserter's side is `Analyzer::analyze_row(texts) -> record body`, sharing `field_tokens` with
`add_row`, so both paths run the same tokenizing code. **The exactness proof is a property test:**
- for random rows, every shipped analyzer, and positions on and off;
- a segment built with `add_row` from raw text;
- must equal, byte for byte, a segment built with `add_analyzed` from `analyze_row`'s output.

**What moves where.** Today's analysis happens in every reader and again in the flush. Here it
happens once, in the inserter. The flush and readers only decode and add. The checks measured a
4 MB build falling from 131.9 ms to 38.3 ms (0.29×), because the record also carries the sort and
de-duplication that are 38% of today's build.

**Standbys** read the primary's analyzed terms instead of re-analyzing with their own binary, so a
standby's pending rows now match the segments, which were always analyzed on the primary.

**Analyzer versions** cannot mix within an index. A changed `ANALYSIS_VERSION` already raises
`reindex-required` before any insert (descriptor.rs:808).

**`p.bytes`** (the threshold's measure) still counts encoded body bytes. On the benchmark rows a
pre-analyzed body is 0.95× a raw one without positions and 1.17× with them, so the threshold keeps
roughly its meaning.

### 4.2 Reading only what's new (Design 1, read side)

**The per-backend structure.** Each backend keeps its pending view (today's `thread_local
PENDING`, view.rs:21) as a list of parts. Each part is an ordinary segment built from a contiguous
run of pending records [a, b).
- It is keyed by index identity and incarnation, and by pending positions, not by `generation`.
  A merge, an exclusion swap, `Recycle` or a descriptor extension no longer throws it away.
  Parts built under fewer jsonb paths decode those fields as NULL, as segments already do.
- **New records** (tail moved past the newest part's b) become one new part, built from just those
  records with `add_analyzed`. Raw records go through `add_row`.
- **Compaction.** When a part holds at least as many rows as the one before it, the two are merged
  in memory with the engine's `Merge`, which copies postings and never re-analyzes. This keeps about
  log₂(pending rows ÷ smallest part) parts. The checks measured 3.5 on average and at most 7 at
  4 MB; with single-row inserts, 5–6.6 on average and at most 10–13.
- **After a flush** moves the head to h:
  - parts entirely before h are dropped;
  - a part that straddles h is dropped, and [h, b) is rebuilt;
  - parts after h stay.
- **Positions compare as u64**, or with a wrap-safe comparison. Today's `between` (pending.rs:107,
  343) does not handle the u32 ordinal wrapping. This design relies on ordering, so it fixes that.

**Statistics** stay exact by construction. Pending parts are ordinary `Part`s, and N, total length
and df are integer sums over parts (lib.rs:1443–1455), the same sums as over one pending segment.
Today's reuse already searches two pending parts, and its exactness tests extend to n parts.

**Parallel scans.** The leader ships its built parts' bytes and positions into the DSM when they
fit under `bitbm25.parallel_pending_bytes`, instead of building the pending list a second time
(parallel.rs:375–386). Larger lists are built by each claimant from the records, as today.

**The switch** keeps today's name and default: `bitbm25.enable_pending_reuse`, off until the gate
decides. Off keeps today's behaviour exactly: a backend reuses its pending segment while the list's
endpoints are unchanged (view.rs `pending_segments` does this with the switch off too), and
rebuilds the whole list when they move, from records when they are pre-analyzed. On adds the
incremental parts above. Neither mode gives up the unchanged-endpoint reuse, so a static pending
list is built once per backend, as today.

### 4.3 Bounded flushes and merges by inserters (Design 2, option B)

**Flush unit.** Unchanged in mechanism: the inserter whose append crosses `max_mutable_segment_size`
flushes inline, and over 4× inserters wait. Design 1 makes a flush mostly decode plus write. The
gate picks the threshold's default from {1, 2, 4, 8} MB, choosing the largest that meets G2, since
larger units mean fewer segments.

**No inserter waits in the lock queue on a lock a VACUUM holds.** Today the inserter past 4× waits
for the structure lock with a blocking `LockPage`, and an autovacuum worker's `ambulkdelete` holds
that lock for its whole exclusion pass. Past `deadlock_timeout` the deadlock check finds the
inserter blocked by an autovacuum worker and cancels the worker (`ProcSleep`), which loses its heap
pass. D3's second review found this; it predates D3. The same rule fixed D3's cache-file builder
lock.
- The 4× wait becomes a loop: `ConditionalLockPage`, and if the lock is busy, `WaitLatch` under
  a wait event of its own, then `CHECK_FOR_INTERRUPTS`. The sleep starts at 1 ms and doubles up to
  10 ms, so a long hold costs at most 100 polls a second. Each sleep can run longer under
  scheduling, and a polling waiter has no place in a queue: at each release a competing holder can
  take the lock first, any number of times.
  VACUUM's heap truncation polls for its lock in the same way (`lazy_truncate_heap`).
- Cancel and `statement_timeout` still end the wait. `lock_timeout` does not apply, and the wait
  shows in `pg_stat_activity` under its wait event, not in `pg_locks`. The README says so.
- `descriptor::extend` has the same wait: an INSERT whose row brings a new jsonb path takes the
  structure lock blocking (am.rs:206 → descriptor.rs:892). D3's third review found it. It polls
  the same way.
- Inserters only ever try the merge lock (below), so it adds no such wait.

**One capped merge per statement.** With the index option `merge_on_insert` on (§6), a statement
whose own inserts flushed does one merge at its end, in `aminsertcleanup`. PG17 and PG18 both call
it once per `IndexInfo` an executor opened. Whether this execution flushed is kept in
`IndexInfo.ii_AmCache`, allocated in `ii_Context`, as BRIN keeps its insert state, so nested
trigger statements and caught errors cannot leave or steal the mark. So a COPY that crosses the
threshold 19 times does one merge, not 19. A statement that errors never reaches `aminsertcleanup` and merges nothing. The
merge runs these steps:
1. Read the manifest.
2. Run `merge_plan` per partition range, as VACUUM's `merge_all` does (vacuum.rs:144–216).
   - Respect `max_merged_segment_size` and `target_segment_count`.
   - Split each planned group into runs of consecutive segments whose bytes fit the **insert merge
     cap**, 4 × `max_mutable_segment_size`. This is the splitting `max_merged_segment_size` already
     does, measured the same way, in chain bytes.
   - Take the newest run of two or more. A segment above the cap is never merged by an inserter.
   - **Never an input with exclusions.** Deleted rows count toward BM25 statistics until VACUUM
     rewrites their segment (the README's statistics rule). An inserter merge that dropped them
     would change scores at insert time, even from a transaction that later aborts. So inserters
     merge only segments with no exclusions, and VACUUM stays the only operation that changes the
     statistics, as today.
   - **What equality means.** With the same manifest and exclusions, merge on and merge off give
     the same scores, bit for bit. After later VACUUMs, two indexes whose segments were merged
     differently can hold different statistics for the same visible rows. W0 indexes already
     differ this way when their flush or VACUUM timing differs: deleted rows leave the statistics
     when VACUUM rewrites their segment, and a merged segment reaches the rewrite threshold at a
     different point. The README states this. Statistics that exclude deleted rows exactly would
     be a separate design, not this one.
3. Take the **merge lock** without waiting, run that one merge, and release it. If the lock is
   busy, skip.
   - The merge itself is today's `merge_all` body: merge outside the structure lock, write the
     cache file before the swap (D3), take the structure lock only for install plus
     `ReplaceSegments`.
   - **Memory.** The merge's memory and scratch are budgeted from its output schema, the current
     descriptor's fields and columns, which can be far wider than its inputs'. Today's estimate
     (`merge_needs`) sees only the inputs. Every buffer live at once is counted, the AM's included.
     A merge over budget is refused before it takes a chain ID or a claim.

**The merge lock and exclusions.** Today `merge_all` merges without the structure lock because
"only this VACUUM changes exclusions" (vacuum.rs:130). Inserter merges break that assumption: an
`ambulkdelete` could exclude rows from a segment an inserter is merging, and the merged output
would bring back heap TIDs that VACUUM has freed. Two rules close it:
- **Lock order: merge lock, then structure lock, everywhere.**
  - `ambulkdelete` takes the merge lock, waiting, before the structure lock, and holds it for the
    call.
  - `amvacuumcleanup`'s `merge_all` takes it, waiting.
  - Inserters only try it.
  - So no merge overlaps a bulk delete or another merge. A VACUUM waits at most one capped merge,
    and inserters skip merging while VACUUM runs.
- **A swap re-checks its inputs.** `ReplaceSegments` refuses a merge if any input's exclusion
  chain differs from the one the merge read. The refusal discards the output, releases the claims
  and is counted. This holds for VACUUM's merges too. The lock prevents the race; the check
  makes a future mistake loud instead of wrong.

**What VACUUM still does.** Every merge above the cap, `Recycle` and `ReclaimInFlight`, exactly as
today. Pages of replaced segments are retired with an xid horizon at the swap and freed only by
VACUUM's `Recycle`. That is nbtree's drain rule and today's behaviour, so no page is reused
while a query on an older manifest might read it, on the primary or on a standby.

**Bound.** The engine's logarithmic rule holds only when it runs after every new segment. Under B
it runs at most once per statement, is skipped while the merge lock is busy, and skips inputs with
exclusions; `partition_by` and the 16,384-row limit make several or small segments per flush. The
plan derives the bound this scheduler actually gives, and the gate measures segment count between
VACUUMs on adversarial workloads: a COPY of many flushes, many concurrent inserters, a partitioned
index, small caps. Where B gives no hard bound, G3 is reported unmet and the missing work goes to
option A (§8). The report uses exact accounting from the manifest's swaps: segments added per
flush, and inputs removed and outputs added per merge. No closed form follows for B. For example,
one COPY of 64 small flushes under `target_segment_count = 128` ends with 64 segments. The earlier
formula here did not follow from the algorithm. Autovacuum's insert
threshold (`autovacuum_vacuum_insert_threshold`, PG13+) runs VACUUM on insert-only tables.

**Errors and interrupts inside the inserter's merge:**
- The merge's `stop` callback watches for a pending interrupt. On cancel or `statement_timeout`
  it abandons the merge: the output is discarded and the in-flight claim is released. Then the
  interrupt is serviced, as it is during today's inline flush.
- Any other error during the merge is an ERROR, as any error in `aminsert` is today. It is not
  swallowed: no silent failures.
- The swap is Generic WAL and survives the inserting transaction's abort, as GIN's cleanup does.
  This is safe because a merge only reorganizes rows that already exist.

**Counters.** These are per-backend and process-local, like `bitbm25.backend_flushes`
(pending.rs:149). They need no shared memory and no new durable state. They count:
- this backend's inserter merges;
- merges skipped because the lock was busy;
- runs left to VACUUM because a segment was above the cap;
- swaps refused by the input check.

A per-index function reads the current segment count from the manifest. The write benchmark reads
the counters from each writer session before it disconnects, as it already does for
`backend_flushes`.

**If B misses G2**, option A (resumable steps) is the next design. It needs its own spec and
approval.

## 5. Regression limits

Each limit compares the same workload on `3896a05` and on the new code, on the same machine, with
the new behaviour switched on. A switch whose limits are not all met ships off, with its numbers
in the README, per the standing rule that every default must pass the gate.

| Operation | How it's measured | Limit | Expected (checks, estimate) |
|---|---|---|---|
| Queries on an index with no pending rows | A10 instruction gate, judged queries | ≤ 1.005× instructions | 1.00× (path untouched) |
| Planning | A10 instruction gate | ≤ 1.005× | 1.00× |
| CREATE INDEX, REINDEX | A10 instruction gate, plus wall clock | ≤ 1.03× | 1.00× (path untouched) |
| Single-row autocommit INSERT p50, default analyzer (`standard`) | 1 client, 5 runs of 2,000 rows, release build | ≤ 1.5× (today 19 µs) | 1.38× (+7.2 µs) |
| Single-row INSERT p50, any shipped analyzer | same, with each analyzer's text | ≤ 3.0× | 1.35× (`whitespace`) to 2.71× (`lindera_ko`) |
| Reference, not a gate: built-in FTS single-row INSERT p50 | same rows, a `tsvector` column from `to_tsvector('english', ..)` plus a GIN index | shown beside ours | analysis at insert in both |
| Write benchmark's 10-row transactions, p50 | `bench/writes.py` | ≤ 1.15× | 1.02–1.15× |
| COPY of 200k rows into a 500k-row index | rows/s | ≥ 0.95× | about 1.0×, since analysis moves out of the flush into the insert |
| Index WAL per inserted row, write benchmark, flushes and merges included | WAL whose block references name the index's relfilelocator: XLOG full-page records (segment pages, written through `log_newpage_buffer`) and Generic records, each counted once, in one scan of the retained WAL from the insert position at the phase's start to the insert position at its end, read once the flush has passed it (insert positions fall between records; a flushed position can fall inside one); all-resource-manager totals beside it; Generic alone is a diagnostic | ≤ 1.10× without positions, ≤ 1.25× with them, against W0; with `merge_on_insert`, ≤ 1.5× against the same configuration with it off | records 0.95× / 1.17×; merges add about one rewrite per row between VACUUMs |
| Index size right after VACUUM | `pg_relation_size` | ≤ 1.02× | about 0.95× |
| Peak index size between VACUUMs | sampled every second | ≤ 1.5× the after-VACUUM size | retired pages from inserter merges wait for `Recycle` |
| Autovacuum time per run on the write benchmark | `log_autovacuum_min_duration = 0` | ≤ 1.0× | lower: fewer, smaller merges left |
| Standby replay lag p99, and standby query p99, during the write benchmark | a local streaming standby; `pg_stat_replication.replay_lag` | ≤ 1.1× | merges ship more full-page images, and each new segment's cache file is built once per standby |
| Per-backend memory for the pending view | peak RSS delta per reader | ≤ 1.5× today's single pending segment | parts sum to about one segment |
| Reads during inserts (top 10, counts, aggregates), at equal achieved write work | write benchmark. Every option off: against W0 with the same `enable_pending_reuse` setting (preservation). A configuration offered for reads during inserts: against W0 with reuse off and with reuse on | ≥ 1.0× | the point of the design |

The plan adds matched gates against `3896a05` for operations this table does not name, each with
an explicit limit: latency of the inserts that flush or merge (not only the global p99), achieved
write throughput, count and aggregate retries during inserts, reads of a static pending list,
concurrent writers' memory, segment debt after a large COPY, waits on the merge lock by manual
VACUUM and concurrent builds, and every shipped tokenizer's single-row INSERT. A run whose writers
fall behind the offered rate is compared at equal committed work, not equal duration.

**Goals as gates**: G1, G2 and G3 on the same runs, at `fsync = on` and `off`.

**The one trade.** The single-row INSERT rows are where the gain and the cost land on different
operations: analysis moves into every INSERT so that readers and flushes stop paying it. Per your
direction this is the user's choice, not an accepted regression. `pending_analyzed = off` keeps
today's insert path byte for byte (§6). The two single-row limits are the ceiling for shipping it
on by default; G4 pushes the cost below them.

## 6. Switches

Index options are settable with `ALTER INDEX .. SET` without a rebuild, since they change no
stored bytes and stay outside the fingerprint, as GIN's `fastupdate` and `gin_pending_list_limit`
do.

| Switch | Kind | Off means | Default |
|---|---|---|---|
| `pending_analyzed` (bool) | index option | inserters store raw text (today) | on if §5 passes |
| `merge_on_insert` (bool) | index option | merges only in VACUUM (today) | on if §5 passes |
| `bitbm25.enable_pending_reuse` | GUC, Userset | one pending segment per query | on if §5 passes |
| `max_mutable_segment_size` | index option (exists) | — | the gate picks from {1, 2, 4, 8} MB |

**Fast searches or fast inserts.** Two index options carry the trade, as GIN's `fastupdate` does
for GIN. The README gets a table with both settings' measured numbers from the gate:

| | Favour searches | Favour single-row inserts |
|---|---|---|
| `pending_analyzed` | on | off |
| `merge_on_insert` | on | off |
| What you get | reads during inserts within 1.5× of reads alone; insert p99 ≤ 50 ms; segment count bounded | today's single-row INSERT median; reads re-analyze new rows; VACUUM alone merges |

No default is assumed for either option. Each ships on only if its whole configuration passes
every §5 row, the single-row INSERT rows included, after G4. If a cost remains, the gate's
measured numbers for both columns come to you and you choose the default. Built-in FTS is the
reference for G4's cost, not a reason to default on. `enable_pending_reuse` is not part of the
trade: it costs inserts nothing, and per-backend parts help readers with raw records too.

A candidate default is one tuple, judged whole: `pending_analyzed`, `merge_on_insert`, the flush
threshold, and `enable_pending_reuse` at the value it was measured with.
- Eligibility (every §5 row) is decided before any choice among tuples.
- A fallback is another tuple judged by the same rules, never a step down that skips them.
- Any code change after judging, fix passes included, needs the full confirmation again.
- Workloads that need options (a tokenizer, positions, `partition_by`) keep them and leave out only
  the options under test. One workload runs with no options at all.

TIN's `tin.index_maintenance_mode` is mapped in the docs: `background` and `foreground` correspond
to `merge_on_insert = on`, and `manual` to `off`. VACUUM still merges in every mode.

## 7. Tests

- **Exactness:**
  - the `add_row` / `add_analyzed` byte-equality property test (§4.1);
  - n pending parts against an independent single-pending-segment reference, comparing every
    score's `f32::to_bits`, not the existing oracle's 1e-5 tolerance;
  - scores before and after an inserter merge, bit for bit, including a merge from a
    transaction that then rolls back;
  - mixed raw and pre-analyzed lists;
  - jsonb paths discovered between parts;
  - `partition_by` flushes from records.
- **Crash:** `kill -9` between the inserter's merge and its swap, and between the swap and the next
  VACUUM. The index verifies (`bitbm25.verify`), claims are reclaimed, and no page is reused early.
- **Interrupts:** cancel and `statement_timeout` during an inserter merge abandon it cleanly, and
  the next flush's merge or VACUUM does it.
- **Locks:** isolation specs cover four cases:
  - `ambulkdelete` and `merge_all` wait behind an inserter merge;
  - inserters skip while VACUUM holds the merge lock;
  - a COPY that flushes many times does one merge;
  - an inserter merge raced against an `ambulkdelete` whose rows it covered.
  - The last also runs with the lock removed (a mutation), to show `ReplaceSegments`'s input
    check refuses the swap and the excluded TIDs never come back.
- **No autovacuum cancel:** an autovacuum worker parked inside `ambulkdelete` with
  `deadlock_timeout` at 20 ms, and an inserter past 4× waiting on it (and, separately, an INSERT
  that brings a new jsonb path). No "canceling autovacuum
  task" is logged, the worker finishes its VACUUM, and the inserter then flushes. This follows
  t/048 (c)'s form.
- **Upgrade:** an index with raw entries, upgraded with the option on, reads mixed lists exactly.
  The previous release's binary errors on a flagged record. With the position limit lowered by a
  test setting: a raw INSERT past it is refused and aborts, and another session then reads,
  flushes, VACUUMs and verifies the index; a record written before the limit was lowered raises the
  named error with REINDEX as the remedy, and REINDEX succeeds once the row is deleted.
- **Standby:** a streaming standby answers exactly through flushes and inserter merges, with
  conflicts governed by `hot_standby_feedback` as today.

## 8. Order of work

1. `analyze_row` and `add_analyzed`, with the property test. Engine only.
2. Records in `aminsert`, the flush and readers' full builds, behind `pending_analyzed`.
3. The per-backend parts (§4.2), behind `enable_pending_reuse`; the parallel leader ships its parts.
4. Gate run for Design 1, against the §5 rows that apply to it.
5. `merge_on_insert`, the merge lock and the counters.
6. Gate run for Design 2, together with the threshold's default.
7. G4: profile `analyze_row` on the gate's rows and cut its cost, with the property test as the
   exactness check. It can run any time after step 2.
8. Follow-on designs, written from steps 4 and 6's numbers. Each gets its own spec and your
   approval, and ships behind a switch held to §5:
   - Design 1 option c (appendable postings), if b leaves reader overhead above noise;
   - Design 2 option A (resumable steps), if B's insert p99 sits above a few ms. It follows GIN's
     incremental cleanup (`ginInsertCleanup`): each step crash-safe and idempotent on its own, with
     nothing for recovery to interpret;
   - a shared pending tail through `GetNamedDSMSegment`, if reader CPU at 8 readers still matters;
   - a merged read view in the cache, if G3's bound still costs reads.

## 9. Calls made after the builder check

A reviewer read this design as its builder would. These answers are the author's calls, not
decisions from the user. The fifth came later, from D3's second review:
1. **Exclusions and the merge lock.** `ambulkdelete` takes the merge lock, and `ReplaceSegments`
   re-checks its inputs' exclusions (§4.3). Without both, an inserter merge racing a bulk delete
   could return freed TIDs.
2. **One merge per statement, in `aminsertcleanup`.** It is not run after every flush, which
   protects COPY throughput and WAL (§5).
3. **The cap splits planned groups into runs that fit**, as `max_merged_segment_size` does. Read
   literally, filtering whole groups would stall merging once one segment sat between half the
   cap and the cap.
4. **Counters are per backend and process-local**, as `backend_flushes` is, with the segment
   count read from the manifest. A cross-backend count would need shared memory, and a durable one
   would need new metapage fields. The anti-goals rule out both.
5. **The 4× wait polls instead of queueing** (§4.3), so no inserter cancels an autovacuum worker.
   The cost: `lock_timeout` no longer bounds that wait. A waiting insert also learns of the
   release up to one sleep late (at most 10 ms, plus scheduling), where a queued one is woken at
   once, and it has no queue position, so a competing holder can take the lock first. The plan
   measures statement completion after a confirmed contended release against W0, per path, with no
   allowance; any cost left goes to you as a trade. The other fix, shortening how long
   `ambulkdelete` holds the structure lock, is left for later because it changes the exclusion
   pass.
6. **No assumed default for `pending_analyzed` or `merge_on_insert`** (§6). This replaces the
   first draft's "on by default". The plan's adversarial review pointed out that on would slow
   every upgrading user's single-row INSERTs by an estimated 1.35–2.71×, which your direction
   rules out unless you choose it. The gate decides; a trade that remains comes to you with both
   columns measured. Cost if wrong: the read gains arrive only after your choice.
7. **Options c and A follow b and B rather than replacing them** (§8). Their gain is measured
   against what b and B leave, and both build on b and B's pieces (parts, records, the merge
   lock). Cost if wrong: the last few percent of reads and a few tens of ms of insert tail arrive
   one stage later.

## 10. Left to the builder

- The record's byte layout, including front coding and how positions are packed.
- The in-memory compaction rule's exact threshold, if measurement favours another ratio.
- The merge lock's tag.
- The counter function's name and columns.
- Whether `analyze_row` reuses one buffer per backend.
- Which test files hold each test.
- Whether `ambulkdelete` builds missing cache files before it takes the structure lock, which
  would shorten its hold after a cache wipe. Today it builds them under the lock (D3's third
  review).
