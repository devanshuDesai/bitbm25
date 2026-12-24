# pg_bitbm25: the Postgres extension, design

Status: draft for approval, 2026-11-20. Revised 2026-11-23 after a builder check and adversarial
reviews (Codex GPT-6.2-Sol, Grok 4.7). Revised 2026-11-25 to use only the engine contract
(`2026-11-25-engine-contract-design.md`): the extension no longer asks anything of the engine beyond
that API, and nothing here depends on how the engine lays out rows.

## Intent

bitbm25 is an exact-BM25 kernel designed to be hosted, and Postgres was the first host it was shaped
for (see `2026-11-19-core-engine-design.md`). This round builds that host: a pgrx extension that adds
a `bitbm25` index access method, so a Postgres table gets ranked full-text search with the core's
block-max pruning, kept by Postgres in its own pages, write-ahead log, replicas and backups.

The project aims at reputation and broad use with no lock-in. The long-term target is **almost full
feature parity with PlanetScale's TIN, at least 2x faster than ParadeDB's pg_search**. TIN is
proprietary and cannot be run here, so pg_search, the open competitor already in open-search-bench,
is what we measure against. The SQL surface follows TIN's as closely as possible, so TIN users and
TIN documentation carry over.

This round is the first step towards that target: storage, writes, VACUUM, replicas and the scan,
plus boolean search and exact scoring. Phrases and the rest of TIN's query language come in later
rounds, listed under "Road to parity".

## Goals (this round)

1. **TIN's SQL shape.** `col ==> 'query'`, `bitbm25.score(ctid)`,
   `ORDER BY bitbm25.score(ctid) DESC LIMIT k`, `count(*)`, and TIN's `WITH` option names.
2. **Exact BM25.** Every score equals brute-force BM25 over the rows the index holds (see
   "Statistics"), up to f32 rounding. No approximation anywhere.
3. **A normal Postgres index.** Crash safe, replicated by streaming replication, included in base
   backups, consistent with MVCC snapshots and SERIALIZABLE, cleaned up by VACUUM, rebuilt by REINDEX,
   and buildable with `CREATE INDEX CONCURRENTLY`.
4. **Writes while searching.** INSERT, UPDATE and DELETE work at any time, and new rows can be found
   as soon as they commit.
5. **`CREATE EXTENSION` is the only setup.** No `shared_preload_libraries` and no restart, if the
   first spike confirms this is possible (see "Loading").
