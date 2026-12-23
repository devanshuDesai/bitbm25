# highlight-memory-limit

## Message

highlighting a document of N bytes would pass bitbm25.highlight_memory_limit (L kB)

## SQLSTATE

53400

## Causes

Before a highlight, snippet or `highlight_info` call allocates, it computes the most memory it can
need from its inputs: the document's bytes, the query's terms, phrases and spans, and the field
analyzer's worst case (one-letter tokens, the most a stemmer or folding can grow a word). That
bound is a few hundred bytes per document byte for most analyzers. A call whose bound passes
`bitbm25.highlight_memory_limit` (default 1GB, Postgres's largest single allocation) is held to the
limit as it reads the document: its tokens are counted as they come, a few hundred bytes each, and
the call is refused when the next would pass the limit. English text has about one token in six
bytes. With the default field analyzer (`standard`), the default limit serves English documents of
about these sizes, measured for a query that marks a few words in a hundred and for one that marks
one word in four:

- 15 MB in `highlight`, and in `highlight_ansi` without `wrap_to`, for both queries;
- 9 MB in `highlight_ansi` wrapped (`wrap_to` above 0), for both;
- 8 MB in `highlight_info`, for both;
- 11 MB in a snippet for the first query, and 8 MB for the second.

Part of the bound doesn't change with the document's tokens: the analyzer's buffers (a dictionary
tokenizer's work on a sentence or a chunk, Chinese conversion's on a 4,000-byte chunk) and the
query's largest pattern (a query's patterns are tested one at a time, so the largest is counted
once: at least 24 MB for a regular expression, the `regex` crate's limits counted twice, and 4
bytes for each byte of its pattern). A call held to the limit is charged for a token more than it
has placed, so one whose fixed part, with one token and its mark (the mark's tags included),
passes the limit is refused before it reads the document, however short the document is.

Phrases, spans and snippet fragments, whose memory depends on where the matches fall, are counted
as they are built against what is left of the limit, and refused when they would pass it. An
array's non-NULL elements and its output's slots are counted against the limit before the call
holds them.

Analyzers that stack tokens (`ngram`, `edge_ngram`, and `jieba` in its search mode, which is its
default) read at most 2^20 tokens of a document (`highlight-truncated`), whatever its size.

### What the limit covers

The limit covers memory that grows with the document or the query. It doesn't cover state of a fixed
size that is built once and then kept, as `work_mem` doesn't cover PostgreSQL's caches and plans. No
call is refused because of that state: a call gets the same answer the first time and every later time.

**Inside the limit.** Each part is counted exactly, or by a proven upper bound, but for one: a regular
expression in the query.

- The document's tokens and its distinct terms.
- The analyzer's work on the document: its buffers, a dictionary tokenizer's lists, and Chinese
  conversion's copy of the document and its work on one 4,000-byte chunk.
- The query's largest pattern, compiled, and what it builds while it tests terms. A regular expression
  is counted as 24 MB, which is an estimate. One with hundreds of capture groups can take more: 269 MB
  measured for one of 500. Write a group as `(?:...)`, which captures nothing.
- The marks of the query's terms, patterns, phrases and spans.
- An array's non-NULL elements and its output's slots.
- What the function builds from the marks: the tagged text, the line breaks, the JSON, or the
  fragments and their HTML.
- The document frequencies that a bound snippet keeps at its call site, one for each term it has
  looked up. Where they and a call don't fit the limit together, the site drops them and looks them
  up again.

**Outside the limit.**

Built once in a backend:

- A dictionary tokenizer's dictionary, with everything else that the tokenizer builds once. The
  tokenizer's first use loads it. Each line gives what the backend keeps, then the most it holds
  while it loads:
  - `jieba`: 44.7 MB, 52.6 MB
  - `chinese_convert`: 62.0 MB, 86.3 MB
  - `lindera_ja`: 0.3 MB, 0.3 MB
  - `lindera_ko`: 1.1 MB, 1.1 MB
  - `lindera_zh`: 0.3 MB, 0.3 MB

  Lindera's tokenizers keep a copy for each combination of `lindera_keep_whitespace` and
  `lindera_reading_form` in use, 4 at most.
- What a tokenizer keeps to use again, grown by the longest text that the backend has analyzed, in an
  index build too. A call counts only what its own document needs, so a short call can run beside
  more than it counts. Jieba keeps at most 106 bytes for each character of the longest run of Chinese
  characters it has cut, and 208 bytes. Chinese conversion keeps at most 1.9 MB. Every analyzer keeps
  at most 8 kB for its terms.

Built once at a call site, that is, once for each place in a statement that calls the function:

- The prepared query, at the site's first call, and again when the query's text changes, after the
  last one is freed. The query sets its size, never a document: about 8 kB, and for a query of 1,000
  words 140 bytes a word. Each regular expression adds its compiled form: 70 kB for `\w+`, 2.7 MB for
  `\b\w{50}\b`. A query holds at most 64 patterns.
- A table of 114,688 bytes that remembers the bounds of short documents. The site builds it the first
  time that two documents under 1 kB, of different lengths, need the same place in its first table
  (7,168 bytes, in the 8 kB above). A limit under 112 kB builds none.
- The search state of a `regex` tokenizer, at the first document. The expression sets its size,
  never a document: 60 kB for `\w+`, 2.1 MB for `\b\w{50}\b`. No upper bound is proved for every
  expression. The `regex` crate's 2 MB setting for the cache of a lazy DFA counts the cache's entries,
  not its heap. An expression with hundreds of capture groups can keep hundreds of megabytes: 267 MB
  for one of 500. Write a group as `(?:...)`, which captures nothing.

Not kept after the call:

- PostgreSQL's own memory for the call: the document, the query and the result, each the size of its
  value, in PostgreSQL's memory contexts.
- What a bound snippet reads of the index to count a term's documents is what a search for that term
  reads, and no limit covers either: the list of segments, the list of the parts to search, and one
  pending row at a time.

Some memory inside the limit is allocated without a check for failure: the analyzer's lists, a
span's positions and intervals, the matcher's positions, and `highlight_info`'s JSON. If the
operating system refuses one of these allocations, the backend stops, as it does at any such failure.

## Diagnose

The DETAIL gives the call's memory bound from the document's size, and when that passes the limit,
that held to the limit the call was refused before it read the document (its bound for a single
token passed the limit: its fixed part, or one token and its mark) or as it read it (its tokens or
marks did); for a call within its bound, the bound and what its phrase or span marks, or its
fragments' HTML, needed past it.

## Fix

Highlight a shorter document (a `substring` of it, or an expression column of its first part); for
a call refused before it read the document, highlight with a simpler query (no regular
expression) or analyzer. Or have a superuser raise `bitbm25.highlight_memory_limit` for the role,
the database or the server (`ALTER ROLE ... SET`, `ALTER DATABASE ... SET`, `postgresql.conf`).
The setting is SUSET, as `temp_file_limit` is, so a user can't lift the protection alone.

## Example

```
ERROR:  highlighting a document of 100000 bytes would pass bitbm25.highlight_memory_limit (1024 kB)
DETAIL:  Its memory bound, from the document's bytes, its analyzer and its query, is 52442 kB. Held to the limit, it was refused before it read the document, where that bound for a single token passes the limit (the part no token changes: its analyzer's buffers and its query's largest pattern, at least 24 MB for a regular expression; with one token and its mark, the mark's tags included), or as it read the document, where its tokens or marks did.
HINT:  Highlight a shorter document or with a simpler query, or have a superuser raise bitbm25.highlight_memory_limit.  See bitbm25 error highlight-memory-limit.
```
