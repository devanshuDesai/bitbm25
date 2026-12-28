# bitbm25

[![ci](https://github.com/devanshuDesai/bitbm25/actions/workflows/ci.yml/badge.svg)](https://github.com/devanshuDesai/bitbm25/actions/workflows/ci.yml)

Exact-BM25 full-text search kernel, built to be hosted: by a Postgres extension, an analytics
engine, or its own `Collection`. The core holds no files, locks or threads. It reads segments from
bytes the host owns, takes the host's row ids, and returns matches in score order for as long as
the host asks. Results are exact: pruned top-k equals scoring every match, bit for bit, ties to
the lower id.

## Documentation

- [pg/README.md](pg/README.md): pg_bitbm25, the Postgres extension, and its SQL reference.
- [docs/recipes.md](docs/recipes.md): hybrid search with pgvector, search-as-you-type, faceted
  counts, highlighting and snippets.
- [docs/operations.md](docs/operations.md): failover, replicas, monitoring, capacity, backups and
  maintenance.
- [docs/versioning.md](docs/versioning.md): version numbers, breaking changes, upgrades and
  supported Postgres versions.
- [docs/roadmap.md](docs/roadmap.md): what comes next, and the rules that keep existing indexes working.
- [CHANGELOG.md](CHANGELOG.md): what each version changed.
- [SECURITY.md](SECURITY.md): how to report a vulnerability.
- [CONTRIBUTING.md](CONTRIBUTING.md): building, testing and the rules for changes.

## How it works

A segment orders its rows by length and groups them into 64-row blocks, so the rows of a block are
about equally long. (A build orders equal lengths by id, and so all rows of an index without text.
Later segments and merges keep both as they came.) A term's best possible score in a block then
follows from the largest tf it has there and the block's shortest row; nothing about bounds is stored
per posting.

- **Postings,** per term, in whichever of four forms is smallest for it, as long as decoding stays
  fast: one or two rows inline in the lexicon; Elias-Fano over row numbers with a bucket per block;
  a bitmap word per block; or, for terms with several rows a block, a byte of 8-row groups per block
  and a byte of rows per group. Term frequencies are two-bit codes with nibble escapes, or bytes.
- **Bounds:** terms in at least a quarter of the blocks keep one byte per block, the largest
  length-dependent score part there, rounded up. Other Elias-Fano terms keep one such byte per
  stretch of 64 of their buckets (about one per 64-128 postings).
- **Positions** (optional) are a stream per term in chunks of 64 postings: a single position in as
  many bits as the chunk's longest row needs, several as Elias-Fano. About 10 bits a token on
  Wikipedia, 7.5 on MS MARCO.
- **Ranked ORs** work through windows of 4,096 blocks (8 KB of state, whatever the collection's
  size): sum each block's bounds eight at a time, score the most promising blocks first, then visit
  only blocks whose bound can still beat the current k-th score. Within a block, 64 byte lanes add
  terms heaviest first and drop the block as soon as no row can qualify; rows whose tf is too low to
  make up the difference are dropped before scoring.
- **Ranked ANDs and phrases** walk the rarest term's blocks, skipping whole stretches whose bounds
  can't reach the threshold, and look the other terms up only where their bound bytes say they are
  present and can still lift a row high enough; rows whose tfs can't make up the difference are
  dropped before scoring, as in ORs. A phrase is an AND whose rows are then checked against
  positions, rarest word first; ranked, a row is scored first and its positions read only if it
  would enter the top k.
- **Counts** are popcounts over row masks, a window at a time; they never read frequencies.
- **Exactness:** bounds are rounded up and thresholds down wherever they are quantized, scores and
  sums of bounds are added in f64, and ties on the k-th score are kept.

Scores use the current statistics over every segment searched, so nothing stored goes stale when
rows are added; a bound byte computed under an older average length is scaled by how much it grew
(and capped at what any tf could score).

```bash
cargo test                                # checks results against brute-force BM25
uv venv --python 3.12                     # the Python module needs Python 3.12 or later
uv pip install .                          # Python module `bitbm25`
```

## Tests

CI (`.github/workflows/ci.yml`) runs on every pull request and every push to `main`, in five
parallel jobs. Two run the engine's cargo tests, one of them in a release build and with the
tokenizers' data. Two run `pg/check.sh` on Postgres 17 and 18: the pgrx tests, the isolation specs
and the TAP tests. `check.sh` fails when a suite runs nothing, and prints how many tests each suite
ran. The last runs `pg_upgrade` from 17 to 18. CI doesn't run the Lead comparisons in `pg/t/030` to
`033`, which skip unless `LEAD_PORT` names a running Lead server.

[CONTRIBUTING.md](CONTRIBUTING.md#run-the-extensions-tests) gives the setup for running the
Postgres suites locally.

## Rust

The crate's public API is the engine contract (`docs/superpowers/specs/2026-11-25-engine-contract-design.md`):
hosts name rows by their own ids, store segment and exclusion bytes without reading inside them,
and answer visibility questions. Nothing in it depends on how a segment orders its rows, and
`tests/contract.rs` checks every promise through this API alone.

This sketch leaves out the host's storage (`file`, `bytes_8_aligned`), its deletion test
(`deleted`), the row text (`text`), the scratch directory and output writer (`dir`, `out`), and the
imports of `Arc` and `ControlFlow`.

```rust
use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, Merge, Part, Query, Search, Segment};

let analyzer: Analyzer = "standard stem=english stop=english".parse()?; // stored as text by the host
let mut o = BuildOptions::default();
o.analyzer = analyzer.clone();
let mut b = Builder::new(o)?;
b.add(42, "The quick brown fox")?;          // the host's id, any u64, in any order
let info = b.write_to(&mut file)?;          // the bytes the host stores; or b.finish()? in memory
let seg = Segment::from_bytes(Arc::new(bytes_8_aligned))?; // or Segment::open(path), which maps a file
seg.verify()?;                              // once per copy: section checksums and padding

let dead = seg.exclude(None, |id| deleted(id))?;      // an Exclusion: rows searches leave out
let parts = vec![Part::new(seg.clone(), Some(dead))];
let q = Query::parse_tin(&analyzer, "fox AND (quick OR fast) AND NOT slow")?; // or Query::parse
let s = Search::new(parts.clone(), q.clone())?;
s.top_k(10)?;                               // (id, score), best first, ties to the lower id
s.count(&mut AllVisible)?;                  // or a host's Visibility (heap pages, snapshots)
s.for_each(|id| ControlFlow::Continue(()))?;
for hit in s.clone().cursor() { let (id, score) = hit?; } // best first, until you stop
q.matcher()?.matches(&analyzer, text);      // re-check one row from its text
Merge::new(parts)?.scratch(dir).write_to(&mut out)?; // live rows only, ids kept

bitbm25::highlight(&analyzer, &q, text);    // byte ranges of the words that make a row's text match
bitbm25::snippet(&analyzer, &q, text, 150, "<b>", "</b>"); // its best 150 bytes, those words marked
```

Errors are `io::Error` kinds: `InvalidInput` for bad queries and options, `Unsupported` for a
phrase over segments without positions, `InvalidData` for corrupt bytes (with an `Incompatible`
payload for a format this build doesn't read), `Interrupted` when a host's interrupt closure says
so, `OutOfMemory` for a merge below its budget.

## Text and queries

An `Analyzer` turns text into terms, the same way at index time and at query time. The host
stores its text form and passes the same analyzer to `Builder` and `Query::parse`. Each segment
also records the text form of each field's analyzer, but `Query::parse` doesn't check the analyzer
it is given against it.
- **`whitespace`:** splits on Unicode whitespace and, by default, changes nothing else, for text
  that's already split.
- **`standard`** (the default): Unicode words (UAX #29), and emoji as terms of their own;
  lowercased, then optionally stopwords dropped (`stop=<language>`) and words stemmed
  (`stem=<language>`, Snowball for most languages), then accents folded (canonically:
  compatibility forms such as fullwidth letters stay), then terms over 256 bytes split. Stopword
  lists cover 35 languages and stemmers 20, named in lowercase English (`src/analysis/lang.rs`).
- Switches: `case=fold|preserve`, `accents=fold|preserve`, `maxtoken=<4..2692>|none`. The defaults
  of `standard` are TIN's default analysis: `tests/contract.rs` checks them against what PlanetScale's
  Lead extension gives on `fixtures/tin-analysis/`, for both tokenizers (`whitespace case=fold
  accents=fold maxtoken=256` is TIN's `whitespace`).
- `ANALYSIS_VERSION` changes whenever any analyzer's output changes; a host stores it with the
  analyzer's text form.
- **`convert=` and rayon** (Chinese conversion, cargo feature `chinese-convert`): the first
  conversion on a thread puts that thread in a rayon pool of one thread, itself, for the rest of
  the thread's life, so a conversion never starts a thread.
  - Rayon work the thread starts later goes to that pool. A job passed to `rayon::spawn` runs only
    when the same thread enters rayon again, so a thread that spawns a job and then blocks until
    it is done can wait forever. Convert on a thread that doesn't use rayon otherwise, or spawn
    such jobs on a pool of your own (`ThreadPool::spawn`).
  - A thread that already belongs to a rayon pool of several threads stays in it, and long text
    converts there in parallel. The memory that takes is outside `Highlighter::bound`.

`Query::parse` reads:
- words, `AND`, `OR`, `NOT` (or `-word`, `-(...)`) and parentheses;
- `"quoted words"`: a phrase, the words one after another (after the analyzer: a stopword it drops
  takes no place, so `"bank of america"` under `stop=english` is `bank america`);
- adjacent words are ORed;
- NOT binds tighter than AND, and AND tighter than OR;
- a negation among ORed parts excludes from all of them: `a b -c` means `(a OR b) AND NOT c`, as in
  Lucene and Postgres's `websearch_to_tsquery`.

`Query::parse` also reads the patterns below. It has no syntax for fields, boosts, proximity or
minimum-should-match. `Query::parse_tin` reads TINQL instead, which has boosts, proximity
(`NEAR/N`, `THEN/N`, slop) and `AT LEAST n OF [...]`.

Words are split where the analyzer splits text: on Unicode whitespace for `whitespace`, on any Unicode
space for `standard`. Each word then goes through the analyzer:
- A word that yields no terms (a stopword, punctuation) is dropped.
- A word that yields several (`wi-fi`) becomes their AND.
- Text with nothing left matches nothing.

A word can instead be a pattern, which stands for every term it matches:
- **Prefix,** `inter*`: terms that start with `inter`.
- **Wildcard,** `c?l*r`: `?` is any one character and `*` any run of them, or none.
- **Fuzzy,** `colour~` and `colour~2`: terms within one or two edits of `colour`. An edit inserts,
  removes or replaces a character, or swaps two neighbours (`form`, `from`). Characters are counted,
  not bytes. In code, `Query::Fuzzy` can also fix the first characters and count a swap as two edits.
- **Regex,** `/colou?r/`: terms the expression matches whole, in the `regex` crate's syntax. It may
  hold parentheses, but no space or double quote: write `\s` or `\x22`.

A pattern is compared with whole terms, so its text is not analyzed like a word:
- Only the ASCII `*`, `?`, `~` and `/` make one. Fullwidth `？`, `～` and `＊`, as Chinese and
  Japanese text is typed, are punctuation, as in any other word.
- It gets the analyzer's lowercasing and accent folding (none for `whitespace` by default), except
  for a regex's escapes: `\D` stays `\D`. Folding adds no syntax: in `/ａ．ｂ/` the fullwidth `．` is
  a character to match, as terms hold it.
- Lowercasing follows the text as typed, so a capital `Σ` that ends it or comes before a wildcard
  becomes a final `ς`: `ΟΔΟΣ*` finds `οδος` but not `οδοσημανση`. `/οδο[σς].*/` finds both.
- It is not split, dropped as a stopword or stemmed. With stemming on, `runn*` finds nothing if
  `running` was indexed as `run`.
- A quoted word is never a pattern: `"what?"` is the word. Unquoted, a final `?` makes a wildcard,
  which needs one more character: `everest?` doesn't find `everest`. Text without spaces is one word,
  so `東京はどこ?` is one wildcard, and matches nothing: `standard` splits such text into single
  characters.
- Slashes make a regex only when they enclose the word: `/usr/bin` is a word. `/usr/bin/` is a regex,
  which no term of `standard` matches, since none holds a `/`.

Rules for valid queries:
- A NOT must sit in an AND that has a positive part, because a bare negation would match every other
  row. In text, `-a -b` is refused. In `Query` values built in code, so is an `Or` holding a `Not`:
  only the text syntax rewrites it. `Query::check` tests a value up front.
- Nesting deeper than 64 is refused.
- So are more than 64 patterns, a regex that doesn't compile, a wildcard longer than 256 characters
  and a fuzzy literal longer than 256 characters (any distance is allowed in code; `Query::parse`
  writes 1 or 2).

A row matches by ordinary boolean logic. It scores the sum of the BM25 scores of the query's
positive terms (those not under a NOT) that it contains; a phrase scores as the AND of its words,
as in TIN (Lucene and Tantivy score the phrase's own frequency). `Query::matcher` checks one row's
text without an index, for hosts that re-check rows.

`Query::parse_tin_field(analyzer, gaps, text, &opts)` reads TINQL, TIN's query language, for one
field (`parse_tin` is the `collapse`, default-options form): booleans (juxtaposition and `AND`,
`OR`, `AND NOT`, lists, `ALL OF`, `CONTAINS`), phrases with `_` gaps, `[...]` slots and `~N` slop,
split words (`wi-fi` is the phrase `wi fi`), `NEAR/N`, `THEN/N`, `WITHIN N`, `ENCLOSES`,
`ENCLOSED BY`, `OVERLAPPING` (and their `NOT` forms), `BEFORE`, `AFTER`, positional filters
(`IN FIRST 3 WORDS`, `IN LAST 25%`, `IN MIDDLE 50%`, `IN WORDS 2 TO 4`: word 1 is the first word,
as Postgres numbers `tsvector` positions and as Lead does; TIN's docs count from 0), wildcards, fuzzy terms
(`t~N`, `t~P:N`; a swap costs 2 unless `TinqlOptions::fuzzy_transpositions`), `MATCHES re`,
ranges `A TO B` and match-all `*`, with TIN's meaning (`docs/superpowers/specs/2026-12-03-query-language-design.md`).
Boosts `^N` (and negative `^-N`) multiply the weights of the terms under them (a term written
twice weighs the sum, TIN's rule); `AT LEAST n OF [...]` matches n of the list (inside a span
too); a constant score `(q)^=c` is a whole leaf's weighting, read by `Query::parse_tin_leaf`
(`parse_tin_field` refuses it: `tinql-constant-not-whole-query`). Spans evaluate by
minimal-interval semantics (`src/span.rs`). Patterns, ranges, `MATCHES` and `*` don't score; a
fuzzy term scores its literal where the row holds it. `bitbm25::diagnostic` gives an error's
stable id. A syntax error also carries its span of the query text, and later errors can lack one.
A query with spans needs positions
(`phrase-needs-positions`); `*` doesn't.

TINQL workloads, engine only, one field with positions, 250,000 Wikipedia rows, one client, from
`examples/bench_v2.rs` (qps, top 10 / count):

| Workload | top 10 | count |
|---|---|---|
| `"w0 w1"` / `"w0 w1 w2"` | 25,710 / 13,238 | 5,374 / 8,228 |
| `"w0 w1"~2` | 11,313 | 1,914 |
| `w0 NEAR/5 w1` | 11,491 | 1,260 |
| `w0 THEN/0 w1 THEN/3 w2` | 4,630 | 1,591 |
| `(w0 NEAR/10 w1) IN FIRST 100 WORDS` | 11,132 | 1,242 |
| `w0 ENCLOSED BY (w1 NEAR/20 w2)` | 5,812 | 926 |
| `"w0 [w1-prefix*]"` | 110 | 52 |
| `inter*` / `*tion` | 12,010 / 1,861 | 20,418 / 2,325 |
| `MATCHES` / `A TO B` / `w~2` | 20,562 / 6,427 / 1,322 | 180,814 / 9,402 / 9,998 |
| `a*` / `a* AND b*` / `a* NEAR/3 b*` | 103 / 1.1 / 0.7 | 96 / 1.1 / 0.7 |
| `(4 words NEAR/5) WITHIN 30` / `[3] NEAR/10 [2]` | 1,040 / 436 | 505 / 47 |

A query no leaf scores (`inter*`, `*`, ranges) ranks as fast as it counts: every match scores 0,
so the best k are the k lowest matching ids. Two wide expansions combined (`a* AND b*`, about
60,000 terms) still cost a scan of every term's rows per block: a known follow-up.

Boosts, constant scores and `AT LEAST` cost queries that don't use them nothing measurable, by
instructions retired against the engine before them (`ed045fb`, medians of alternating runs):
`examples/bench.rs`'s six workloads (top 10 and count of OR, AND and phrase, 20 repetitions)
0.996-1.004x, its build 1.0001x with identical segment bytes; `bench_v2`'s 58 workloads
0.990-1.010x (two span workloads at 1.0102 and 1.0104, inside their run-to-run spread). Using
them, at 100,000 rows (instructions per query, top 10 / count): `w0^2 w1` 353k / 577k and
`(w0 w1)^-0.5` 768k / 578k against `w0 w1`'s 119k / 74k; `w0^=1` 1.20M / 45k; `AT LEAST 2 OF`
four words 3.05M / 2.10M, `AT LEAST 3 OF` eight 4.20M / 3.70M, against four words' `OR` 517k /
156k. A boosted count should cost what the plain count does (a count needs no scores): a known
follow-up.

A row matches a pattern if it holds any term the pattern matches, and scores as the OR of those
terms: each one it holds adds its own BM25 score, with its own idf. Every matching term of the
segments searched takes part, so matches and counts are exact.
- **Cost:** terms are sorted, so a pattern that fixes how a term starts (`inter*`, `inter*al`,
  `/colou?r.*/`) reads only the terms that start that way, and a fuzzy term skips those that start
  too differently. A pattern that fixes no start (`*ation`) reads every term.
- **Limits:** a query may hold 64 patterns; scored ones (this syntax's) may stand for 8,192 terms
  in all, unscored ones (TINQL's) for 65,536; a term that several patterns of one OR match counts
  once. Past either limit the query is refused
  (`InvalidInput`), never answered in part. Under an AND or a NOT, each term is looked up in every
  block of 64 rows that may match, so 8,192 terms there cost about two seconds per million rows. On
  a million Wikipedia articles, `pro*` (6,976 terms) ranks its top 10 in 0.2 s and `apple AND pro*`
  counts its rows in 1 s; `a*` (113,474 terms) is refused.
- **Re-checking rows:** compiling a regex takes tens of microseconds or more, so build a matcher
  once with `let matcher = q.matcher()?`, which compiles each pattern then, and call
  `matcher.matches(&analyzer, text)` for each row.

k1 (0 to 1000) and b (0 to 1) are chosen per index at build time. They are written in each segment and baked into its
bounds, so segments with different values can't be searched or merged together.

## Highlights and snippets

Both are worked out from a row's text alone, with the analyzer its index was built with. No index
is read, so a host can call them on whatever rows it ends up showing. Each call goes through the
whole text, holding about 100 bytes of memory per word while it runs.

`highlight(&analyzer, &q, text)` returns the byte ranges of the words that make the text match, in
order, one per word. It returns nothing if the text doesn't match. In a text that does:
- A term highlights every word that analyzes to it: `run` highlights `Running` when the analyzer
  lowercases and stems.
- A phrase highlights the words of each place it occurs, and its words nowhere else.
- An AND or an OR highlights what its parts do, also a part that doesn't match by itself: for
  `fox OR (quick AND slow)`, `quick` is highlighted in a row that has `fox` and no `slow`.
- Nothing under a NOT is highlighted.

`snippet(&analyzer, &q, text, max_bytes, before, after)` returns the stretch of the text, at most
`max_bytes` bytes long, that holds the most highlighted words, with `before` and `after` around
each of them. The markers don't count toward `max_bytes`.
- Text that fits in `max_bytes` comes back whole. Otherwise the stretch runs from the start of a
  word to the end of one, so no word or character is cut. Words the analyzer drops (stopwords) don't
  count as words here: a stretch cut out of a longer text never starts or ends with one.
- Of equally good stretches it is the earliest, made as long as fits. So a lone match deep in the
  text comes last, after the words that lead up to it.
- It is empty when nothing is highlighted, or when no highlighted word fits in `max_bytes`.
- Nothing is escaped. A host that shows a snippet as HTML escapes the text itself, or builds its
  own markup from `highlight`'s ranges.

## Python

```python
import bitbm25

docs = ["new york city", "new york", "york", "another city"]  # a list: each call below reads it
analyzer = "standard stem=english"  # Index's default is "whitespace"
idx = bitbm25.Index(docs, analyzer=analyzer, k1=0.9, b=0.4, positions=True)  # row id = position
idx.top_k(["new", "york"], k=10)          # ids, best first; conjunctive=True for AND, phrase=True for a phrase
idx.top_k(query='"new york" AND -city')   # query text, analyzed like the index
idx.count(["new", "york"], conjunctive=True)
idx.save("wiki.idx")                      # atomic: temp file, fsync, rename
idx = bitbm25.Index.open("wiki.idx", analyzer=analyzer)  # maps the file; pass the build's analyzer
idx.verify()                              # checks the saved sections' checksums and padding
idx.top_k(["new", "york"], exhaustive=True)  # no early stopping: same answer, slowly, for checking

bitbm25.build("big.idx", docs, analyzer=analyzer, threads=8)  # straight to a file, in batches

text = docs[0]
bitbm25.highlight(text, "new AND york")   # [(start, end), ...]: byte offsets into text.encode()
bitbm25.snippet(text, "new AND york", max_bytes=150, before="<b>", after="</b>")
bitbm25.snippet(text, "running", analyzer="standard stem=english")  # both take the index's analyzer

col = bitbm25.Collection("wiki/")         # a directory; created if missing, one writer at a time
ids = col.add_many(docs)                  # or col.add(doc); returns stable row ids
col.delete(ids[3])
col.commit()                              # visible and durable once it returns; merges segments
col.top_k(["new", "york"], k=10)          # terms only; whitespace analyzer, k1 = 1.2, b = 0.75
```

`Index`, `bitbm25.build` and `add_many` take any iterable of str, and each reads it once. Give
each call a list, as above, or a new iterator. Bad queries, analyzer settings or k1/b raise
`OSError` with a message, and so does a phrase on an index built with `positions=False`. `verify`
on an index built in memory, not opened from a file, has no saved copy to check and returns at
once. `save` writes `<path>.tmp`, then renames it to the path, and refuses if `<path>.tmp`
already exists. A crash can leave one. Remove it only after you confirm that a crash of yours left
it and that nothing else writes there. Otherwise save to another path. Searches release the GIL.
`top_k` returns ids without scores.
`Index.open` uses the analyzer it is given, not the one the file records, so give it the one the
index was built with. A different one gives wrong results, not an error.

`bitbm25.build` reads rows into batches, indexes several batches at once on its threads into
temporary segments in a directory named `.bitbm25-build-<pid>-<n>` beside the output file, then
merges them into the file. Several batches of text can be in memory at once, more with more
threads, and the merge holds arrays that grow with the number of rows. Like `save`,
`bitbm25.build` writes `<path>.tmp`, then renames it to the path, and refuses if `<path>.tmp`
already exists. Open the file with `Index.open` and the analyzer the build used.

## File format

A segment is the in-memory arrays as they are, after a header. The header holds:
- a magic number and a format version (7; a build reads `SEGMENT_FORMATS`, and others are refused
  with an `Incompatible` error);
- the parameters the index was built with (k1, b, block size), the row order, whether positions are
  stored, and the widths of the lengths and ids columns (as narrow as their values allow);
- an offset, length and CRC32 per array, plus a CRC32 of the header itself.

The arrays: the lexicon (front-coded in groups of 16 terms, each entry followed by its postings'
form and offset) and its group heads, the postings, each row's exact length and id, a length class
per block, and the positions. A segment holds at most 2^32 - 1 rows and a lexicon of up to 4 GiB.

Opening a segment, from a file or from bytes, checks the header's checksum and that the arrays'
sizes fit together, and reads each field's analyzer text. It refuses other versions or layouts. It
doesn't check the arrays' checksums, so a damaged array can pass. A mapped file's only copy in
memory is the OS page cache, which several processes share.

The arrays' checksums catch corruption only when the host calls `verify`. A host calls it once
per copy: when it opens a file, or when it copies a segment out of its own storage. Queries on
corrupt bytes that were never verified may panic or return wrong results. They never cause
undefined behaviour, and the scoring loop stays unchecked. Little-endian 64-bit platforms only.

## Collection

A collection is one host of the core, built on the same public API as any other: a directory of
immutable segments in that format, an exclusion per segment with deletes, and a `MANIFEST` naming
the current ones.

**Commits.** `commit` writes buffered adds as a new segment, applies deletes, merges, and then
renames a new `MANIFEST` into place and syncs the directory. A commit that returns `Ok` is visible
and durable. One that fails before the rename changes nothing and keeps its adds and deletes for
the next commit. If the rename succeeds and the directory sync fails, `commit` returns the error id
`commit-durability-unknown`: the commit is visible, and a reopen reads it, but it may not survive a
crash. The collection then refuses `add` and `commit` until it is reopened. Queries see the last
commit.

**Its directory.** Give a collection a new, empty directory, or one that only this collection has
used. A collection names its files `<n>.seg`, `<n>.del`, `MANIFEST` and `LOCK`, and its temporary
files such a name with `.tmp` added. Only a regular file named `MANIFEST` shows that a directory is
a collection's, and a new collection writes an empty one when it is first opened. Without one,
opening fails if any entry in the directory, of any kind, has a segment, deletion, `MANIFEST` or
temporary file's name. It fails before it creates `LOCK`, changes nothing, and names the entry in
the error. A directory that an older version left with a `LOCK` and segments it never committed is
refused this way. With a valid `MANIFEST`, opening syncs the directory, then tries to remove the
regular files with those names that the `MANIFEST` doesn't list. It leaves links and directories
alone. A new file never replaces an existing entry. One process opens a collection at a time.

**Queries** score every segment with statistics over all of them and share one top-k heap, so later
segments prune against the best hits so far. Ids increase and survive merges; an update is a delete
plus an add.

**Merges** rebuild segments from their postings into the new file, in batches of terms encoded on
several threads (two in a collection, so queries keep the other cores) and written in order; the
file is the same whatever the number of threads. What to merge is `merge_plan`'s: the longest run
of newest segments whose oldest holds no more live rows than the newer ones together. So each
segment holds more than all newer ones, there are at most about log2(rows) segments, and each row
is rewritten about log2(rows) times at most. `BuildMerge` is for the runs that one build of an index
wrote: it makes the one segment that `Merge::as_one_build` would, inside a memory budget at any size, with its
working state in the host's temporary files (`Scratch`).

**Statistics.** Left-out rows count toward the statistics (n, df, average length) until a merge drops
them, as in Lucene, Tantivy and ParadeDB. A segment more than a fifth deleted is rewritten at the
next commit.

Not yet:
- **New rows before a commit:** rows become searchable a segment at a time, at `commit`.
- **Background merging:** merges run inside `commit` and block adds, though not queries.
- **Query language:** fields; TIN's dense-term elision.

## Analysis speed

Measured on an M4 laptop with other builds running (`examples/analysis_bench`, the median of three
passes; wall clock, so noisy). Tokens per second through `for_each_token`, and the bytes of a segment
built without positions:

| Corpus | Analyzer | MB/s | M tokens/s | Segment bytes |
|---|---|---|---|---|
| English Wikipedia, 100k docs | `standard` (TIN's default) | 204 | 34.5 | 24.4 M |
| | `whitespace` | 312 | 52.8 | 24.4 M |
| | `standard stem=english stop=english` | 40 | 4.0 | 19.7 M |
| | `simple`, `source_code` | 282-291 | 48-49 | 24.4 M |
| | `regex` (`\w+`) | 125 | 21.2 | 24.4 M |
| | `ngram ngram=3,3` | 65 | 65.3 | 52.7 M |
| | `edge_ngram ngram=2,10` | 104 | 67.8 | 80.3 M |
| | `icu` | 167 | 28.2 | 24.4 M |
| CJK and Thai lines, 100k | `standard` | 56 | 13.9 | 1.17 M |
| | `chinese_compatible` | 30 | 4.8 | 1.01 M |
| | `icu` | 4.9 | 0.6 | 1.00 M |
| | `jieba` (search mode) / `search_mode=off` | 34 / 55 | 9.8 / 14.9 | 1.49 M / 1.29 M |
| | `chinese_compatible convert=t2s` | 14 | 2.2 | 1.01 M |
| | `lindera_zh` / `lindera_ja` / `lindera_ko` | 33 / 25 / 24 | 3.7 / 3.5 / 3.7 | 0.93 / 0.98 / 1.06 M |

Against the engine before this analysis work (`7b39232`), by instructions retired (five alternating
runs, medians; `scripts/engine-instr.py`): building a 250k-document segment with the default
`standard` analyzer takes 0.41x the instructions, with `whitespace` 1.017x; every query workload is
within 0.986-1.003x. Segment bytes are identical for this corpus. pg_search comparisons for the same
features come with the extension's options.

## Analysis data licences

Analysis code and data from other projects, each under its own licence; full texts are in
`licenses/analysis/`. Nothing is copied from ParadeDB or Lead (both AGPL), which are only run to
make test fixtures.

| What | Where it is used | Licence | Text |
|---|---|---|---|
| Lucene's `ASCIIFoldingFilter` table, as ported by Tantivy | `accents=ascii` (`src/analysis/ascii_fold.rs`) | Apache-2.0 (Lucene), MIT (Tantivy's port) | `LICENSE-APACHE`, `tantivy-MIT.txt` |
| NLTK stopword lists, and stopwords-iso's Czech and Polish lists, through the `stop-words` crate | `stop=` | MIT (the crate and stopwords-iso), NLTK's data under Apache-2.0 | `stop-words-and-stopwords-iso.txt`, `LICENSE-APACHE` |
| Stemmers for every language but Czech and Polish, `rust-stemmers` (with one fix, in `vendor/`), generated from the Snowball project's algorithms | `stem=` | MIT | `vendor/rust-stemmers/LICENSE` |
| Czech (Dolamic, aggressive) and Polish (Yarovoy) stemmers, `tantivy-stemmers` | `stem=czech`, `stem=polish` | BSD-3-Clause | `tantivy-stemmers-BSD-3-Clause.txt` |
| ICU4X word segmentation and its dictionaries, `icu_segmenter` | `icu` (cargo feature `icu`) | Unicode-3.0 | `icu4x-Unicode-3.0.txt` |
| Jieba (`jieba-rs`) and its embedded dictionary (from Python jieba) | `jieba` (feature `jieba`) | MIT | `jieba-MIT.txt` |
| OpenCC's conversion dictionaries, through `opencc-jieba-rs` | `convert=` (feature `chinese-convert`) | Apache-2.0 (dictionaries), MIT (the crate) | `opencc-dictionaries-Apache-2.0.txt`, `opencc-jieba-rs-MIT.txt` |
| Lindera (`lindera`, `lindera-analysis`, `lindera-dictionary`) | `lindera_zh`, `lindera_ja`, `lindera_ko` (features `lindera-zh`, `lindera-ja`, `lindera-ko`) | MIT | `lindera-MIT.txt` |
| IPADIC (mecab-ipadic 2.7.0) | `lindera_ja` | IPADIC's own permissive licence | `ipadic.txt` |
| mecab-ko-dic 2.1.1 | `lindera_ko` | Apache-2.0 | `ko-dic.txt` |
| **CC-CEDICT** | `lindera_zh` | **CC BY-SA 4.0** | `cc-cedict-CC-BY-SA-4.0.txt` |

Features that pull in large data are off by default; release packages enable all of them but `lindera-zh` (the user's decision of 2026-12-05).

**Release packages exclude `lindera-zh`; CC-CEDICT is share-alike.** Chinese in release builds is
covered by `jieba` and `icu`. `lindera-zh` stays an opt-in cargo feature: a build that enables it
embeds CC-CEDICT (© MDBG, https://cc-cedict.org/, licensed under Creative Commons
Attribution-ShareAlike 4.0 International, https://creativecommons.org/licenses/by-sa/4.0/), so it
adds CC BY-SA 4.0 data and must carry this attribution and that licence for the dictionary data;
changes to the data must be shared under the same licence. The code is not affected.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option. Unless you explicitly state otherwise, any contribution you intentionally submit for
inclusion in this crate, as defined in the Apache-2.0 license, is dual licensed as above, without
any additional terms or conditions.
