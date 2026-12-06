# Piece 6: Analysis (tokenizers, token filters, stopwords, synonyms)

Date: 2026-12-03. Revision 7 (after review rounds 1 to 5 and a stand-in review; changes at the end). Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation"), and uses the names of 0a's plan (`docs/superpowers/plans/2026-12-03-foundation-engine.md`
on `found-engine-0a`) and 0b's plan (`docs/superpowers/plans/2026-12-03-foundation-extension.md` on
`found-ext-0b`). Wave 2, built beside pieces 1+2 (Query language) and 7 (Covering).

Sources. ParadeDB pg_search 0.27 docs and code (`_ext/paradedb`: `docs/reference/tokenizers/*`,
`docs/reference/token-filters/*`, `tokenizers/src/*`, `common/src/api/tokenizers/typmod/*`) and
Tantivy (`_ext/tantivy/src/tokenizer/*`), cited [pdb-x] as in `competitor-features.md` §5. TIN:
[ps-indexes] `https://planetscale.com/docs/postgres/search/reference/indexes`; Lead (TIN's open
stand-in, AGPL, read for behaviour and run by fixture scripts, never copied): `tokenizer/src/*`.

## Intent

TIN has two tokenizers and TIN's options; pg_bitbm25 has the same two tokenizers but only some of
TIN's options. ParadeDB has thirteen tokenizers, eight filters, stopwords in fifteen languages,
twenty stemmers and synonyms. This piece closes all of it inside the foundation's shape: every
analysis is a per-field opclass parameter (a storage-class switch), resolved into the engine's
`Analyzer` text form that the schema descriptor stores; nothing changes for an index that doesn't
ask for it.

## Goals

1. Every TIN analysis option and value ([ps-indexes]): `long_tokens` = `split | truncate |
   discard`, `graphemes` = `emoji | retain | discard`, and today's options, producing exactly Lead's
   terms and positions.
2. Every ParadeDB tokenizer and filter, with its options, producing ParadeDB's tokens except where
   a difference is listed here on purpose.
3. Index-time stopwords in every language either competitor offers, several at once, and custom
   lists.
4. Query-time synonyms with ParadeDB's rule format and matching rules.
5. No cost for indexes that don't use a feature: default analysis build time and size pass the
   foundation's gate.

## Non-goals

