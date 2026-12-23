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

Analyzers that stack tokens (`ngram`, `edge_ngram`) read at most 2^20 tokens of a document
(`highlight-truncated`), whatever its size.

The limit covers the memory the call's bound counts, not every byte the backend uses for it:

- PostgreSQL's own memory for the call: the document, the query and the result as datums, held in
  PostgreSQL's memory contexts;
- what outlives one call: a dictionary tokenizer's dictionary, loaded once a backend on first use;
  each call site's prepared query and remembered bounds; a regular expression's search caches,
  kept with the expression from its first search and sized by the expression, not the text (the
  `regex` crate caps a lazy DFA's cache at 2 MiB a direction): a `regex` tokenizer's, and those
  of the one small expression Jieba matches with; and the rayon pool of the backend's own thread
  that Chinese conversion runs on, so it starts no thread. The scratch a tokenizer keeps between
  calls is counted whole by each call, though only a call that grows it allocates: Jieba's for
  the longest run of Chinese it has cut (at most 106 bytes a character), and Chinese
  conversion's for the longest text it has segmented (at most 202 bytes a byte);
- what a bound snippet reads of the index for its terms' document frequencies, once a term at a
  call site: it reads the index as a search for those terms does, and holds what grows with the
  index, not the document: the manifest of its segments and retired ranges, the list of the parts
  it searches, and its pending rows, one at a time (one row's stored text, its fields and their
  analysis);
- some memory inside the bound grows without a fallible reservation: the analyzer's work (a
  tokenizer's lists, Chinese conversion's, a dictionary tokenizer's lattice and an LSTM's
  states), a span's slot lists and intervals, the matcher's positions and `highlight_info`'s
  JSON. If the allocator refuses one, the backend fails as it would on any allocation failure.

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