6. **At least 2x pg_search** on the Wikipedia benchmark (5M documents, ParadeDB's 302 query texts),
   for OR and AND top-10 and for counts, at 1 and 8 clients, with every query completed and correct.

## Non-goals (this round)

- Phrases, positions and all positional operators. Decided: ship without phrases. The engine
  already stores positions and answers phrases, so they are the first round after this one, once
  the storage design here has proven itself.
- Prefix, wildcard, fuzzy, range, regex, boosts, `AT LEAST n OF`, `*`, `ANY (ARRAY[...])`.
- `tin.max_score`, `score_stop_words`, elision (`dense_ratio`), per-query k1/b, highlighting,
  `tokenize`/`score_inspect`.
- More than one `==>` per table in a query, `==>` under `OR` or `NOT` in SQL, query text taken from
  another table in the same query (`p.body ==> t.q`, which needs a rescan per outer row), and more
  than one bitbm25 scan in a query that uses `score`.
- citext, partitioned tables (may work; not tested this round), parallel build and parallel scan.
- A background worker. Merges run in VACUUM (decided).

## Anti-goals (failure even if it works)

- Wrong rows or wrong counts. Any result that differs from what a sequential scan would return, under
  any interleaving of writes, VACUUM, crashes and replica replay.
- Approximate scores, or a slower core scoring loop.
- Lock-in: anything that needs PlanetScale's or ParadeDB's names, code or services. TIN's syntax is
  followed; its names (`tin`, `tin.score`) are not used.
- Silent differences: a query analyzed differently from its index, or a valid TIN query or option
  that runs but means something other than it does in TIN.
- Postgres types or pgrx in the core crate.
- Depending on anything the engine contract doesn't promise: row numbers, row order, byte layouts
  of segments or exclusions, or the order in which the engine asks for visibility.

## Constraints

- pgrx, Rust. Postgres 17 and 18 (the benchmark's ParadeDB image runs 18.6).
- All downloads and builds stay on `/Volumes/ExternalData`: `CARGO_HOME=/Volumes/ExternalData/XDG/cargo`
  and `PGRX_HOME` under `/Volumes/ExternalData` (by default `cargo pgrx init` downloads and builds
  Postgres into `~/.pgrx`). Docker builds run in the Colima VM on `/Volumes/ExternalData`.
- The extension uses the engine only through the engine contract. What it needs that the engine
  doesn't offer yet is implemented on the engine's side as part of that contract, never as a
  Postgres-specific engine change.
- Postgres's and Rust's own mechanisms first: generic WAL, the visibility map, `pgsql_tmp`,
  injection points and the isolation tester, before anything home-made.
- Little-endian 64-bit only, as the core.

## Approaches considered

**Where the extension lives.** A `pg/` crate in the bitbm25 repo (chosen), or its own repo. While
the core's API is young, one change often spans both, and one repo keeps them in one commit. ParadeDB
keeps pg_search in one repo with its tokenizers for the same reason. It can move out later. (My call;
not contested.)

**SQL surface.**
- *TIN's syntax: `==>` with plain query text, `bitbm25.score(ctid)` (chosen by the user).* It needs
  a custom scan, as TIN and pg_search have: Postgres can only skip sorting for
  `ORDER BY score(ctid) DESC LIMIT k` if a plan node declares that order. Counts also need custom
  planning: computing `count(*)` inside the scan from block popcounts and the visibility map, rather
  than handing every match to Postgres, is how pg_search wins counts.
- *The query names its index* (`body @@@ bitbm25.query('idx', 'text')`, as pg_textsearch's explicit
  form). Works under every plan with no planner code, but is clunkier and unlike TIN.
- *Plain text with a planner hook that finds the index.* Nicer SQL than the above, but breaks
  outside index scans and with two indexes on one column. Superseded by the TIN choice.

**Where inserted rows go, and when segments merge.**
- *A pending list in index pages, merges in VACUUM (chosen by the user).* Inserts append to pages;
  queries treat those rows as one small in-memory segment; the insert that pushes the list past its
  limit turns it into a segment. Autovacuum, which already runs in the background, merges. Costs an
  occasional slow insert.
- *One segment per statement.* Cheap for bulk loads, but single-row inserts make thousands of tiny
  segments that must be merged eagerly.
- *Our own background worker.* Smoothest insert latency, but needs `shared_preload_libraries` and a
  restart. Can be added later if write benchmarks call for it.

**How segments are stored** was settled by the core spec: each segment's contiguous bytes are kept in
Postgres pages (for recovery, replicas and backups) and copied once into a local cache file that every
backend maps, rather than reworking the format into 8 KB chunks.

**How pages are reused.** Postgres's free space map (chosen against): after a crash it can still list
a page as free that WAL replay has put back into use, so it is only a hint. A free list we WAL-log
ourselves (chosen) is exactly as durable as the data it describes. Never reusing pages until REINDEX
is simplest but makes every merge grow the file.

## Design

### Layout and names

- Crate `pg/` in the bitbm25 repo, depending on the core by path. Not a member of a workspace with
  the core, so `cargo test` at the root never needs Postgres.
- Extension `pg_bitbm25` (`CREATE EXTENSION pg_bitbm25`), following `pg_search` and
  `pg_textsearch`. Access method `bitbm25`, functions in schema `bitbm25`, the `==>` operator and the
  default operator class for `text` in the schema the extension is created in, so `body ==> '...'`
  works without qualifying. (My call; the crate and control file names follow from pgrx.)

### SQL surface

```sql
CREATE EXTENSION pg_bitbm25;

CREATE INDEX posts_body_idx ON posts USING bitbm25 (body)
  WITH (k1 = 1.2, b = 0.75, tokenizer = 'unicode', stemmer = 'en');

-- ranked
SELECT id, bitbm25.score(ctid) AS score
FROM posts
WHERE body ==> 'apple AND NOT grape'
ORDER BY score DESC
LIMIT 10;

-- counted
SELECT count(*) FROM posts WHERE body ==> 'apple OR grape';
```

- `text ==> text → boolean`. The left side is the indexed column, or an expression matching the
  index's expression exactly (as in TIN and any expression index). The right side is query text that
  is fixed for one execution: a constant, a parameter (`$1`), or a stable expression referencing no
  table. NULL rows are not indexed and never match.
- `bitbm25.score(tid) → real`: the row's exact BM25 score for the `==>` on its table. TIN's default
  `tin.score` drops common terms; ours is always exact, like `tin.full_score`. Extra arguments
  (TIN's `dense_ratio`, `k1`, `b`, ...) are refused with "not supported".
- `score` works anywhere in the query above its table's scan: in the select list, `ORDER BY`, joins,
  subqueries and window functions (`SELECT p.id, bitbm25.score(p.ctid) FROM posts p JOIN authors a
  ...`). See "Scores".
- Works in `UPDATE`, `DELETE` and `SELECT ... FOR UPDATE/SHARE`. When a concurrent update makes
  Postgres re-check the new version of a row (READ COMMITTED), the scan re-checks it against the
  query, and its score is NULL, as TIN documents for this case. See "Re-checks".
- **Outside a bitbm25 scan**, `==>` and `score` raise an error, as TIN's `score` does. The planner
  hook (below) makes the scan the only plan for any table with a top-level `==>`, and raises the
  error at plan time when there is no eligible index:
  `==> on posts.body needs a bitbm25 index on that column`. Called directly (say
  `SELECT 'a' ==> 'a'`), the functions raise `==> can only be used with a bitbm25 index scan`. This
  avoids guessing an analyzer. (My call.)
- `EXPLAIN` shows `Custom Scan (bitbm25)` with the index name and query.

### Query language: a subset of TIN's

| Syntax | Meaning |
|---|---|
| `apple`, `CONTAINS apple` | a term, analyzed like the index; a word that yields no terms (punctuation) is dropped |
| `apple grape` | AND (juxtaposition is AND, as in TIN) |
| `A AND B`, `A OR B`, `A AND NOT B` | boolean; keywords only in upper case, lower-case `and` is a term |
| `( ... )` | grouping |
| `[mango plum pear]`, `[mango, plum]` | OR of the terms (TIN's alternatives) |
| `ALL OF [a b c]` | AND of the terms |

- Precedence, loosest first: `OR`, `AND` (explicit or implicit), `AND NOT`. Left-associative.
- `NOT` only inside `AND NOT`; a bare `NOT` is an error. `-` is not negation (TIN's rule).
- **A word that analyzes to several terms is refused** (`wi-fi`, and `-apple` under the `whitespace`
  tokenizer if it keeps the hyphen): TIN searches those as adjacent terms, a phrase, so ANDing the
  parts would silently match `wi signal fi`. The error says phrases are not supported yet and
  suggests `wi AND fi`.
- Text with no terms left matches nothing. `""` and `[]` are parse errors.
- Every other TIN construct (quotes, `_`, `~`, `*`, `?`, `TO`, `MATCHES`, `^`, `THEN`, `NEAR`,
  `WITHIN`, the span relations, `IN FIRST ...`, `AT LEAST`) is an error naming the construct:
  `phrases ("...") are not supported yet`. A valid TIN query either means what it means in TIN or
  is refused.
- Scoring is the core's: the sum of the BM25 scores of the positive terms the row contains.

This grammar is the engine contract's `Query::parse_tin`, so every host can speak it. The engine's
own `Query::parse` grammar (adjacent words ORed, `-word` as NOT) is left as it is.

### Index options

Set with `WITH (...)`, validated at `CREATE INDEX` and `ALTER INDEX ... SET`.

| Option | Values | Default | Core equivalent |
|---|---|---|---|
| `k1` | real, 0 to 1000 | 1.2 | `Params::k1` (TIN allows up to 10000; above 1000 is refused) |
| `b` | real, 0 to 1 | 0.75 | `Params::b` |
| `tokenizer` | `unicode`, `whitespace` | `unicode` | `standard`, `whitespace` |
| `case_folding` | `fold`, `preserve` | `fold` | analyzer switch (contract) |
| `accent_folding` | `fold`, `preserve` | `fold` | analyzer switch (contract) |
| `stemmer` | TIN's codes: ar da nl en fi fr de el hu it no pt ro ru es sv ta tr | none | `stem=<language>`; needs `case_folding = fold` |
| `graphemes` | `emoji` only | `emoji` | standalone emoji kept as terms (contract) |
| `long_tokens` | `split` only | `split` | tokens over `max_token_bytes` split (contract) |
| `max_token_bytes` | int, 4 to 2692 | 256 | as above |
| `max_mutable_segment_size` | bytes, at least 131072 | 4194304 | pending-list limit (below) |
| `dead_percent_threshold` | real, 0 to 1 | 0.2 | rewrite a segment once this share is deleted |
| `engine_tuning` | text | empty | the contract's `tuning`, passed through; for experiments, not a TIN option |

- The defaults reproduce TIN's default analysis, and the compatibility tests check it against
  Lead for both tokenizers (see "Verification"). Other values of `graphemes` and `long_tokens`,
  and every other TIN option (`score_stop_words`, `position_gaps`, `initial_segment_count`,
  `target_segment_count`, `max_merged_segment_size`), are refused with "not supported yet".
- `dead_percent_threshold` defaults to 0.2, not TIN's 0.5, because deleted rows count toward the
  statistics until rewritten; 0.2 is the core's `Collection` rule. (My call.)
- The core bakes k1 and b into stored bounds, and the analysis options into stored terms. The
  metapage records the values the segments were built with, and the contract's `ANALYSIS_VERSION`,
  and flushes and merges use those. If the running engine's `ANALYSIS_VERSION` differs, or it
  can't read a segment's format version (`Incompatible`), queries fail with
  `the index was built by another version of pg_bitbm25; run REINDEX`. If
  `ALTER INDEX ... SET` changes k1, b, or any analysis option, queries fail with
  `run REINDEX after changing k1, b or analysis options` until a REINDEX. (TIN reads k1/b at query
  time without a rebuild; that is on the parity list.) The two segment options take effect
  immediately.

### Row ids

A row's ctid `(block u32, offset u16)` packs into the core's u64 id as `block << 16 | offset`. Id
order is then heap order: ties go to the lower ctid (the contract's tie rule), and sorting matches by
id gives sequential heap reads. A heap page is the ids `[block << 16, block << 16 | 0xFFFF]`, which
is what the extension's `Visibility` answers about (see "Count").

How a segment orders its rows is the engine's business. The extension adds rows in whatever order
the heap scan or the pending list gives them and never relies on any order coming back.

### Storage in index pages

All index data lives in the index's main fork, in page chains. **Every page carries a stamp** in its
special space: the kind of chain, the chain's id (a u64 never reused within one build of the index),
and the page's position in the chain. Readers check the stamp under the buffer lock before using a
page's contents or following its link. A scan never switches to a newer index state partway through,
since that would duplicate or skip rows. So a mismatch is an error: data corruption on a primary,
where page reuse waits for every snapshot that could need the page, and a retryable cancel on a
replica (see "Replicas"). Chains are:

- **Metapage (block 0):** layout version; the index's *incarnation*, a random u64 chosen at every
  build (`CREATE INDEX`, `REINDEX`, and the rebuild inside `TRUNCATE`); the options the segments were
  built with (analyzer text form, `ANALYSIS_VERSION`, k1, b); the next chain id; a generation counter bumped on every
  structural change; the pending list's head, tail, row count and bytes; the first page of the
  current manifest; and the in-flight allocations (below).
- **Manifest:** the segment list and the retired-chain list, as a chain of pages, replaced
  copy-on-write (a new manifest chain, then one metapage update). It can grow to any length. Each
  segment entry holds: segment chain id, first page, byte length, rows, the engine's format version,
  exclusion chain id and first page (or none), excluded count, the exclusion's CRC32, and the core
  header's CRC32.
- **Segment:** a segment's bytes, opaque to the extension, written by `Builder::write_to` or
  `Merge::write_to` into an `io::Write` that fills pages.
- **Exclusion:** one per segment with deletes: the bytes of the engine's `Exclusion`, opaque to the
  extension. Never edited in place: VACUUM writes a new chain and swaps it in with a new manifest.
- **Pending list:** `(ctid, text length, text bytes, CRC32)` entries, appended. Long texts span
  pages. The text is stored detoasted, so flushing never depends on the heap tuple still existing.

Checksums remain as the corruption check (segments by the core's checksums, exclusions by the CRC in
the manifest, pending entries by their own CRC); stamps are the reuse check.

**WAL.**
- `CREATE INDEX` and `REINDEX` write through Postgres 17's bulk-write API. It logs full page images
  and works only on a relation no other backend uses yet. The build finishes it before the index
  accepts inserts.
- Flushes and merges write new chains through shared buffers, logged as full page images. They use a
  bulk-write buffer ring, so a large merge doesn't evict the cache. A merge writes WAL equal to its
  output.
- The metapage, manifest swaps and pending appends use Generic WAL. A record can cover at most four
  pages, and Generic WAL zeroes the gap between `pd_lower` and `pd_upper`, so pages are laid out with
  data below `pd_lower`.
- **Allocation is claimed before it is written.**
  1. A writer (flush, merge, exclusion swap, long pending entry) takes pages off the free list, or
     extends the file, and records them as in-flight under its transaction id. That's one small WAL
     record, under the metapage lock.
  2. It writes the pages.
  3. It publishes them, moving them from in-flight into the manifest or the pending list.

  Two writers can never claim one page, and a crash between steps 1 and 3 orphans nothing. VACUUM
  returns in-flight pages whose owner is no longer running to the free list; after a crash, that is
  all of them.
- A pending entry longer than one record can cover follows the same pattern. Overflow pages are
  claimed, written and stamped, then linked in with one final record.
- No custom resource manager (that would need `shared_preload_libraries`). Crash recovery, streaming
  replicas, PITR and base backups use Postgres's own replay.
- Unlogged indexes get an init fork holding an empty metapage, itself WAL-logged, as GiST does.

**Page reuse, without the free space map.**
- Chains dropped by a merge or an exclusion swap, and pending pages emptied by a flush, go on the retired
  list. Each carries a horizon taken with `ReadNextFullTransactionId()` when it is unlinked.
- Once no running snapshot can predate that horizon (nbtree's rule for deleted pages), VACUUM moves
  the chain's pages to a free list. The free list is kept in the manifest, so it is WAL-logged with
  everything else.
- New chains take pages from the free list before extending the file, through the in-flight claim
  above.
- **Manifest swaps are deltas.** Under the structure lock and the metapage's exclusive lock, every
  swap rereads the current manifest and pending state, and changes only what it is responsible for:
  - a flush adds its segment and moves the pending head past the entries it flushed;
  - an exclusion swap replaces those exclusions;
  - a merge replaces exactly its input segments.

  Segments added since the operation began stay, and the pending tail is never rewritten, so rows
  inserted during a VACUUM, a merge or `CREATE INDEX CONCURRENTLY`'s validation are never dropped.
- The index never shrinks except through REINDEX, as with TIN.

### Cache files

- **Path:** `$PGDATA/bitbm25_cache/<tablespace oid>/<database oid>/<relfilenumber>-<incarnation>/<segment chain id>-<header crc>.seg`.
  An unlogged index's directory also names the server's start (`-<start>`): its files are never
  synced, so each start of the server begins a new directory.
- **Stamp file.** The cache root holds the cluster's system identifier, its current timeline and
  `fsync`'s setting; under `fsync = off` it also holds the server's start time. When any of them
  changes (a restored backup with a new timeline, PITR, promotion, `pg_rewind`; `fsync` turned on
  or off; under `fsync = off`, any start of the server, the only way past an OS crash), the whole
  cache is deleted before use. Within one history, the incarnation and chain id identify a
  segment's content exactly, and the header CRC in the name is a second check.
- **Durability** (decision 24). With `fsync = on` a cache file is synced as Postgres syncs its own
  files (`pg_fsync`) before it is renamed into place, so a file is whole or absent after a crash
  whenever Postgres's own files survive it. Its directory is not synced, since a lost entry is an
  absent file, which the first query builds again. Only CREATE INDEX and REINDEX sync it, once at
  their end, because there a lost entry would cost a copy of the whole index. On macOS, power loss
  needs `wal_sync_method = fsync_writethrough`, as it does for Postgres's files (`fsync` there
  doesn't flush the drive's cache). With `fsync = off` nothing is synced and the stamp wipes the
  cache at every start of the server; a crash-restart of the backends under the same postmaster
  loses nothing the OS holds and keeps it. The files of unlogged and temporary indexes, which no
  crash preserves, are never synced; an unlogged index that a crash reset to its init fork takes a
  new incarnation before it publishes, so it never names a file an earlier reset named.
- **Written by the publisher** (lead decision 24). A build, a flush and a VACUUM merge write the
  new segment's file from the bytes they hold (a build's segment file, a flush's buffer, a merge's
  output teed as it streams into pages) to a temporary name, check its CRC against the chain's,
  and sync it, before the structure lock wherever the bytes exist before it (a build's, a merge's;
  a flush's exist only under it). Under the lock each file is renamed into place just before the
  swap that publishes its segment; a publication that fails between the two removes its files. A
  publisher that can't write the file logs it and publishes anyway. Of an inserter's flushes only
  the first of a top-level transaction writes its files, unless the index has `merge_on_insert`; the
  first query that needs the others builds them. A VACUUM's flushes always write theirs, since its
  bulk delete and merges read them.
- **Strays.** No publisher flushes WAL. So a crash can lose the allocation of a chain id and leave a
  file that bears it, and a later segment with the same id and CRC gets that file's name. Every
  publisher, with a file of its own or without, therefore clears its segment's path under the
  structure lock just before the swap: it unlinks what is there, and syncs the directory only if
  something was. If something is there and can't be removed for good, or nobody can tell, that is an
  error, and nothing is published. The swap takes only segments cleared so. A publisher that finds
  nothing relies on every earlier removal being on the disk. A sweep therefore unlinks and syncs
  while it holds the structure lock, because a merge takes its chain id before it takes that lock,
  and it leaves a file whose chain id is still to be handed out. It doesn't sync for the files the
  manifest names as retired segments', whose ids are spent. A wipe of the whole cache is synced
  before the new stamp is written.
- **Damaged files.** A file whose bytes differ from its segment's is removed, or replaced by the one
  built from the pages, and the directory is synced: queries don't see damage past the header, so a
  crash must not bring that file back.
- **Built on first use** when there is no file (a wiped cache, a crash, a replica, a publisher's
  failure). One backend builds it under a heavyweight lock on the chain's first page; the others
  wait for that lock as for any Postgres lock (`pg_locks`, `pg_blocking_pids`, the wait event
  `Lock:page`; `lock_timeout`, `statement_timeout` or a cancel ends the wait, and the deadlock
  detector sees it); a builder that errors or exits leaves the lock to the next. A VACUUM
  (`ambulkdelete`, `amvacuumcleanup`, its merges) never takes or waits for that lock: it builds a
  missing file itself, through a temporary name of its own. So no query waits on an autovacuum
  worker (Postgres cancels one that blocks a lock past `deadlock_timeout`, losing its heap pass;
  GIN's pending-list cleanup avoids that the same way), and no VACUUM waits on a query while it
  holds the structure lock. Its cost is a duplicate build when a query builds the same file at the
  same moment (after a wipe, where the queries and an autovacuum worker walk the same segments in
  order). Every builder writes the same bytes. A replaced file stays allocated, unseen by `du`, for
  as long as anything maps it, so where the file system makes hard links a build never replaces a
  good file in place: the later builder uses the file it finds and drops its own, and the one file
  a build replaces is one it finds damaged (two builders that both find the same file damaged can
  still, within microseconds, replace the good file the other has just put in place). Where the
  file system makes no hard links, a build falls back to the rename, and two builds at once can
  then replace a mapped copy, held until its mappers exit. The builder:
  1. copies its page chain, checking stamps, into a temporary file created exclusively (O_EXCL),
     named with its pid, its backend's start and a random suffix;
  2. runs `verify` on the copy;
  3. puts it in place: `pg_fsync`, then a hard link to its name (`link`, which never
     replaces a file; the rename when `link` fails with anything but EEXIST or ENOENT, as where the
     file system makes no hard links: ENOSYS, EPERM, ENOTSUP and others) and the temporary name
     removed (a failed sync leaves no file).

  A link, rename or open that finds the directory gone builds the same segment again from its
  pages. Then every backend maps the file (`Segment::open`), so the only in-memory
  copy is the OS page cache, shared by all backends. Writing and syncing a file report the wait
  events `Bitbm25CacheFileWrite` and `Bitbm25CacheFileSync`, registered where a failure can be
  caught: a cluster with no room for another custom wait event reports them as `Extension`.
- **Per-backend cache:** keys include the full relation locator, the incarnation, and the chain id.
  That covers opened segments, exclusions, and the pending list's in-memory segment (keyed
  by the pending list's head, tail and generation). Each scan reads the metapage and reuses whatever
  still matches. A query also keeps the segment list it read, one for an index, with the locator,
  incarnation and generation it was read at: every swap raises the generation, so while they are the
  metapage's a query reads no page of the manifest. VACUUM, every writer, `verify` and the inspection
  functions read and check those pages each time.
- **Cleanup:**
  - On the primary, VACUUM deletes the cache files of the segments it retired, when it recycles their
    pages.
  - A sweep, run at most once per backend per minute when it opens an index, does the same on
    replicas, and for dropped or rebuilt indexes. It removes final files whose segment is absent from
    the manifest read again under the structure lock (publishers rename their files into place
    under it and publish them before releasing it, so such a file is retired or orphaned by a
    publication that crashed), and syncs the removal of an orphan before it releases the lock. It also
    removes temporary files whose pid is no longer running or that were made before the server
    started, and directories whose relfilenumber or incarnation no longer exists.
    A sweep never fails the query that ran it: its errors are logged. A cancel or a
    `statement_timeout` that arrives during it still ends the query, as PL/pgSQL's `WHEN OTHERS`
    never catches one (nor an assertion failure).
  - A backend that still needs a removed file rebuilds it.
- Cache files are neither WAL-logged nor meaningfully backed up. A base backup copies them, which is
  harmless given the stamp file, and missing ones are rebuilt. Disk use is index pages plus cache,
  about twice the segment bytes, as the core spec accepted.
- `bitbm25.verify(index regclass)` reads every chain from pages and from the cache and checks
  stamps, checksums, and that the two copies agree.

### Locks

- **Metapage content lock:** share to read, exclusive for brief updates.
- **Structure lock** (a heavyweight lock on the index): every change to the segment list or the
  exclusions holds it. That means every flush, all of `ambulkdelete`, and the swap at the end of a merge.
  Inserters take it conditionally and otherwise just append, unless the pending list has reached four
  times its limit, in which case they wait for it and flush (backpressure).
- **Lock order:** the structure lock first, buffer locks after. No backend waits for the structure
  lock while holding a buffer lock. An inserter that finds the list over the hard limit releases
  the metapage, waits for the structure lock, and retries its append.
- One VACUUM per table at a time, and `CREATE INDEX CONCURRENTLY`'s validation never alongside a
  VACUUM, both guaranteed by Postgres's own table lock.
- Scans take no lock beyond reading the metapage and pages briefly, so they never block VACUUM,
  flushes or merges.

### Building (CREATE INDEX, REINDEX)

- `table_index_build_scan` feeds `Builder::add(ctid_u64, text)` through its callback. That way the
  build gets the TIDs Postgres's index fetches expect (HOT chain roots), and Postgres's handling of
  broken HOT chains, which marks the index for `indcheckxmin`.
- When `Builder::memory_bytes()` passes `maintenance_work_mem`, the builder is written as a segment
  with `write_to`, and a new one starts. At the end, segments are merged as `merge_plan` says.
  A synchronized scan that wraps around needs no special case.
- `CONCURRENTLY` works through Postgres's standard machinery: inserts during the build, then
  validation, which calls `ambulkdelete` with a callback that collects every TID the index holds. The
  structure lock and the pending flush at the start of `ambulkdelete` make that set complete and
  coherent.
- Single-threaded this round. Parallel build is on the parity list.

### Inserts and the pending list

- `aminsert` appends `(ctid, text)` to the pending list (Generic WAL). UPDATEs that change the
  indexed text insert the new version. HOT updates don't call the index, and can't change the text.
- **Flushing.** When the list passes `max_mutable_segment_size` bytes or 16,384 rows (TIN's
  thresholds), the inserting backend tries the structure lock. With it, it:
  1. builds and writes a segment from the pending entries up to the tail it saw;
  2. in one manifest swap, adds the segment and advances the pending head past those entries.

  Inserts arriving meanwhile keep appending after that point. A flush only adds a segment; it never
  merges or replaces one.
- Flushes aren't transactional, and needn't be. Rows from aborted or uncommitted transactions sit in
  the index until VACUUM, and the heap visibility check hides them, as in every Postgres index.
- **Queries see pending rows** as one more segment. Each backend builds an in-memory `Segment`
  (`Builder::finish`) from the pending entries, with the index's analyzer and params, cached until
  the pending list changes, and passes it to the core with the real segments. Statistics, scoring and pruning are then uniform
  across all rows, with no special case in the core.

### VACUUM

- **`ambulkdelete`** (dead row ids from the heap) holds the structure lock throughout:
  1. Flushes the pending list, so every row is in a segment.
  2. For each segment, calls `Segment::exclude(current, |id| callback(id))`: the engine asks about
     each row not already excluded. Rows already excluded stay excluded, so repeated rounds in one
     VACUUM are idempotent.
  3. Writes changed exclusions as new chains and publishes them in one manifest swap before returning.

  Postgres reuses dead ctids right after this call. WAL order guarantees the swap is durable before
  any heap record that reuses them. A scan that started earlier, with the old exclusions, is still safe
  for heap fetches: a row that reuses a ctid was inserted after the scan's snapshot, so the snapshot
  can't see it (the reason nbtree drops its pins for MVCC scans). Only the visibility-map count needs
  more care; see "Count".
- **`amvacuumcleanup`** (every VACUUM that doesn't skip index cleanup, including insert-only
  autovacuums that skip bulk-delete; a no-op for `ANALYZE` alone):
  1. Flushes the pending list.
  2. **What to merge:** `merge_plan` over the manifest's segments (rows, excluded, bytes), oldest
     first, with `dead_percent_threshold`. The contract bounds the segment count and rewrites per
     row. A group whose `Merge::memory_needed()` exceeds `maintenance_work_mem`
     (`autovacuum_work_mem` in autovacuum) is skipped.
  3. Each merge runs without the structure lock: `Merge` over the group's segments and exclusions,
     so excluded rows are dropped, with `maintenance_work_mem` as its memory, a scratch directory in
     the tablespace's `pgsql_tmp` (which Postgres empties at startup), and the interrupt check. It
     writes straight into a claimed page chain. Only this VACUUM can change exclusions, and flushes
     only add segments, so its inputs can't change underneath it.
  4. Takes the lock to swap the manifest. Old chains go on the retired list.
  5. Moves retired chains past their horizon to the free list, and deletes their cache files.
- With `INDEX_CLEANUP OFF`, or when the wraparound failsafe skips index work, nothing is flushed or
  merged; the next normal VACUUM catches up, and inserters keep flushing.
- Deleted rows still count toward BM25 statistics until their segment is merged or rewritten (see
  "Statistics").
- Merges stream to their output, so what they need in memory grows with rows and the largest term,
  not with the segments' total size. A group whose `memory_needed()` still exceeds the budget is
  skipped and its deleted rows wait; REINDEX clears them.

### The scan

**Loading.** Planning needs hooks: `set_rel_pathlist_hook` for scans and `create_upper_paths_hook`
for counts. The plan: the extension's library loads when the planner opens a bitbm25 index while
collecting the table's indexes, before paths are built. Its `_PG_init` then installs both hooks in
time for that same planning.
- On a fresh connection querying a table with no bitbm25 index, nothing loads the library at plan
  time, so the missing-index error comes from `==>` at execution instead. That is acceptable.
- The first task of the implementation is a spike confirming all of this on Postgres 17 and 18, with
  fresh connections, an eligible index, a missing one, and each score shape.
- If it doesn't hold, the fallback is to document `shared_preload_libraries = 'pg_bitbm25'`. The
  pinned pg_search 0.26.6 requires preloading, so neither outcome puts us behind it.
- The scan, `==>` and `score` are marked parallel-unsafe this round. `score` is `STABLE`, not pgrx's
  default `VOLATILE`, since a volatile expression can't be a sort key, and Postgres would then sort
  every match under `LIMIT`.
- **Hooks chain.** Both hooks are single function pointers that other extensions also set (the
  benchmark server preloads pg_search, which sets both). `_PG_init` saves the previous pointer and
  calls it first, as pg_search does, and registers the custom scan methods once.

**Planning** (`set_rel_pathlist_hook`):
- **Applies to:** a plain table with a top-level restriction `col ==> q`, where `q` doesn't reference
  the table.
- **Eligible indexes** come from the planner's own index list for the table, which already leaves out
  invalid indexes and those not yet usable under `indcheckxmin`. An index is eligible if its column
  or expression matches `col` and, for a partial index, the query's conditions imply its predicate.
  Several eligible indexes with the same analysis and k1/b: the planner picks the smallest. With
  different settings: error, naming them. The chosen index is recorded in the plan, so dropping or
  rebuilding it invalidates cached plans, and is opened and locked at execution.
- **Errors at plan time:** no eligible index (the message names the column, and says when a partial
  index exists whose predicate the query doesn't imply), more than one `==>` on the table, a `==>`
  under `OR`/`NOT` in SQL, `INSERT ... ON CONFLICT` with `==>`, and `score` used with two bitbm25
  scans in one query. All but the first are "not supported yet".
- **Paths:** the hook replaces the table's paths with custom scan paths: one unordered, plus one
  ordered `bitbm25.score(ctid) DESC` when the query asks for that order. The planner then needs no
  Sort, and `LIMIT` stops the scan early. Other restrictions are applied as filters after the heap
  fetch. Expressions the scan evaluates (the query, the indexed expression) go in its
  `custom_exprs`.
- **Row estimates** come from the index's own document frequencies when `q` is a constant, and a
  fixed fraction otherwise.

**Counts** (`create_upper_paths_hook`): for `SELECT count(*) FROM t WHERE col ==> q` with no other
restriction, grouping or join, the aggregate itself is replaced by a custom scan that returns the one
count. Other shapes count through the ordinary scan.

**Scores.**
- `bitbm25.score(ctid)` stays a function call everywhere, and reads the scan's state. It isn't
  rewritten into a scan output column: a re-check row comes from the heap slot, which wouldn't carry
  that column.
  - At the scan, it reads the score of the row just returned.
  - Above the scan (after a join, a sort, or in a subquery), it looks the score up in the scan's map
    from returned tuple to score. The map is keyed by the TID of the tuple the scan returned, which
    can differ from the posting's id under HOT, and is kept only when `score` appears above the scan.
  - On a re-check row, the entry is set to NULL before filters and projection run.
- With at most one scored bitbm25 scan per query, the lookup is never ambiguous.
- The ordered path's sort key is that same function expression, so it matches the query's
  `ORDER BY` and `LIMIT` stops the scan.

**Execution:**
1. Under SERIALIZABLE, first take a predicate lock on the whole table with the query's snapshot,
   before reading anything. Then conflicting inserts are detected even when the scan finds nothing.
   The count scan does the same, and tuple fetches also run Postgres's usual conflict checks.
2. Read the metapage under a share lock and copy the manifest's segment list, the pending state and
   the generation.
3. Check that the index's current options match the built ones.
4. Get segments, exclusions and the pending segment from the per-backend cache, building cache files
   if needed. Evaluate `q`, parse it with `Query::parse_tin` and the index's analyzer, and make a
   `Search` over those parts, with an interrupt closure that reads Postgres's pending-interrupt
   flag (no Postgres calls inside the engine). An `Interrupted` result is followed by
   `CHECK_FOR_INTERRUPTS()`, which raises the cancel or timeout.
5. Choose the mode:
   - **Ordered** (score order declared): `Search::cursor`, kept in the scan state (it owns its
     parts). Each id is fetched from the heap with the query's snapshot (following HOT chains);
     invisible rows are skipped, visible ones returned with their score. Filters from other
     conditions apply after the fetch, and the cursor keeps going until the plan stops asking.
   - **Unordered, score used:** drain the cursor, sort by id, and fetch in heap order.
   - **Unordered, score unused:** `Search::for_each`, sort ids, fetch in heap order.
   - **Count:** see below.
6. On rescan, reset the cursor and all per-row state.

**Engine errors** map by `io::ErrorKind`: `InvalidInput` to `syntax_error` for query text and
`invalid_parameter_value` otherwise, `Unsupported` to `feature_not_supported`, `InvalidData` with
`Incompatible` to the REINDEX error above, other `InvalidData` to `index_corrupted`, `Interrupted` as
above, and `OutOfMemory` (merges only) to skipping that merge. A panic, the engine's or a host
closure's, becomes an ERROR through pgrx.

**Count.**
1. The scan calls `Search::count` with its own `Visibility`:
   - `all_visible(ids)` is true when the visibility map marks every heap page the id range spans as
     all-visible. Each range that got true is recorded.
   - `count_visible(ids)` fetches each row (ids ascending, so in heap order) and checks it with the
     snapshot, as an index-only scan does.

   The engine decides which ranges to ask about. One whose blocks map to narrow id ranges counts
   mostly from the visibility map; one that doesn't asks about more single rows. Either way the
   count is exact, and only the speed differs.
2. **Stale-view check.** After the count, and before it is returned, the scan rereads the metapage:
   - **Same generation:** the count stands.
   - **Only exclusions changed:** the newly excluded rows that the engine counted inside a recorded
     all-visible range are subtracted. The scan finds them with the contract alone: an exclusion
     that leaves only the newly excluded rows (`exclude(None, |id| !newly_excluded(id))`, from the
     two exclusions' `live_ids`), and a second `count` whose `Visibility` says false to every range
     and counts the ids that lie in a recorded range.
   - **Anything else changed** (a flush or a merge): the count is discarded and recomputed from the
     new state. That state holds every row the snapshot can see, because VACUUM only drops rows that
     are dead to every snapshot, and a replica's replay stops before it drops one that a snapshot
     there can see ("Replicas and crash recovery"). After three tries it falls back to checking every
     candidate against the heap.

Why this is exact: a page becomes all-visible only after its dead rows are gone, and the VACUUM that
removed them published its exclusions and any flush before touching the heap. So any all-visible bit the
scan saw comes with a metapage change the reread will find. Subtracting is safe on a replica too.
If the scan saw the all-visible bit, the heap removal had already been replayed, and that replay
would have cancelled any query whose snapshot could still see the removed rows.

**Re-checks.**
- Plain scans never re-check rows: there is no lossy bitmap, and HOT updates never change the indexed
  text.
- The one re-check is EvalPlanQual: a concurrent update hands the scan a replacement row version. Its
  `ExecScan` recheck callback:
  1. evaluates the index's column or expression on that row (NULL never matches);
  2. tests its text with the query's `Matcher` (compiled once per scan);
  3. applies the other filters;
  4. outputs a NULL score.
- The access method itself provides neither `amgettuple` nor `amgetbitmap`; all searching goes
  through the custom scan.

### Statistics

A score is BM25 over the rows **the index holds at the scan's start**: every row in the segments and
the pending list the scan read, including rows deleted or rolled back but not yet merged away. It is
not BM25 over the rows the query's snapshot can see. For example, a rolled-back insert of a matching
row lowers that term's IDF until the next merge drops it.

This is Lucene's, Tantivy's and pg_search's behaviour. TIN's docs say its statistics cover only
segments visible to the transaction, and that difference is noted on the parity list. The test
oracle computes BM25 over that same physical row set, while the heap snapshot decides which rows are
returned. After a fresh build with no deletes, as in the benchmark, the two definitions agree.

This is the contract's statistics rule, and its oracle (cargo feature `oracle`) is the one the
extension's tests use. Scores are compared under the contract's tolerance rule (1e-5 relative),
rankings with ties treated as equal.

### Replicas and crash recovery

- **Replicas** replay the pages and build their own cache files.
  - Generic WAL carries no conflict information, so replay of the primary's page reuse can't be held
    back. Only a custom resource manager could add that, and it would need
    `shared_preload_libraries`.
  - A replica query whose pages are reused under it sees a stamp mismatch, and reads the index again
    from its metapage (`page::reread::current`), at most three times. It is then cancelled with
    SQLSTATE 40001, which tells the client to retry. A process of a parallel query is cancelled at
    the first mismatch once the leader has shared its view, since all must read the same one, and so
    is `bitbm25.verify`.
  - The newer state is right for the query's older snapshot. A row leaves the index only once
    VACUUM's callback reports it dead, after the heap's prune record of it in the WAL. That record
    does carry a conflict horizon, so replay waits there for every snapshot that can see the row, or
    cancels it, and applies no later change to the index meanwhile. Rows that the newer state adds
    are told apart in the heap. `t/020_replica.pl` ("seen rows") holds replay at that record.
  - With `hot_standby_feedback = on` (recommended, as for TIN), the primary's reuse horizon includes
    the replicas' snapshots, so this happens only within feedback lag.
  - Heap fetches are safe for the same snapshot reason as on the primary, and the count check holds
    as described under "Count". Results on replicas are exact or cancelled, never wrong.
- **Crash recovery** replays WAL to consistent pages, and every page allocation and free-list change
  is in that WAL. Cache files are only renamed into place after `pg_fsync`, so with `fsync = on`
  they are whole or absent after a crash whenever Postgres's own files survive it (on macOS, power
  loss needs `wal_sync_method = fsync_writethrough`, as for Postgres's files); with `fsync = off`
  every start of the server wipes them.

### What the extension needs from the engine

Only the engine contract (`2026-11-25-engine-contract-design.md`), implemented and passing its
conformance suite. Everything this spec used to list as core changes is part of that contract:
`parse_tin`, the analyzer switches, `Builder::memory_bytes`, `Visibility` counts in place of block
masks, `merge_plan` with its bounds, and streaming `Merge`. None of it is specific to Postgres, and
none of it fixes how the engine lays out rows.

### Benchmark (open-search-bench)

- **Image:** a Dockerfile builds `pg/` with cargo-pgrx for Postgres 18, on top of the pinned
  `paradedb/paradedb` image that has pg_search 0.26.6 on 18.6. The compose service uses it, so both
  extensions run in one server with the same settings (shared_buffers 2GB, work_mem 64MB,
  maintenance_work_mem 1GB). Downloads happen inside the Docker build.
- **Engine:** `bitbm25-pg` in `bench/engines/postgres.py`, next to `ParadeDB`, with its own table.
  - Index: `CREATE INDEX ... USING bitbm25 (body) WITH (tokenizer = 'whitespace')`. The corpus is
    already normalized, and the default k1/b are the oracle's.
  - Queries: OR as `a OR b OR c`, AND as `a b c`, top-10 as
    `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` returning `id`, and `count(*)`.
  - Phrase workloads are skipped and shown as unsupported in the engine table.
- **Reported:** throughput and latency at 1 and 8 clients, correctness against the oracle, errors,
  build time, and size as index pages plus cache directory (both shown).
- **Second run, reported but not gated:** a churned heap (10% of rows updated, then VACUUM). It shows
  what visibility checks and cursor refills cost.
- **Gate:** at least 2x pg_search on OR and AND, top-10 and count, at both client counts, on the
  clean heap. Every one of the 302 queries in every workload must complete with no errors and be
  correct. Score values and order are checked separately against the oracle, since the benchmark's
  top-10 check tests membership only.
- **The gate uses the engine's default tuning**, since that is what users get. Runs with other
  `engine_tuning` values are reported, and a winner becomes the engine's default (an engine change,
  not an extension one).
- **Settings are left at their defaults on both sides.** That includes `max_parallel_workers_per_gather`, so
  pg_search's count may use parallel workers while ours runs on one. The 1-client count gate is
  against that.
- **Headroom.** In-process, the core already runs 1,433 vs 215 queries per second on OR top-10 and
  1,670 vs 671 on AND count, against pg_search measured through Docker. AND count is the tight one.
- If the gate fails, profile before adding features. The likely suspects:
  - per-row executor overhead;
  - the engine's cursor rebuilding its candidate blocks on each refill (an engine fix, behind the
    contract);
  - for counts, how the engine groups rows into `all_visible` ranges (its row order is the first
    tuning knob to try), then the missing parallel scan (pulled forward from the parity list).

## Verification

The engine's behaviour is the conformance suite's job; these tests cover what the extension adds.
Interleavings use Postgres's own tools (my call): **injection points** (Postgres 17+) to pause a
backend at a named place, the **isolation tester** for multi-session schedules, and the **TAP
framework** (`PostgreSQL::Test::Cluster`) for crash and replica tests. pgrx builds its Postgres
from source, configured with `--enable-injection-points` and `--enable-tap-tests`.

- **pgrx tests on Postgres 17 and 18** comparing every result set and score with brute-force BM25
  over the index's row set (see "Statistics"), and visibility with the heap:
  - CREATE INDEX on random text, including a synchronized scan that wraps and broken HOT chains;
  - inserts that stay pending, cross the flush threshold, flush under concurrency, and hit
    backpressure, including texts longer than four pages;
  - deletes and updates followed by VACUUM (bulk-delete and cleanup), repeated bulk-delete rounds,
    merges, and the `dead_percent_threshold` rewrite;
  - ordered, unordered and count modes, with and without extra filters and `LIMIT`;
  - partial indexes, expression indexes, and several eligible indexes;
  - the query grammar, including every TIN construct we refuse.
- **Crash test:** `pg_ctl stop -m immediate` mid-insert, mid-flush, mid-merge, mid-VACUUM and during
  a long pending entry, restart, then exact results, a clean `bitbm25.verify`, and every page
  either reachable, free or reclaimed.
- **Concurrent-write tests:** rows inserted and committed during `ambulkdelete`, during a merge, and
  during `CREATE INDEX CONCURRENTLY`'s validation are all found afterwards. An insert over the
  pending hard limit during `ambulkdelete` neither deadlocks nor loses its row.
- **Neighbour test:** in one backend, a bitbm25 query followed by a pg_search query still plans
  pg_search's custom scan.
- **Replica test:** a streaming standby under inserts and VACUUM on the primary. Results on the standby
  are exact. A query paused while replay reuses its pages answers for its snapshot, and one that
  loses three times is cancelled with 40001. With `hot_standby_feedback` its pages aren't reused.
- **Cache tests:**
  - Delete the cache directory: results are unchanged.
  - Corrupt a cache file: `bitbm25.verify` reports it.
  - `TRUNCATE` and refill a table created in the same transaction: no stale segment is served.
  - Change the timeline: the cache is wiped.
  - Run concurrent builders and sweeps: no file is lost.
- **Stale-view tests:**
  - A cursor opened before a VACUUM, with ctids reused by new rows, never returns a wrong row.
  - A count paused across a VACUUM's bulk-delete, heap removal and merge, including a segment that
    disappears and pending rows flushed by the VACUUM, gives the exact count, on the primary and on a
    standby.
  - VACUUM finishes while cursors stay open.
- **Isolation tests:** two SERIALIZABLE transactions each count zero matches, then each insert a
  match: one fails. Run it in every interleaving, including the other transaction inserting and
  committing before the first one's scan reads, for both the ordinary and count paths.
- **Shape tests:**
  - `score` after joins and sorts, and on HOT-updated rows;
  - `UPDATE`/`DELETE` with `==>` on a column and on an expression index, and
    `UPDATE ... RETURNING bitbm25.score(ctid)`, under a concurrent update of the matching row: the new
    version is re-checked and its score is NULL.
  - `EXPLAIN` of `ORDER BY bitbm25.score(ctid) DESC LIMIT 10` shows no Sort node.
- **TIN compatibility:** run test queries against PlanetScale's open-source, TIN-compatible Lead
  extension (AGPL; run, not copied), and the match sets are equal. The queries cover both tokenizers
  at default options, hyphens, alternatives with and without commas, `CONTAINS`, emoji and long
  tokens.
- **Benchmark gate** above. Clippy clean.

## Road to parity (later rounds, suggested order)

1. **Positions:** phrases (`"..."`, `_`, `[...]` inside phrases, `~N`), hyphenated words as phrases,
   `THEN`, `NEAR`, `WITHIN`, span relations, `IN FIRST/LAST/MIDDLE/WORDS`. The engine already
   answers phrases; the first step is a `positions` index option and `parse_tin` support.
2. **Term expansion:** prefix and wildcard (`appl*`, `p?ach`), fuzzy (`~N`, `~P:N`), ranges (`TO`),
   `MATCHES`, `*`. The engine already expands prefix, wildcard, fuzzy and regex terms.
3. **Query shape:** `AT LEAST n OF`, boosts `^N`, `ANY (ARRAY[...])`, several `==>` per table with
   combined scores, `==>` under SQL `OR`, several scored scans per query, query text from a joined
   table.
4. **Functions:** `max_score`, `score_stop_words`, highlighting (the contract's `highlight` and
   `snippet` work from row text alone), `tokenize`, `score_inspect`, k1/b
   at query time and `ALTER INDEX` without REINDEX (needs bounds that don't bake in k1/b),
   statistics limited to what the snapshot sees (TIN's rule), if exactness under churn needs it. We
   stay exact; elision (`dense_ratio`) may be added as an opt-in.
5. **Scale:** parallel build, parallel scan, partitioned tables tested, citext, the
   remaining analysis and segment options, and a background worker if write benchmarks call for one.

## Left to the builder

- pgrx version, module layout, exact error messages.
- Byte layouts of the metapage, manifest, stamps and pending entries, and how a flush advances the
  pending head within a page.
- The structure lock's exact lock tag, and the in-flight allocation record's layout.
- Planner cost numbers, as long as the custom scan wins wherever it applies.
- How cache sweeps find dropped relations, and the sweep interval.