- Several analyses of one column inside one index, chosen per query (ParadeDB's `alias`). It needs
  a SQL form that names a field other than by its expression, which is planner work (piece 3).
  Until then, index an expression of the column as a second field with the other analysis and
  query that expression: `(body), ((body || '')) bitbm25_text_ops (tokenizer = 'ngram', ...)`,
  then `(body || '') ==> 'q'` (two indexes on one column would conflict: the foundation's
  "Index choice" errors on differing analyzers). Reported to the user (see "Calls").
- Changing analysis without a rebuild. The foundation freezes "Changing any option needs REINDEX";
  ParadeDB's `ALTER INDEX ... SET (search_tokenizer)` is offered as the `retired` switchover.
- `score_stop_words` and dense-term elision (piece 4). The `tokenize` preview function (piece 4).
- Index-time synonyms or token graphs (foundation, "Positions": multi-word synonyms are query-time).

## Anti-goals

- A slower default. The default `unicode` path stays a direct loop, not a chain of boxed filters.
- Silent option drops (ParadeDB silently ignores stopword languages it has no list for). Every
  unknown or unavailable value is an error.
- A separate scoring model for synonyms. Their alternatives score as ordinary TINQL terms.

## Options

All are per-field opclass parameters of `bitbm25_text_ops` / `bitbm25_text_array_ops` (0b's
`bitbm25_text_options` in `pg/src/options.rs`), and index-level `WITH` options acting as defaults
(foundation, "The index shape"). **Defaults never depend on the tokenizer** (TIN's rule; ParadeDB's
`literal` and `source_code` change defaults, which we don't copy). Each maps to one key of the
analyzer text form.

| Option | Values (default) | Applies to |
|---|---|---|
| `tokenizer` | `unicode` (default), `whitespace`, `simple`, `literal`, `regex`, `ngram`, `edge_ngram`, `source_code`, `icu`, `chinese_compatible`, `jieba`, `lindera_zh`, `lindera_ja`, `lindera_ko` | all |
| `regex_pattern` | a regex, required with `regex` | `regex` |
| `ngram_min`, `ngram_max` | 1..=255, `min ≤ max`, required with `ngram`/`edge_ngram` | `ngram`, `edge_ngram` |
| `ngram_prefix_only` | `false` | `ngram` |
| `token_chars` | subset of `letter,digit,whitespace,punctuation,symbol` (`letter,digit`) | `edge_ngram` |
| `jieba_search_mode` | `true` | `jieba` |
| `chinese_convert` | unset, `t2s`, `s2t`, `tw2s`, `tw2sp`, `s2tw`, `s2twp` | `jieba`, `chinese_compatible` |
| `lindera_nfkc`, `lindera_reading_form`, `lindera_keep_whitespace` | `false` (`reading_form` refused for `lindera_zh`) | `lindera_*` |
| `case_folding` | `fold` (default), `preserve` | all |
| `accent_folding` | `fold` (default), `preserve`, **`ascii`** | all |
| `stemmer` | today's 18 ISO codes (`en`, `fr`, ...) plus **`cs`**, **`pl`**; the text form keeps Snowball names (`stem=english`), as today | all |
| `stopwords` | comma list of ISO codes, as `stemmer` takes (unset); the text form writes `stop=` with Snowball names, comma-separated | all |
| `stopword_list` | custom words, whitespace or comma separated (unset) | all |
| `min_token_bytes` | 0..=2692 (0: off) | all |
| `max_token_bytes` | 4..=2692 (256) | all |
| `long_tokens` | `split` (default), `truncate`, `discard` | all |
| `graphemes` | `emoji` (default), `retain`, `discard` | `unicode` |
| `alpha_num_only` | `false` | all |
| `trim` | `false` | all |
| `search_tokenizer` (0b) and `search_<option>` for each option above | inherit the index side | the search analyzer |

A value that is invalid, contradicts another (`stemmer` with `case_folding = preserve`, as today;
`ngram_min > ngram_max`; `regex` without `regex_pattern`; a per-field option its tokenizer doesn't
take, such as `graphemes` on `whitespace` or `regex_pattern` without `regex`), or names a tokenizer
this build lacks (below), fails `CREATE INDEX` with `option-invalid` (`22023`) or
`analyzer-not-built` (`0A000`), whose HINT gives the corrected clause. An index-level `WITH` default that a field's tokenizer doesn't take (`WITH (stopwords = 'en')` on an
index with an `edge_ngram` field) is skipped for that field, since it is only a default. The same
checks run on the resolved search analyzer (`search_tokenizer = regex` needs `search_regex_pattern`). **n-gram tokenizers
refuse token-dropping filters**: with `ngram` or `edge_ngram`, `stopwords`, `stopword_list`,
`min_token_bytes`, `alpha_num_only` and `trim` are `option-invalid` (they act on words, and these
tokenizers emit grams, some of them all spaces), and so is `stemmer` with `ngram` (a stem of a
gram means nothing); grams of either n-gram tokenizer are never cut or dropped by the long-token
policy (they are bounded by `ngram_max` already). `ngram` applies case and accent folding to the whole value before gramming and nothing
after, so no gram folds to nothing. `edge_ngram` cuts prefixes from the original word and then runs
each prefix through the filters, as ParadeDB; a prefix the filters empty (a word that starts with
combining marks, which are alphabetic) is simply not emitted and is not a drop: the word's
position is taken by its first emitted prefix, and a word with none takes no position.
Together these mean no gram is ever dropped, which the positions below rely on.

## Semantics

### The pipeline

For each value (each array element in order; elements separated by the field's `position_gaps`
rule, which 0a's builder applies): **tokenize → `trim` → case fold → stopwords → (if a stemmer is
set: NFC → stem) → accent fold → `alpha_num_only` → `min_token_bytes` → long-token policy.** Each step that removes a token makes the
next kept token's position increment one larger (0a's `for_each_token` increment), so `preserve`
gaps hold the place; tokens a tokenizer never emits (spaces, punctuation, discarded graphemes) take
no position. This order is TIN's for the options TIN has (Lead `tokenizer/src/normalizer.rs`: with
a stemmer, lowercase, NFC, stem, accent fold; without one, `folder.rs` folds case and accents with
no NFC; long tokens last, `compiled.rs`), with ParadeDB's extra filters
placed where they are cheapest. It differs from ParadeDB's own order (stopwords after stemming and
folding, [pdb] `tokenizers/src/manager.rs` filter chain) on purpose: a stopword list is written in
surface forms, and `this` stemmed to `thi` would escape it.

### TIN's options (must equal Lead)

- **Case folding** is per character (`char::to_lowercase`, so a final `Σ` becomes `σ`), as Lead
  does; today's `str::to_lowercase` (final sigma `ς`) changes.
- **NFC only before stemming**, as Lead: with a stemmer the token is NFC-normalized and stemmed;
  without one, nothing normalizes it (so with `accent_folding = preserve`, decomposed `é` stays
  decomposed, as in Lead).
- **`long_tokens`** (limit `max_token_bytes`, in UTF-8 bytes, applied after normalization):
  `split` cuts at grapheme-cluster boundaries into chunks of at most the limit, falling back to
  character boundaries inside one cluster longer than the limit; each chunk takes the next position.
  `truncate` keeps the longest whole-grapheme prefix within the limit, dropping the token if even
  its first grapheme is longer. `discard` drops the token. Today's split on character boundaries
  changes to grapheme boundaries.
- **`graphemes`** (non-word segments of the `unicode` tokenizer): `emoji` keeps a grapheme that is
  an emoji (today); `retain` also keeps any grapheme holding a Symbol or Mark character (ZWJ, VS15 and
  VS16 ignored), letters and numbers allowed beside them, and never one holding Punctuation,
  Separator or Other (control, format, unassigned) characters, as Lead's `RetainGraphemes`; `discard` keeps only
  word segments. Which graphemes count as emoji is whatever Lead's fixtures say (Lead uses the
  `emojis` crate; ours uses Unicode's emoji data); differences found are fixed toward Lead.
- A word segment that UAX #29 formed from whitespace and the combining marks after it, and that
  counts as a word by `unicode_words()`'s own rule from unicode-segmentation's tables, as Lead does
  (0a's code uses `char::is_alphanumeric`; this piece switches to that rule; some marks, such as
  U+0363–U+0374, are Alphabetic), has its leading whitespace
  trimmed and is emitted as a word under **every** `graphemes` policy, as Lead's `UnicodeIter`
  does; if it then folds to nothing (default accent folding) it is a dropped token and leaves a
  `preserve` gap, and with `accent_folding = preserve` the marks are stored. ParadeDB's
  `unicode_words` keeps the same segment with its leading whitespace; that is a listed fixture
  difference.

