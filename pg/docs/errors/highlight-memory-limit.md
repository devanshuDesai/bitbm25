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
the call is refused when the next would pass the limit, so one call can't run the server out of
memory. English text has about one token in six bytes. With the default field analyzer
(`standard`), the default limit serves English documents of about these sizes, measured for a
query that marks a few words in a hundred and for one that marks one word in four:

- 15 MB in `highlight`, and in `highlight_ansi` without `wrap_to`, for both queries;
- 9 MB in `highlight_ansi` wrapped (`wrap_to` above 0), for both;
- 8 MB in `highlight_info`, for both;
- 11 MB in a snippet for the first query, and 8 MB for the second.

Phrases, spans and snippet fragments, whose memory depends on where the matches fall, are counted
as they are built against what is left of the limit, and refused when they would pass it.

Analyzers that stack tokens (`ngram`, `edge_ngram`) read at most 2^20 tokens of a document
(`highlight-truncated`), whatever its size.

## Diagnose

The DETAIL gives the call's memory bound from the document's size, and when that passes the limit,
that the call's tokens or marks, held to the limit, needed more; for a call within its bound, the
bound and what its phrase or span marks, or its fragments' HTML, needed past it.

## Fix

Highlight a shorter document (a `substring` of it, or an expression column of its first part), or
have a superuser raise `bitbm25.highlight_memory_limit` for the role, the database or the server
(`ALTER ROLE ... SET`, `ALTER DATABASE ... SET`, `postgresql.conf`). The setting is SUSET, as
`temp_file_limit` is, so a user can't lift the protection alone.

## Example

```
ERROR:  highlighting a document of 100000 bytes would pass bitbm25.highlight_memory_limit (1024 kB)
DETAIL:  Its memory bound, from the document's bytes, its analyzer and its query, is 52442 kB; held to the limit as it read the document, its tokens or marks needed more.
HINT:  Highlight a shorter document, or have a superuser raise bitbm25.highlight_memory_limit.  See bitbm25 error highlight-memory-limit.
```