These change today's output for some texts, so `ANALYSIS_VERSION` becomes 2. Format 7 already
forces a rebuild, so no index is affected twice.

### ParadeDB's tokenizers

Positions are whole-text ordinals unless stated. "Same tokens as ParadeDB" is checked by fixtures.

- `simple`: maximal runs of `char::is_alphanumeric` ([pdb] Tantivy `simple_tokenizer.rs`).
- `literal`: the whole value is one token, then the filters. ParadeDB's `literal` is `tokenizer =
  literal, case_folding = preserve, accent_folding = preserve`; its `literal_normalized` is
  `tokenizer = literal, accent_folding = preserve`. `trim` (on any tokenizer) removes leading and
  trailing whitespace from each token and drops a token left empty, as ParadeDB's `trim` filter.
- `regex`: every non-overlapping leftmost-first match of `regex_pattern` (the `regex` crate) is a
  token ([pdb-regex-tok]). An empty match is skipped and the scan resumes one character later; Tantivy's tokenizer stops
at the first empty match (`regex_tokenizer.rs`), which we treat as a defect and list as a
difference.
- `ngram`: character n-grams over the whole (folded) value, spaces included ([pdb-ngram]). With
  `ngram_prefix_only`, only grams starting at the first character. **Position of a gram = the index
  of its first character**: the first gram of each start (the field's very first token included)
  has increment 1, the longer grams of the same start increment 0, so 0a's `field_tokens` places
  the first start at 0 under both modes. No gram is dropped (above), so `collapse` and `preserve`
  place them alike, and when the search analyzer is the same n-gram tokenizer a phrase over the
  field is a substring match for any `min..=max` (ParadeDB allows positions only when `min = max`);
  with another `search_tokenizer` the query's tokens are that tokenizer's.
- **Byte ranges.** Every token's range (0a's `for_each_token` callback) is a range of the
  **original** value's bytes. When text is rewritten before tokenizing (`ngram`'s folding,
  `chinese_convert`, `lindera_nfkc`), the rewrite keeps a source map: each rewritten piece (a
  grapheme cluster for folding and NFKC, a converted phrase for OpenCC) remembers the source byte
  range it came from, and a token's range runs from the start of its first piece's source to the
  end of its last's, even when lengths changed (`İ`, `ß`, ligatures, fullwidth forms, converted
  characters). Ranges **may overlap or nest** for `ngram`, `edge_ngram` (every prefix starts at its
  word) and Jieba's search mode (parts inside the word); piece 4's highlights merge them. Every
  other tokenizer's ranges ascend without overlapping; a `long_tokens = split` continuation chunk
  keeps today's empty range at the token's end, and a `truncate`d token spans its whole source
  word, as Lead's `source_spans.rs`.
- `edge_ngram`: words are maximal runs of the `token_chars` classes (letter `is_alphabetic`, digit
  `is_numeric`, punctuation and symbol by Unicode general category, whitespace `is_whitespace`) in
  the original text; each word yields its prefixes of `min..=max` **original** characters, each
  prefix then going through the filters as a token (as ParadeDB cuts `text[word_start..end]` and
  lowercases afterwards), all at the word's position (the first emitted prefix increment 1, the
  rest 0; see above for prefixes the filters empty); a word
  shorter than `min` yields nothing and takes no position ([pdb-edge], `edge_ngram.rs`).
- `source_code`: maximal runs of alphabetic and numeric characters split where the class changes
  (upper case; any other alphabetic character counts as lower; numeric by `char::is_numeric`, as
  ParadeDB's `code.rs`), except that an upper case letter followed by lower case starts a word
  (`PigCaféFactory2` → words `Pig Café Factory 2` before the filters, `pig cafe factory 2` after
  the default ones; `HTTPServer` → `HTTP Server`) ([pdb-source]). Its words never overlap.
- `icu`: ICU4X `WordSegmenter` in auto mode (dictionaries for Chinese, Japanese, Thai, Lao,
  Khmer, Burmese); word segments containing an alphanumeric character are tokens, the rest are not
  ([pdb-icu] `icu.rs`); `graphemes` does not apply.
- `chinese_compatible`: each character in ParadeDB's CJK ranges (U+3400–U+4DBF, U+4500–U+9FFF,
  U+20000–U+2A6DF, U+2A700–U+2CEAF, as `cjk.rs` has them) is a token; other alphanumeric runs are
  kept whole; anything else is dropped ([pdb-cjk]).
- `jieba`: jieba-rs segmentation with its embedded dictionary; in `jieba_search_mode` the sub-words
  of a long word are emitted too, in ParadeDB's order (the sub-words, then the word) and **all at
  one position** (the first increment 1, the rest 0) ([pdb-jieba], `manager.rs`).
- `lindera_zh`, `lindera_ja`, `lindera_ko`: Lindera with CC-CEDICT, IPADIC and ko-dic, normal mode,
  whitespace dropped unless `lindera_keep_whitespace`; `lindera_nfkc` normalizes first;
  `lindera_reading_form` emits readings (Japanese, Korean) ([pdb-lindera]).
- `chinese_convert` converts the whole value (OpenCC's tables) before tokenizing ([pdb-cjk]).

### Filters

- `accent_folding = ascii`: Lucene's `ASCIIFoldingFilter` table (ParadeDB's `ascii_folding`:
  `ß`→`ss`, ligatures, fullwidth forms, circled letters), ported from Lucene (Apache-2.0).
  `fold` stays TIN's (NFD, marks dropped, NFC).
- `stemmer`: `cs` (Dolamic aggressive) and `pl` (Yarovoy), ParadeDB's two extra languages.
- `stopwords`: each language code's list, unioned with `stopword_list`; matched against the NFC form of
  the token as it stands at that step (case-folded if `case_folding = fold`, not yet stemmed or
  accent-folded; the token itself is not changed by that comparison); the lists are stored
  lowercase and NFC, so with `case_folding = preserve` matching is exact-case. Languages: every NLTK list the engine ships today (18 Snowball
  languages plus NLTK's others, each given in SQL by its ISO 639-1 code and in the text form by its
  language name, from one table in the code), and `cs`, `pl` from the stopwords-iso lists (MIT; the `stop-words` crate's `iso` feature, which
  Tantivy also uses for them), so every one of ParadeDB's fifteen exists; a language without an
  ISO 639-1 code (NLTK's `hinglish`) is given by its name in SQL too. The lists are checked-in data with their source and licence recorded.
- `alpha_num_only`: drops a token holding any character outside ASCII `a-z A-Z 0-9`.
- `min_token_bytes`: drops a token shorter than this many bytes (ParadeDB's `remove_short`).
  ParadeDB's `remove_long` is `max_token_bytes` with `long_tokens = discard`.
- ParadeDB's `remove_emojis` is `graphemes = discard`; its `lowercase` is `case_folding`.

### Search analyzer

The search analyzer (0a/0b) is the index analyzer with every `search_<option>` that is set
replacing its option; typically `tokenizer = edge_ngram, search_tokenizer = unicode` for
autocomplete ([pdb-searchtok]). TINQL literals use it (piece 1+2); `Analyzer::literal()` (0a) is the same with stemming, every stopword source (`stopwords` and
`stopword_list`), `min_token_bytes` and the long-token policy off (a literal fragment is part of a
term, so `ca*` still matches `cat` under `min_token_bytes = 3`); this piece extends 0a's
`literal()` to the options it adds. On an n-gram field a pattern literal is tokenized by the
n-gram tokenizer like any text, so it becomes grams (rarely useful; documented).

### Synonyms (query-time)

`bitbm25.expand_synonyms(index regclass, field text, words text, rules text[], mode text DEFAULT
'all', max_alternatives int DEFAULT 32) RETURNS text` returns TINQL for `==>`:

```sql
SELECT * FROM docs
WHERE body ==> bitbm25.expand_synonyms('docs_idx', 'body', 'sofa bed',
                                       ARRAY(SELECT rule FROM my_synonyms));
-- e.g. returns: ["sofa" "couch" "settee chair"] ["bed"]
```

- Rules are Solr's format ([pdb-syn]): `a, b, c` (equivalence) and `x y => p, q r` (directed);
  `\,` escapes a comma; `#` comments and blank lines are ignored. A rule that doesn't parse raises
  `synonym-rule-invalid` naming its array index and byte offset.
- Every rule side and `words` are analyzed with the field's search analyzer (`field` may be NULL
  for a one-field index). At each position, among the rules whose left side matches the word
  sequence there, the **longest** match length wins, and **every** rule of that length contributes
  (ParadeDB's `expand.rs` unions them); if that union is only the typed words (a no-op), the
  length is skipped and the next shorter matching length is tried, as `expand.rs` does: an equivalence group gives all its members, a directed rule
  its right side. The typed words are kept if any contributing rule lists them (an equivalence
  group always does) and dropped otherwise, as ParadeDB does. Rules don't chain. A rule word the
  analyzer drops (a stopword) makes the rule invalid (`synonym-rule-invalid`, ParadeDB's
  `DroppedWord`); a side may hold at most 256 comma-separated terms before analysis, as ParadeDB. ParadeDB also reads
  at most 1024 rules per key; we deliberately apply every rule passed in the array (the caller
  chose them), and say so in the docs.
- The output is TINQL, which the parser analyzes with the same search analyzer the rules were
  matched with, so an autocomplete field (`edge_ngram` index, `unicode` search) searches synonym
  alternatives exactly as it searches typed words.
- Output: each matched run becomes `[alt1 alt2 ...]` with every alternative a quoted TINQL phrase
  of its **original text** (so the TINQL parser analyzes it once); an unmatched word becomes a
  quoted phrase of itself, except a word that yields no token while `without_stop()` yields some
  (a stopword), which is dropped, as the TINQL parser would drop it. The original text of a run is
  the source range from its first token's start to its last token's end. `mode = 'all'` joins the runs by juxtaposition (AND), `'any'` wraps them
  in one `[...]` (OR). Within a run the alternatives are deduplicated by analyzed form, keeping
  the first original text in rule-array order (the typed words first), and sorted by analyzed form,
  bytewise (ParadeDB keeps them in a sorted set), so the output is deterministic. Quoting
  escapes `" \ _ [ ]`.
- At most `max_alternatives` alternatives per run (an optional sixth argument, default 32, as
  ParadeDB's `synonyms_max_alternatives`). ParadeDB truncates silently past it; we raise
  `synonym-too-many-alternatives`, whose HINT gives the call with the needed value.
- Arguments: `field` names a field the way `pg_attribute` names the index's column (`body`, or
  `expr`, `expr1`, ... for expression columns), and a jsonb text sub-field as `<column> #>>
  '{path}'` (e.g. `meta #>> '{a,b}'`); DETAIL lists the index's valid names. An unknown `field`, a
  NULL `field` on a multi-field index, a `mode` other than `all` or `any`, a field whose search
  analyzer stacks tokens (n-grams, Jieba's search mode: synonym runs over stacked tokens are
  undefined), or a multi-word alternative on a field without positions raise
  `synonym-argument-invalid` (22023). An index that is not bitbm25 raises the foundation's
  `not-a-bitbm25-index` (42809), as every other pg_bitbm25 function does (amended 2026-12-05,
  analysis Task 12 ruling 4). Matching runs over the token sequence and ignores
  `preserve` gaps.
- The function is `STABLE` and `PARALLEL SAFE` (so 0b's leaf rule, which refuses volatile right
  sides, accepts it) and not `STRICT` (`field` may be NULL); a NULL `words` returns NULL (so `==>`
  is UNKNOWN), and NULL `rules` mean no rules.
- `bitbm25.check_synonym_rule(rule text) RETURNS bool` (`IMMUTABLE`) parses one rule without an
  index, for a `CHECK` constraint on a rules table, so bad rules are refused at `INSERT` as in
  ParadeDB.
- Scoring is TINQL's: a matching alternative's terms score as terms. ParadeDB instead scores a
  group of single words as one blended term; we document the difference.
- The engine part (`src/synonym.rs`: parse rules, match, emit TINQL) has no Postgres concepts; a
  Python binding is left for later (`mod py` is not this piece's).

### Build features

ICU, Jieba, the three Lindera dictionaries and the Chinese conversion tables are large, so each is a
cargo feature of the engine crate (`icu`, `jieba`, `lindera-zh`, `lindera-ja`, `lindera-ko`,
`chinese-convert`), off by default; `pg/Cargo.toml` forwards them, and piece 5's release packages
enable all of them. An index naming a tokenizer the running build lacks fails at `CREATE INDEX`
and, if built elsewhere, at open, both with `analyzer-not-built` (`0A000`, HINT naming the package
or cargo feature that has it). In the engine, `Analyzer::from_str` returns `InvalidInput` with
`Diagnostic::Refused { id: "analyzer-not-built", values: [("tokenizer", ..), ("feature", ..)] }`,
and 0b's descriptor open path passes it through `raise_engine` (not `index-corrupted`). Every other tokenizer and filter is always built.
Code dependencies must be MIT/Apache/BSD/Unicode-licensed (ICU4X: Unicode-3.0; jieba-rs and
Lindera: MIT; Lucene's folding table: Apache-2.0), and the builder refuses any AGPL source
(ParadeDB's tokenizer code is read, never copied). Dictionary data carries its own licence, which
the builder records with its full text in the README before embedding: IPADIC (its own permissive
licence), ko-dic (Apache-2.0), jieba's dictionary (MIT), OpenCC's conversion tables (Apache-2.0) and
CC-CEDICT, which is **CC BY-SA 4.0**:
a package that enables `lindera-zh` must carry its attribution and share-alike notice for that
data (see "Calls").

## Storage and format

No new section, tag or descriptor field. The resolved analyzer text forms (index and search) and
`ANALYSIS_VERSION` already sit in the schema descriptor (0b), and equal positions are already
allowed (foundation, "Positions"). **Text form:** today's grammar stays (`<tokenizer> key=value
...`, whitespace-separated; `standard` names `unicode`; `case`, `accents` and `maxtoken` always
written, as today, so the default form is still `standard case=fold accents=fold maxtoken=256`).
Each new option adds one key, written only when it differs from its default, in this order:
`regex=`, `ngram=<min>,<max>`, `prefix_only=on`, `token_chars=`, `search_mode=off`,
`convert=`, `nfkc=on`, `reading_form=on`, `keep_whitespace=on`, `stop=` (comma-separated
language names, as today's key, now allowing several), `stoplist=`, `mintoken=`,
`long=truncate|discard`, `graphemes=`, `alnum_only=on`, `trim=on` (every key keeps today's
`key=value` form); `accent_folding = ascii` is the new value `accents=ascii` of today's key.
New tokenizer names follow the option values (`simple`, `literal`, `regex`, `ngram`, ...).
Values that may hold spaces, `=` or non-ASCII (`regex_pattern`, `stopword_list`) are
percent-encoded (RFC 3986: unreserved characters kept, every other byte `%XX` with upper-case hex). A `stopword_list` is stored canonically: each word
case-folded when `case_folding = fold`, NFC, deduplicated, sorted bytewise. Parsing refuses
unknown keys, duplicates and bad values, as today. A bare `whitespace` text form keeps today's
core defaults (`case=preserve accents=preserve maxtoken=none`, the engine's `Analyzer::whitespace()`
for its Python host); pg always resolves options into a full text form (TIN's fold, fold, 256
unless set), so the descriptor never holds a bare form. `ANALYSIS_VERSION` becomes 2.

## Feature class and switches

Every tokenizer and filter is **storage** class: off unless the index definition names it, and
switched by a new index definition plus the foundation's `retired` switchover. Synonyms are
**query-only**. No GUC.

## Exactness

Analysis is a pure function of (text, options, `ANALYSIS_VERSION`); the same function runs at build,
in the pending segment, in the per-row matcher and for highlights. A segment or pending entry built
under another analysis version or text form is refused (`reindex-required`, the foundation's
schema identity). Pruning is untouched: BM25 length counts every emitted token, stacked (equal
position) ones included, and bounds are computed from what is stored.

## Speed risks and gate workloads

Risks: restructuring the analyzer into a pipeline slows the default build (the gate allows 105%
paired build time and 102% size); a larger `.so` with all features (dictionaries are static data,
paged in only when used; cold-start is measured by the foundation's cold workload). The default
`unicode` path must stay a single pass with no per-token dynamic dispatch.

Workloads added (build time, size, top 10 and count, compared with pg_search's same feature):
`expand_synonyms` with 1,000 rules against `pdb.expand` over a rules index;
English Wikipedia with `stemmer = en, stopwords = en`; an `edge_ngram(2,10)` + `search_tokenizer =
unicode` autocomplete index queried with 1- to 6-character prefixes; `ngram(3,3)` substring search;
`source_code` on a code corpus; `jieba`, `lindera_zh`, `lindera_ja`, `lindera_ko` and `icu` on
Chinese, Japanese, Korean and Thai Wikipedia samples (the builder fetches them into
`/Volumes/ExternalData`). Every ratio below 1.0 goes to the README
and to the user with this spec's recommendation, as the foundation requires: ship as is, because
each is a storage-class option that costs nothing unless an index names it.

## Tests

- `tests/analysis.rs`: each tokenizer and filter against hand-written cases; increments and equal
  positions for every drop path; option text forms round-trip; every invalid combination errors.
- **Lead fixtures**: `scripts/lead-fixtures.sh` and `lead_fixtures.py` extended to emit positions,
  and to run every combination of `long_tokens`, `graphemes`, `position_gaps` and
  `max_token_bytes ∈ {4, 7, 256}` over `fixtures/tin-analysis/corpus.txt`, plus new lines for final
  sigma, decomposed accents before stemming, grapheme clusters over the limit, keycaps, `⭐️`, `©`,
  and combining marks after spaces. Terms, positions and lengths must equal Lead's exactly.
- **ParadeDB fixtures**: `scripts/pdb-fixtures.sh` (new, Docker, ParadeDB's image) runs
  `paradedb.tokenize` for each tokenizer and filter option over a multilingual corpus. Each case runs
  ours with the options that express ParadeDB's configuration of it (ParadeDB's `literal`:
  `case_folding = preserve, accent_folding = preserve, max_token_bytes = 2692`; its
  `literal_normalized`: the same with `case_folding = fold`; its
  `source_code`: `accent_folding = ascii`; its defaults elsewhere spelled out), so tokenizer-
  dependent defaults are not differences. Tokens must then equal ours except these listed
  differences, each asserted explicitly: literal values over 2692 bytes (split here, whole there);
  the leading whitespace of a combining-mark word (trimmed here, as Lead); stopword lists and their
  place (before stemming); length filters after normalization (ParadeDB's run before lowercasing);
  option defaults (accent folding on, so `café` survives `alpha_num_only` unless
  `accent_folding = preserve`); `max_token_bytes` capped at 2692 (ParadeDB's `remove_long` has no
  cap); n-gram and Jieba positions and n-gram folding of the whole value (edge n-grams fold after
  cutting, as ParadeDB, so they are not a difference); empty regex matches skipped; the refused n-gram filter combinations; stems, which follow Lead's
  `rust-stemmers` (Snowball as Lead has it) where ParadeDB's Tantivy uses `frostem` (Snowball 3,
  with Dutch pinned to the old Porter), so languages Snowball 3 changed stem differently;
  `whitespace` splitting on Unicode whitespace (TIN, Lead and ours) where Tantivy splits on ASCII
  whitespace only (NBSP, U+3000); `remove_long` values below 4 (our `max_token_bytes` minimum).
  The script pins the ParadeDB image to the version whose source is in `_ext/paradedb` (0.26).
- `pg/t/031_lead_analysis.pl` (new) with `pg/t/lead_analysis_queries.txt`: Lead and pg_bitbm25
  indexes under `long_tokens = truncate | discard`, `graphemes = retain | discard`, small
  `max_token_bytes`, both gap modes; same rows for term, phrase and wildcard queries.
- **SQL oracle**: cases for `stopwords`, `stopword_list`, `min_token_bytes` and
  `expand_synonyms` over the whitespace tokenizer, which the Python oracle reproduces
  independently. Other tokenizers are checked by fixtures (a Python copy of ICU or Jieba would use
  the same dictionaries and prove nothing more).
- pg regression: `options_tests` for every option, its errors and HINTs; `expand_synonyms` with
  each rule form, escapes, longest match, `mode`, and errors.

## Interfaces consumed

From 0a: `Analyzer` (`Display`/`FromStr` text form), `ANALYSIS_VERSION`,
`for_each_token(text, f(&str, Range<usize>, u32))` with increments, `Analyzer::literal()`,
`field_tokens(a, gaps, value: TextValue, f(&str, u32))` (the builder's position placement, also
used by piece 1+2's parser and matcher and by the oracle),
`FieldSpec { analyzer, search_analyzer, gaps, .. }`, `PositionGaps`, `Diagnostic::Refused`. From
0b: `bitbm25_text_options` (local reloptions) and `FieldOptions`/`field_options` in
`pg/src/options.rs`; `Diag`/`raise_engine` in `pg/src/diag.rs`; the error catalog
`pg/docs/errors/<id>.md`; the schema descriptor's analyzer strings. `Analyzer::max_token()` (0a Task 4), and `Analyzer::without_stop()`, which piece 1+2 adds to
`src/analyzer.rs` (the one function it adds there; this piece extends it so it turns off every
stopword source, `stopword_list` included, and nothing else). This piece keeps
those functions' signatures and meaning while restructuring the analyzer: `literal()` is the same
analyzer with stemming, stopwords, `min_token_bytes` and the long-token policy off (piece 1+2
refuses a pattern literal longer than `max_token()`), and positions follow `field_tokens`'s rule
everywhere (the builder, whose one-field fast path places tokens the same way since 0a's
`d0ab6ae`, the matcher, the oracle and the TINQL parser). Provides to 1+2: tokens with increments, including 0
for stacked tokens; to piece 4: the same for `tokenize` and highlights.

## File ownership (wave 2)

Owns: `src/analyzer.rs`; new `src/analysis/` (one module per tokenizer or filter family);
`src/synonym.rs` and its one `mod` line in `src/lib.rs`; in `src/highlight.rs`, `words` only (it
sorts and merges token ranges before `snippet` slices the text, since n-gram and Jieba ranges now
overlap and 0a's `snippet` assumes they don't; piece 1+2 touches only that file's match arms); `Cargo.toml` (features and
dependencies); `tests/analysis.rs`; the analyzer tests in `tests/contract.rs` (`mod text`: text
forms, version 2, `whitespace stop=english` now valid);
`fixtures/tin-analysis/*`, `fixtures/pdb-analysis/*`; `scripts/lead-fixtures.sh`,
`scripts/lead_fixtures.py`, `scripts/pdb-fixtures.sh`; in `pg/`: the text-field parameters in
`pg/src/options.rs` and `pg/src/options_tests.rs`, `pg/src/synonyms.rs` (new) and its one `mod`
line in `pg/src/lib.rs`, `pg/Cargo.toml` features, `pg/t/031_lead_analysis.pl`,
`pg/t/lead_analysis_queries.txt`, the docs pages of its ids; its case and workload files in
open-search-bench. Piece 7 edits none of these; piece 1+2 adds one function to `src/analyzer.rs`, `without_stop()`,
and nothing else here.

## Errors

Every HINT ends with its id (foundation, "Diagnostics").

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `option-invalid` (0b's) | 22023 | bad value or combination | the corrected opclass clause |
| `analyzer-not-built` | 0A000 | tokenizer feature missing, at create or open | the package or cargo feature that has it |
| `synonym-argument-invalid` | 22023 | bad `field` or `mode` (a non-bitbm25 index is 0b's `not-a-bitbm25-index`, 42809) | the valid values |
| `synonym-rule-invalid` | 22023 | a rule doesn't parse; or a rule word is dropped by the analyzer | parse: the rule's index, offset and the expected form; dropped word: remove that word from the rule, or use a field whose search analyzer keeps it (DETAIL names the word and why) |
| `synonym-too-many-alternatives` | 54000 | more alternatives in a run than `max_alternatives` | the same call with `max_alternatives` set to the needed number, which DETAIL also states |
| `reindex-required` (0b's) | 55000 | analysis version or text form differs | `REINDEX INDEX CONCURRENTLY ...` |

## Left to the builder

Module layout under `src/analysis/`; how the default path stays monomorphic; crate choices within
the licence rule (the OpenCC tables' source, the Czech and Polish stemmers' port); dictionary
embedding; exact messages.

## Calls made without the user

1. **Default analysis aligned with Lead** (per-character lowercasing, NFC before stemming, grapheme
   splits, combining-mark trimming), bumping `ANALYSIS_VERSION`; free because format 7 rebuilds.
2. **Stopwords before stemming**, with NLTK lists (today's) plus stopwords-iso Czech and Polish,
   rather than ParadeDB's after-stemming order and Lucene/Snowball lists. Rows differ from ParadeDB's for
   the same option.
3. **n-gram positions are character offsets**, so phrases are substring matches for any
   `min..=max`; ParadeDB stores no usable positions unless `min = max`.
4. **Jieba search-mode sub-words share their word's position.**
5. **ICU and CJK dictionaries are cargo features**, on in release packages, off in dev builds.
6. **Synonyms are a SQL function returning TINQL**, not an operator or index option, and score as
   ordinary terms.
7. **Several analyses of one column in one index are deferred** to a field-selection form in
   piece 3; an expression column (`(body || '')`) meanwhile.
8. **Option defaults never depend on the tokenizer** (TIN's rule).
9. **CC-CEDICT (CC BY-SA 4.0) stays out of release packages** (decided by the user on
   2026-12-05): `lindera-zh` remains an opt-in cargo feature, and release packages leave it out;
   Jieba and ICU cover Chinese there. A build that enables `lindera-zh` adds CC BY-SA 4.0 data and
   must carry its attribution and share-alike notice.

## Revision 2: what changed and why

Grok round 1 (NOT ALIGNED, 8 blocking): NFC only before stemming, as Lead; `graphemes = retain`
as Lead's rule; n-gram tokenizers refuse token-dropping filters and fold before gramming, so no
gram is dropped and character-offset positions hold under both gap modes; the ParadeDB difference
list completed (length order, defaults, empty regex matches, `max_token_bytes` cap), `trim` on every
tokenizer, ParadeDB's `literal` spelled out; ICU emits only alphanumeric segments and
`chinese_compatible` uses ParadeDB's ranges; synonyms union every rule of the longest length and
keep typed words when a contributing rule lists them, dropped rule words and bad arguments have
ids, `max_alternatives` is an argument; the text form keeps today's grammar and default bytes, new
keys only when not default, percent-encoded values; `tests/contract.rs`'s analyzer tests and the
`mod synonym` line in `src/lib.rs` are owned here. Minors: `literal()` wording, `0A000` at open,
ratios all go to the user, every HINT ends with its id.
Declined: re-analysis of synonym output by the search analyzer is the intended behaviour (rules are
matched with the same analyzer), not a defect.

## Revision 3: what changed and why

Grok round 2 (NOT ALIGNED, 5 blocking): the first gram (and the first prefix and Jieba word) has
increment 1, so 0a's `field_tokens` places grams alike in both modes; byte ranges map folded
characters back to their source grapheme clusters; ParadeDB fixtures run ours with the options that
express ParadeDB's configuration, with literal values over 2692 bytes listed, and the
`source_code` example corrected; one HINT for too many synonym alternatives (raise the argument);
`0A000` everywhere for a missing tokenizer at open. Minors: no per-word rule cap; the stopword
comparison key; ISO codes in SQL and Snowball names in the text form; the empty-range convention
for split chunks kept; the substring claim needs the same search tokenizer; workloads for ICU and
all three Lindera languages; dictionary licences, with CC-CEDICT's share-alike noted as a call.

## Revision 4: what changed and why

Grok round 3 (NOT ALIGNED, 6 blocking): `trim` is refused with n-gram tokenizers; Jieba's search
mode emits in ParadeDB's order; `edge_ngram` splits words before folding them, as ParadeDB; the
combining-mark trim applies only to graphemes `retain` keeps, so ParadeDB-equivalent options drop
such segments as ParadeDB does; `literal()` turns off every stopword source, so piece 1+2's
stopword test sees custom lists too; `synonym-rule-invalid` gives a fix per cause. Minors: stopword
comparison on the NFC form, the 256-term side cap counted before analysis and the 1024-rule cap
deliberately not applied, text-form key names listed, `source_code` classes as ParadeDB's.

## Revision 5: what changed and why

Grok round 4 (NOT ALIGNED, 2 blocking): `edge_ngram` cuts prefixes from the original characters and
filters each prefix afterwards, as ParadeDB (so `İ` and the stem-then-fold order behave as there);
byte ranges are defined for every tokenizer in original bytes, through a source map when text is
rewritten (`ngram` folding, `chinese_convert`, `lindera_nfkc`), and may overlap or nest for
`ngram`, `edge_ngram` and Jieba's search mode. Minors: flags written `key=on`; stopword languages
by ISO code in SQL and by name in the text form; `without_stop()` attributed to piece 1+2; an empty
regex match resumes one character later; `literal_normalized`'s fixture options; synonym
alternatives deduplicated and sorted; OpenCC's licence named.

## Revision 6: what changed and why

Grok round 5 (NOT ALIGNED, 3 blocking): a whitespace-plus-marks word segment is trimmed and emitted
under every `graphemes` policy, as Lead, and folding it away leaves a `preserve` gap (ParadeDB's
untrimmed form is a listed difference); `ngram` folds case and accents on the whole value and
refuses `stemmer`, so nothing after gramming can drop a gram, and an `edge_ngram` prefix emptied by
the filters is not emitted and not a drop; a no-op longest synonym match falls back to the next
shorter one, as ParadeDB. Minors: `truncate` ranges, the sixth argument in the signature, which
original text survives deduplication, the bare `whitespace` text form.

## Revision 7: what changed and why

Claude stand-in review (NOT ALIGNED, 6 blocking): `expand_synonyms` is `STABLE`, `PARALLEL SAFE`
and not `STRICT`, with NULL rules for each argument; `field` names follow `pg_attribute` and
`<column> #>> '{path}'` for jsonb; a stopword in `words` is dropped instead of emitted; `literal()`
also turns `min_token_bytes` off; the ParadeDB fixture differences include stemmer versions
(`rust-stemmers` as Lead against Tantivy's `frostem`) and ASCII whitespace; `highlight::words`
merges overlapping ranges so `snippet` can't panic (this piece owns that one function). Minors:
Czech and Polish stopwords from stopwords-iso, `hinglish` by name, defaults in the table,
inapplicable options refused and inapplicable index defaults skipped, the `unicode_words()` word
rule, one SQLSTATE and an engine route for `analyzer-not-built`, a synonym workload and
`check_synonym_rule`, the Python binding left out, grams never cut by the long-token policy,
`remove_long` below 4, canonical `stopword_list`, upper-case percent hex, the ParadeDB image pinned
to 0.26, synonym restrictions on stacked and position-less fields, and "positions follow one rule"
wording.
