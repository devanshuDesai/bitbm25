# Piece 6, Task 12 in full: pg text options and SQL synonyms

> Addendum to `2026-12-04-analysis.md` (its Task 12 outline). Execute with
> superpowers:executing-plans, one sub-task at a time, test first, a commit each.

**Goal.** Every analysis option of the spec's "Options" table as a `WITH` default and a per-field
opclass parameter of `bitbm25_text_ops` / `bitbm25_text_array_ops`, with `search_<option>` per
field; the cargo features forwarded; `bitbm25.expand_synonyms` and `bitbm25.check_synonym_rule`;
the error pages; a Lead comparison under TIN's analysis options; SQL-oracle cases.

**Base.** `piece-analysis` rebased onto `found-ext-0b` `348c6ff` (no conflicts; ledgered). 0b's
`pg/src/options.rs` is final: index-level `Raw` (string offsets, `build_reloptions`), per-field
`FieldRaw` (`build_local_reloptions`), `Analysis::analyzer()` building the text form,
`field_options(index, attno)` (attno 0: the index level alone, for jsonb sub-fields),
`invalid_option` (`option-invalid`, 22023), `OptionError::{Ours(Diag), Engine(io::Error)}`.
`pg/src/diag.rs`: `Diag`, `raise_engine`, `ENGINE_IDS`, and the catalog tests
`every_error_id_has_page` / `engine_ids_mapped`.

**Spec.** `docs/superpowers/specs/2026-12-03-analysis-design.md` rev 7: "Options", "Search
analyzer", "Synonyms (query-time)", "Build features", "Errors", "Tests".

## Constraints

- Worktree `/Volumes/ExternalData/repos/bitbm25-an`, branch `piece-analysis`. Env on every cargo
  call: `CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup
  CARGO_NET_OFFLINE=true`; pgrx: `PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-an` (servers 29217/29218,
  tests 33217/33218); `pg/check.sh` run as `PGPORT=29218 ./check.sh 18`. One cargo build at a time;
  optional features one build each, never together; `memory_pressure` and `/bin/df -h /` before each.
- Files (spec "File ownership"): `pg/src/options.rs`, `pg/src/options_tests.rs`,
  `pg/src/synonyms.rs` (new, tests inside it) + its `mod` line in `pg/src/lib.rs`, `pg/Cargo.toml`
  `[features]`, `pg/t/031_lead_analysis.pl`, `pg/t/lead_analysis_queries.txt`,
  `pg/docs/errors/{analyzer-not-built,synonym-argument-invalid,synonym-rule-invalid,synonym-too-many-alternatives}.md`
  and their rows in `pg/docs/errors/README.md`, `pg/README.md` ("Index options", one new
  "Synonyms" section). Outside the list, additive only: four rows of `ENGINE_IDS` and the scanner
  of `engine_ids_mapped` in `pg/src/diag.rs`/`diag_tests.rs`; one re-export line in `src/lib.rs`.
  open-search-bench (worktree `/Volumes/ExternalData/repos/open-search-bench-an`, branch `an-bench`
  from `found-gate-0b`): new files only; `leaf_rows`, `random_stmt`, `compare` untouched.
- Every refusal: an id with a docs page, a SQLSTATE, a HINT ending `See bitbm25 error <id>.`
- Commits end `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Rulings made here

1. **Every analysis option is a string reloption with no default, at both levels.** The 22
   options of the spec's table (`tokenizer` ... `trim`), and `search_<option>` for each, at both
   levels too (the spec's table lists `search_<option>` among them; jsonb sub-fields take the
   `WITH` search options). Unset means "inherit", exactly, at every level; `''` is an explicit
   "none" for the options whose default is none (`stemmer`, `stopwords`, `stopword_list`,
   `chinese_convert`), so a field clears a `WITH` default as 0b's `stemmer = ''` did; booleans accept Postgres's spellings
   (`parse_bool`, and a bare `(trim)`, which `transformRelOptions` writes as `trim=true`); integers
   parse as `i32`. This replaces 0b's typed or defaulted registrations of `tokenizer`,
   `case_folding`, `accent_folding`, `stemmer`, `graphemes`, `long_tokens` and `max_token_bytes`
   (index level: defaults `unicode`, `fold`, `fold`, none, `emoji`, `split`, 256; per field:
   `max_token_bytes` int with -1 for unset). Values are checked by kind with the option's own name   (`search_trim`, not `trim`; sets and booleans case-insensitive, booleans with Postgres's
   `parse_bool` spellings and prefixes, as Postgres's enum and bool reloptions) where Postgres
   parses them: a validator on the `WITH` options
   (`amoptions(validate)`, which also resolves the `WITH` analyzers) and one registered with
   `register_reloptions_validator` on a field's opclass options (so `CREATE INDEX CONCURRENTLY`
   refuses a typo in its first phase, before an INVALID index exists); what needs both levels
   (`takes`, needs) is checked when `field_options` resolves the field at build. Option text that   isn't UTF-8 is a bad value. The options of one clause are capped at 1536 bytes as Postgres stores them (a
   text[] of `name=value`; built as 4096 encoded bytes, lowered after a crash, see the ledger)
   (`option-invalid`): Postgres keeps opclass options in `pg_attribute.attoptions` and `WITH`
   options in `pg_class.reloptions`, rows without TOAST, so the engine's 64 KiB list could only
   fail inside Postgres. Messages quote at most 100 characters of a value. An empty `regex_pattern` is refused (it would
   index nothing). Cost if wrong: `max_token_bytes = 3` now says
   `invalid value for index option "max_token_bytes": "3"` (ours, 22023, with an id) instead of
   Postgres's `value 3 out of bounds`; 0b's `token_bytes_range` test changes with it.
2. **Levels and scopes.** An option is written at one of four levels: 1 `WITH`, 2 `WITH`'s
   `search_` option, 3 the field's opclass parameter, 4 the field's `search_` parameter; each
   level is a (scope, side) pair, scope `WITH` < field and side index < search. The index analyzer
   takes levels 1 and 3, the search analyzer 1 to 4; the highest set level wins, so a field's own
   setting beats a `WITH` one on either side (a field's `tokenizer = 'jieba'` isn't overridden for
   its queries by `WITH (search_tokenizer = 'whitespace')`). Let *T* be the resolved tokenizer at
   level *L(T)* (0 for the built-in `unicode`, below everything). An option at level *l* that *T*
   doesn't take (`takes`, ruling 3) is **refused when l is at least L(T) in both scope and side**
   (written as narrowly as the tokenizer: `(tokenizer = 'whitespace', graphemes = 'retain')`, both
   in one `WITH`, a field's `graphemes` under a `WITH` `whitespace`, `search_ngram_prefix_only`
   on a `unicode` field) and **skipped otherwise** (a default from a wider scope, or an index-side
   option inherited by a search tokenizer: the spec's `WITH (stopwords = 'en')` on an
   `edge_ngram` field, `WITH (search_graphemes = 'retain')` on a `whitespace` field, and
   `ngram_min` under `search_tokenizer = 'unicode'` in either scope). The `WITH` options alone
   must make a valid analyzer and search analyzer (they are the jsonb sub-fields'): `WITH
   (ngram_min = 2, ngram_max = 3)` without an n-gram `WITH` tokenizer is refused rather than kept
   as a default no field may take. A field has a search analyzer when a level 2 or 4 option is
   set and it differs from the index analyzer. `''` ("none") is taken by every tokenizer. Cost if
   wrong: an all-`WITH` contradiction errors where "only a default" could skip, n-gram options
   are written per n-gram field, and a `WITH` search default yields to a field's own setting.
3. **`takes(tokenizer, option)`** is a table in `options.rs`: `regex_pattern` regex;
   `ngram_min`/`ngram_max` ngram, edge_ngram; `ngram_prefix_only` ngram; `token_chars` edge_ngram;
   `jieba_search_mode` jieba; `chinese_convert` jieba, chinese_compatible; `lindera_nfkc`,
   `lindera_keep_whitespace` lindera_*; `lindera_reading_form` lindera_ja, lindera_ko; `graphemes`
   unicode; `stopwords`, `stopword_list`, `min_token_bytes`, `alpha_num_only`, `trim` all but the
   n-gram tokenizers; `stemmer` all but ngram; the rest all. The unit test
   `takes_matches_the_engine` pins it to the engine's parser for every tokenizer the build has
   (`Ok`, or `analyzer-not-built` for a feature this build lacks, iff `takes`; sample values are
   active ones, never a default the engine ignores).
4. **No key injection.** A value written into the text form unencoded is first checked against a
   closed set or parsed as an integer (a crafted `token_chars = 'letter trim=on'` can't add a
   key); integers are written from the parsed value; `regex_pattern` and `stopword_list` are
   percent-encoded with the engine's own encoder: `pct_encode` becomes `pub` in
   `src/analysis/form.rs` and `src/lib.rs` re-exports it as `encode_analyzer_value`.
5. **Language codes** live in `options.rs` as the 35 ISO codes of the engine's table (`hinglish`
   by name), 20 of them with stemmers; names come from `bitbm25::analysis_language`. The unit test
   `languages_match_the_engine` checks each code maps, each stemmer code parses as `stem=`, every
   code parses as `stop=`, and no other code of the engine's table is missing.
6. **pg pre-checks** before the engine parse, for messages in SQL terms: value kinds, `takes`,
   `regex` needs `regex_pattern`, n-grams need `ngram_min` and `ngram_max`, `ngram_min <=
   ngram_max`, `stemmer` needs `case_folding = 'fold'` (0b's message kept). What the engine still
   refuses (a regex that doesn't compile or is over 4096 bytes, a `stopword_list` empty, over
   10,000 words or 64 KiB) comes back as `analyzer-config-invalid` naming its key, mapped to the
   SQL option and level; `analyzer-not-built` goes through `raise_engine` (0A000).
7. **`expand_synonyms` reads the index's stored descriptor** (`read_descriptor` +
   `engine_schema_of`), the analyzers its scans parse queries with, not the catalog's options.
8. **NULLs.** Not STRICT (`field` may be NULL). A NULL `index`, `words`, `mode` or
   `max_alternatives` returns NULL, as a STRICT function would (Postgres's convention; the spec
   fixes `words` only); NULL `rules` or a NULL element mean no rule.
9. **A non-bitbm25 `index`** raises 0b's `not-a-bitbm25-index` (42809), as `verify` and
   `cache_bytes` do (`am::open_bitbm25_index`), not `synonym-argument-invalid` as the spec's list
   says (a spec amendment, ledgered and reported). Cost if wrong: one SQLSTATE differs from the
   spec's table.
10. **`check_synonym_rule`** is `IMMUTABLE PARALLEL SAFE STRICT`; it returns true or raises
    `synonym-rule-invalid` with the offset, so a `CHECK` constraint's error says why (ParadeDB's
    rules table rejects a bad rule at `INSERT` "and the error tells you which rule and why").
11. **Field names** are the index's attribute names (`body`, `expr`, `expr1`, ...) and, per
    discovered jsonb path, `<attribute> #>> '{k1,k2}'` with each key quoted as a Postgres array
    element when needed (empty, `NULL`, whitespace or any of `{}",\`; `"` and `\` escaped by `\`)
    and the literal's `'` doubled. Matched exactly; DETAIL lists every valid name. Discovery adds
    every object key path, intermediate objects included (`row.rs` `json_paths`), so `{"a":    {"b": 1}}` gives `meta #>> '{a}'` and `meta #>> '{a,b}'`. jsonb keys are data, so on an index
    with a jsonb column the caller needs `SELECT` on the table or on each jsonb column (an
    expression column: the table), as Postgres's `pg_stats` takes column grants; else Postgres's
    own `permission denied for table`, 42501. An index with no text field (keyword or typed
    columns only, or jsonb before any path) is `synonym-argument-invalid` ("has no text field").
12. **Synonym output and today's TINQL.** `expand_synonyms` quotes every alternative (spec), and
    0b's TINQL refuses `"` (`tinql-unsupported-construct`, "phrases are not supported yet") until
    piece 1+2 merges (merge order already ruled: piece 1+2 first). The SQL function, its errors and
    its output are tested here; searching with its output is pinned as that refusal
    (`synonyms_search_waits_for_phrases`) and flips at the merge.
13. **031 needs Lead.** Like 030 it runs only with `LEAD_PORT` (no Docker here); phrase and
    wildcard lines are `refused` until piece 1+2.
14. **SQL oracle cases** are a new module `bench/sql_oracle_analysis.py` with
    `tests/test_sql_oracle_analysis.py`, self-contained (its own whitespace analysis, stopword
    vocabulary and synonym expander), run against the pgrx pg18 server on 29218 (database
    `sqloracle`), as 0b's Task 18 ran.
15. **No per-scan analysis.** `IndexOptions` loses `analyzer`: `from_relation` (every view open
    and estimate) decodes numbers and strings only, and the `WITH` analyzers are resolved where
    options are validated (`amoptions(validate)`) and at build (`field_options`). `testing.rs`
    reads `field_options(rel, 0).analyzer` where it read `from_relation(rel).analyzer`. The    default path gets cheaper than 0b's (which parsed the analyzer per scan). `options_tests`'s
    `opts` keeps returning `IndexOptions`; tests that read an analyzer use a helper
    `analyzer(with) = field_options(&rel, 1)` (0b's `defaults`, `tin_whitespace_maps_to_folding`,
    `switches_override`, `stemmer_codes`, `tin_defaults_accepted` move to it).
16. **`mode => 'any'` with no run** (empty or all-stopword `words`) returns `''`, as `'all'`
    does, not `[]`, which TINQL refuses (`tin.rs` "empty [ ]"): a one-line fix in
    `src/synonym.rs` with its engine test.
17. **Outside the owned files** (ledgered): `pg/src/testing.rs` (ruling 15),
    `pg/docs/errors/option-invalid.md`, `diag_tests`'s `fields()`/`mod tests` made `pub(crate)`,
    `raise_engine`'s HINT for `analyzer-not-built` built from its `feature` value (the spec wants
    the HINT itself to name it), and a CIC check in `t/031` (pgrx tests run in a transaction).

---

### Task 12.1: Analysis options, both levels, `search_<option>`, resolution

**Files:** Modify `pg/src/options.rs`, `pg/src/options_tests.rs`, `pg/src/testing.rs` (three
reads of the index analyzer, ruling 15), `pg/Cargo.toml` (the six features of 12.2),
`src/lib.rs` (one line), `src/analysis/form.rs` (`pct_encode` `pub`), `pg/src/diag.rs` (four
`ENGINE_IDS` rows: `analyzer-not-built` 0A000, `synonym-rule-invalid` 22023,
`synonym-argument-invalid` 22023, `synonym-too-many-alternatives` 54000), `pg/src/diag_tests.rs`
(`engine_ids_mapped`'s scanner; `mod tests` and `fields()` `pub(crate)`),
`pg/docs/errors/option-invalid.md` (causes and example); create the four pages
`pg/docs/errors/{analyzer-not-built,synonym-rule-invalid,synonym-argument-invalid,synonym-too-many-alternatives}.md`
and their rows in `pg/docs/errors/README.md` (the scanner finds the synonym ids now).

**Interfaces (options.rs):**

```rust
/// The analysis options (spec "Options"): SQL name, text-form key, kind of value.
struct Opt { name: &'static CStr, search: &'static CStr, key: &'static str, kind: Kind }
enum Kind { Set(&'static [&'static str]), List(&'static [&'static str]), Int(i32, i32), Bool, Encoded }
const ANALYSIS: [Opt; 22]; // tokenizer, regex_pattern, ngram_min, ngram_max, ngram_prefix_only,
// token_chars, jieba_search_mode, chinese_convert, lindera_nfkc, lindera_reading_form,
// lindera_keep_whitespace, case_folding, accent_folding, stemmer, stopwords, stopword_list,
// min_token_bytes, max_token_bytes, long_tokens, graphemes, alpha_num_only, trim
const TOKENIZERS: [&str; 14];            // unicode ... lindera_ko (spec table)
const LANGUAGES: [&str; 35]; const STEMMERS: [&str; 20];
fn takes(tokenizer: &str, option: &str) -> bool;
/// One analyzer's options in effect: each value and the level that set it (ruling 2: 1 WITH,
/// 2 WITH search_, 3 field, 4 field search_).
#[derive(Clone, Copy)] struct Picked<'a>([Option<(&'a str, u8)>; 22]);
fn overlay<'a>(p: Picked<'a>, level: u8, values: [Option<&'a str>; 22]) -> Picked<'a>;
/// Where options are written, for HINTs: `CREATE INDEX ... WITH (...)` or `<attribute> <opclass> (...)`.
struct Clause { column: Option<(String, &'static str)> }
fn resolve<'a>(p: Picked<'a>, at: &Clause) -> Result<(Picked<'a>, Analyzer), OptionError>;
```

`Raw` keeps its numbers, `engine_tuning`, `position_gaps`, `order_field`, `positions`,
`retired`, `refused`, and replaces its analysis fields by `analysis: [i32; 22]`, `search: [i32;
22]`; `FieldRaw` keeps `k1`, `b`, `positions`, `position_gaps` and has the same two arrays.
`register`/`amoptions`/`text_field_options` loop over `ANALYSIS`; `amoptions(validate)` checks
value kinds and resolves the `WITH` analyzer and search analyzer; `text_field_options` registers
`check_field` with `register_reloptions_validator` (value kinds of the field's 44 values).
`FieldOptions`, `field_options`, `from_relation`, `flush_bytes`, `is_retired` keep their
signatures; `IndexOptions` loses `analyzer` (ruling 15). An option string that isn't UTF-8 reads
as a bad value (not 0b's `""`). 0b's
`Analysis` struct, `check_tokenizer`, `check_folding_*`, `check_stemmer`, `check_graphemes`,
`check_long_tokens`, `refuse_stopwords` go.

`resolve` in order: value kinds (each `Some` value parsed by its `Kind`; a `List` is split on `,`,
items trimmed, none empty; `''` is "none" where ruling 1 allows it; `Encoded` values non-empty
(`regex_pattern`) and at most 4096 bytes); `takes` (rule 2); needs (`regex` → `regex_pattern`; `ngram`,
`edge_ngram` → both bounds); `ngram_min <= ngram_max`; stemmer with `case_folding = 'preserve'`;
then the text form `<tokenizer>` (`unicode` → `standard`) and `key=value` per set option
(`case`, `accents`, `maxtoken` always: `fold`, `fold`, `256` by default; `stemmer` and
`stopwords` codes → names; booleans `on`/`off`; `ngram=<min>,<max>`; encoded values through
`encode_analyzer_value`), parsed by the engine; an engine `analyzer-config-invalid` naming a key
maps back to the option that wrote it (`OptionError::Ours`), anything else is
`OptionError::Engine`.

**Messages** (`<shown>` is the option's name, `search_`-prefixed at levels 2 and 4; `<clause>` is
`CREATE INDEX ... WITH (<pairs>)` at levels 1 and 2, `<attribute> <opclass> (<pairs>)` at 3 and
4, except for bad values raised by the field validator, which knows no column: `<column>
bitbm25_text_ops (<pairs>)`; values in a clause have `'` doubled):

| Case | Message | DETAIL | HINT (before ` See bitbm25 error option-invalid.`) |
|---|---|---|---|
| bad value | `invalid value for index option "<shown>": "<v>"` | `The valid values are <list>.` / `integers from <lo> to <hi>` / `true and false` | `Use a valid value: <clause with <shown> = '<value>'>.` |
| not taken | `index option "<shown>" doesn't apply to tokenizer "<T>"` | `<shown> applies to tokenizer <takers>.` | `Drop <shown>, or name a tokenizer that takes it: <clause with <tokenizer> = '<first taker>', <shown> = '<v>'>.` |
| needs | `tokenizer "<T>" needs index option "<x>"` (`needs index options "<min>" and "<max>"`) | — | `Give it: <clause with <tokenizer> = '<T>', <x> = '<value>'>.` |
| bounds | `invalid value for index option "<shown max>": "<v>"` | `The valid values are integers from <min> (<shown min>) to 255.` | as bad value |
| stemmer | `stemmer needs case_folding = 'fold'` (0b's) | 0b's | 0b's |
| engine | `invalid value for index option "<shown>": "<v>"` | the engine's message | `Use a value the detail allows: <clause>.` |
| not built | the engine's: `the jieba tokenizer is not in this build: build with the cargo feature jieba, or use a package that has it` (0A000) | `tokenizer = jieba, feature = jieba` | `Install a pg_bitbm25 built with the cargo feature jieba (release packages have every feature but lindera-zh), or choose another tokenizer.  See bitbm25 error analyzer-not-built.` |

- [ ] **Step 1: Write the failing tests** (`options_tests.rs`, pgrx; existing tests kept unless named):
  - `every_option_reaches_the_text_form`: `opts(with).analyzer.to_string()` for each row:
    `WITH (tokenizer = 'simple')` → `simple case=fold accents=fold maxtoken=256`; `'literal'`,
    `'source_code'`, `'chinese_compatible'` likewise; `WITH (tokenizer = 'regex', regex_pattern =
    '\w+')` → `regex regex=%5Cw%2B case=fold accents=fold maxtoken=256`; `WITH (tokenizer =
    'ngram', ngram_min = 2, ngram_max = 3, ngram_prefix_only = true)` → `ngram ngram=2,3
    prefix_only=on case=fold accents=fold maxtoken=256`; `WITH (tokenizer = 'edge_ngram', ngram_min
    = 2, ngram_max = 10, token_chars = 'symbol, letter,digit')` → `edge_ngram ngram=2,10
    token_chars=letter,digit,symbol case=fold accents=fold maxtoken=256`; `WITH (accent_folding =
    'ascii', stemmer = 'cs', stopwords = 'en, cs', stopword_list = 'Foo, bar  baz', min_token_bytes
    = 2, max_token_bytes = 100, long_tokens = 'truncate', graphemes = 'retain', alpha_num_only =
    'on', trim)` → `standard case=fold accents=ascii stem=czech stop=czech,english
    stoplist=bar%20baz%20foo mintoken=2 maxtoken=100 long=truncate graphemes=retain alnum_only=on
    trim=on`; `WITH (stemmer = 'pl', long_tokens = 'discard', graphemes = 'discard')` →
    `standard case=fold accents=fold stem=polish maxtoken=256 long=discard graphemes=discard`;
    `WITH (stopwords = 'hinglish')` → `... stop=hinglish ...`; `WITH (stemmer = 'en')` with a
    field `(case_folding = 'preserve', stemmer = '')` → `standard case=preserve accents=fold
    maxtoken=256` (`''` clears the default).
  - `per_field_and_search_options`: `title bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min =
    2, ngram_max = 10, search_tokenizer = 'unicode'), body bitbm25_text_ops (search_stopwords =
    'en', search_max_token_bytes = 64)`: title analyzer `edge_ngram ngram=2,10 case=fold
    accents=fold maxtoken=256`, search `standard case=fold accents=fold maxtoken=256`; body
    analyzer `standard case=fold accents=fold maxtoken=256`, search `standard case=fold
    accents=fold stop=english maxtoken=64`; on its own index, `WITH (search_tokenizer = 'whitespace')`
    gives a plain field and `field_options(index, 0)` (jsonb) the search analyzer `whitespace
    case=fold accents=fold maxtoken=256`, a field's own `search_tokenizer` wins over it, and a
    field's own `tokenizer = 'simple'` wins over it too (search analyzer: none, ruling 2).
  - `scopes_skip_and_refuse` (ruling 2's cases): `(title bitbm25_text_ops (tokenizer =
    'whitespace'), body) WITH (search_graphemes = 'retain')`: title has no search analyzer, body's
    is `standard ... graphemes=retain`; `WITH (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max =
    10, search_tokenizer = 'unicode')`: `field_options(index, 0)` search analyzer `standard
    case=fold accents=fold maxtoken=256`.
  - `index_defaults_skipped_where_not_taken`: `(a bitbm25_text_ops (tokenizer = 'edge_ngram',
    ngram_min = 2, ngram_max = 4), b) WITH (stopwords = 'en', graphemes = 'retain', stemmer =
    'en')`: a → `edge_ngram ngram=2,4 case=fold accents=fold stem=english maxtoken=256` (edge
    n-grams take a stemmer); b → `standard case=fold accents=fold stem=english stop=english
    maxtoken=256 graphemes=retain`.
  - `json_fields_take_index_level`: `field_options(index, 0)` of `(meta) WITH (tokenizer =
    'simple', stopwords = 'en')` → `simple case=fold accents=fold stop=english maxtoken=256`.
  - Refusals, `#[pg_test(error = ...)]` (one each): `field_option_not_taken` (`(tokenizer =
    'whitespace', graphemes = 'retain')` → `index option "graphemes" doesn't apply to tokenizer
    "whitespace"`); `field_option_under_index_tokenizer` (`WITH (tokenizer = 'whitespace')` and
    `(graphemes = 'retain')`: the same); `with_contradiction` (`WITH (tokenizer = 'edge_ngram',
    ngram_min = 2, ngram_max = 3, stopwords = 'en')` → `index option "stopwords" doesn't apply to
    tokenizer "edge_ngram"`); `reading_form_not_for_zh` (`WITH (tokenizer = 'lindera_zh',
    lindera_reading_form = true)` → `index option "lindera_reading_form" doesn't apply to tokenizer
    "lindera_zh"`, any build); `search_option_not_taken` (`(search_ngram_prefix_only = true)` →
    `index option "search_ngram_prefix_only" doesn't apply to tokenizer "unicode"`);
    `regex_needs_pattern` (`WITH (tokenizer = 'regex')` → `tokenizer "regex" needs index option
    "regex_pattern"`); `search_regex_needs_pattern` (`(search_tokenizer = 'regex')` → `tokenizer
    "regex" needs index option "search_regex_pattern"`); `ngram_needs_bounds` (`WITH (tokenizer =
    'ngram', ngram_min = 2)` → `tokenizer "ngram" needs index options "ngram_min" and
    "ngram_max"`); `ngram_bounds_order` (`tokenizer = 'ngram', ngram_min = 4, ngram_max = 3` → `invalid value
    for index option "ngram_max": "3"`); `bad_regex` (`tokenizer = 'regex', regex_pattern = '('` → `invalid value for index option
    "regex_pattern": "("`); `empty_regex` (`tokenizer = 'regex', regex_pattern = ''` → `invalid value for index option
    "regex_pattern": ""`); `long_stopword_list` (4097 bytes → `invalid value for index option
    "stopword_list"` ...); `empty_stopword_list` (`stopword_list = ' , '` → `invalid value for
    index option "stopword_list": " , "`, the engine's "expected 1 to 10000 words");    `long_clause` (a 3000-byte `stopword_list` with a 2000-byte `search_stopword_list` → the
    clause cap's message).
  - `bad_values` (one `#[pg_test(error)]` per row; message `invalid value for index option
    "<o>": "<v>"`): tokenizer `nope`; accent_folding `x`; stopwords `en,xx`; stopwords `en,`;
    token_chars `letter,nope`; chinese_convert `x`; long_tokens `x`; graphemes `x`; ngram_min `0`;
    ngram_max `256`; min_token_bytes `2693`; max_token_bytes `3`; trim `maybe`; search_trim
    `maybe` (per field); stemmer `sq` (a language without a stemmer).
  - `option_errors_have_fields` (`fields()` of `diag_tests`): for
    `(tokenizer = 'whitespace', graphemes = 'retain')` on column `body`: SQLSTATE 22023, DETAIL
    `graphemes applies to tokenizer unicode.`, HINT `Drop graphemes, or name a tokenizer that
    takes it: body bitbm25_text_ops (tokenizer = 'unicode', graphemes = 'retain').  See bitbm25
    error option-invalid.`; for `WITH (tokenizer = 'regex')`: HINT `Give it: CREATE INDEX ... WITH
    (tokenizer = 'regex', regex_pattern = '<value>').  See bitbm25 error option-invalid.`; on a
    `text[]` column the clause names `bitbm25_text_array_ops`.  - `not_built_at_open`: a `Descriptor` whose field analyzer is `jieba case=fold accents=fold
    maxtoken=256`, built in a no-jieba build, raises 0A000 `analyzer-not-built` from
    `engine_schema()` (the open path), not `index-corrupted`.
  - `bool_and_case_spellings`: `trim = 'TR'`, `alpha_num_only = 'Of'`, `tokenizer = 'Whitespace'`
    are accepted as Postgres's own reloptions accept them.
  - `not_built_names_the_feature` (`#[cfg(not(feature = "jieba"))]`; and per absent feature
    `icu`, `lindera-ja` (`tokenizer = 'lindera_ja'`), and `chinese-convert` (`chinese_convert =
    't2s'` with `chinese_compatible`)): SQLSTATE 0A000,    DETAIL `tokenizer = jieba, feature = jieba`, HINT naming `jieba` and ending `See bitbm25 error
    analyzer-not-built.`
  - `analysis_takes_effect` (end to end, one table each): `WITH (stopwords = 'en')` rows `the
    cat`, `a dog`: `==> 'the'` 0 rows, `==> 'cat'` 1; `WITH (stopword_list = 'cat')`: `==>
    'cat'` 0, `==> 'the'` 1; `WITH (min_token_bytes = 4)`: `==> 'cat'` 0; autocomplete `(title
    bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer =
    'unicode'))` rows `database systems`, `data`: `==> 'datab'` 1 row, `==> 'da'` 2.
  - Changed 0b tests (each a deliberate behaviour change, ledgered): `token_bytes_range` →
    `invalid value for index option "max_token_bytes": "3"`; `refuse_graphemes` and
    `refuse_long_tokens` → accepted (`graphemes = 'retain'`, `long_tokens = 'truncate'` reach the
    text form); `refuse_tokenizer` → value `nope`; `stopwords_refused` (`'english'`) keeps its
    message (not an ISO code).
  - Plain `#[test]`s in a `#[cfg(test)] mod unit` of `options_tests.rs` (as `diag_tests` has; no
    backend: `resolve` only builds values): `takes_matches_the_engine` (every tokenizer of this
    build × every option with an active sample value (never a default the engine ignores:
    `alpha_num_only = true`, `min_token_bytes = 2`): `resolve` at level 2 of `{tokenizer, what it
    needs, option}` is `Ok` or `analyzer-not-built` iff `takes`, and where `takes` is false the
    engine also refuses the key: the text form with it appended fails to parse),
    `languages_match_the_engine`,
    `no_key_injection` (`token_chars = 'letter trim=on'`, `case_folding = 'fold stem=english'`,
    `stopwords = 'en stem=english'`: bad values).
  - The error-field helper `fields()` of `diag_tests` (and its `mod tests`) becomes `pub(crate)`
    and is reused.
- [ ] **Step 2: Run** `cargo pgrx test pg18 options` — the new tests fail (unknown options).
- [ ] **Step 3: Implement** as above; `pg/Cargo.toml` declares the six features now (Task 12.2's
  list; the `cfg(feature)` tests need them); `src/lib.rs` gains the re-export; `ENGINE_IDS` gains
  `("analyzer-not-built", "analyzer-not-built", ERRCODE_FEATURE_NOT_SUPPORTED, "Install a
  pg_bitbm25 built with the cargo feature the detail names, or choose another tokenizer.")`;
  `engine_ids_mapped` scans `src/` recursively and also takes `Refused { id: "<id>"` and
  `error(<ws>"<id>"` literals (so `analyzer-config-invalid`, `analyzer-not-built` and the three
  synonym ids are found), and asserts `("analyzer-not-built", "analyzer-not-built", 0A000)`.
- [ ] **Step 4: Run** `cargo pgrx test pg18` (all) — pass; `cargo pgrx test pg17 options` — pass.
- [ ] **Step 5: Commit** `pg: every analysis option as a WITH default and a per-field parameter, with search_<option>`.

### Task 12.2: Cargo features

**Files:** `pg/Cargo.toml` (declared in 12.1: `icu = ["bitbm25/icu"]`, `jieba = ["bitbm25/jieba"]`,
`chinese-convert = ["bitbm25/chinese-convert"]`, `lindera-zh = ["bitbm25/lindera-zh"]`,
`lindera-ja = ["bitbm25/lindera-ja"]`, `lindera-ko = ["bitbm25/lindera-ko"]`),
`pg/src/options_tests.rs` (feature tests), `pg/README.md` (the features and the release set:
default + `icu`, `jieba`, `chinese-convert`, `lindera-ja`, `lindera-ko`; `lindera-zh` opt-in,
CC BY-SA 4.0).

- [ ] **Step 1: Tests** (`#[cfg(feature = ...)]` pgrx tests, each: an index with the tokenizer,
  rows, one term query): `icu_field` (`tokenizer = 'icu', accent_folding = 'preserve'`, row
  `ภาษาไทย, hello!`, `==> 'ไทย'` 1 row); `jieba_field` (`tokenizer = 'jieba', jieba_search_mode =
  false`, row `南京市长江大桥`, `==> '长江大桥'` 1 row; analyzer text `jieba search_mode=off
  case=fold accents=fold maxtoken=256`); `convert_field` (`tokenizer = 'chinese_compatible',
  chinese_convert = 't2s'`, row `漢字`, `==> '汉'` 1 row); `lindera_ja_field` (`tokenizer =
  'lindera_ja', accent_folding = 'preserve'`, row `東京都に住む`, `==> '東京'` 1 row; and
  `(tokenizer = 'lindera_ja', lindera_nfkc = true, lindera_reading_form = true,
  lindera_keep_whitespace = true, accent_folding = 'preserve')` resolves to `lindera_ja nfkc=on
  reading_form=on keep_whitespace=on case=fold accents=preserve maxtoken=256`);
  `lindera_ko_field` (`tokenizer = 'lindera_ko'`, row `한국어 형태소 분석기`: the index builds and
  its analyzer text form is `lindera_ko case=fold accents=fold maxtoken=256`; `lindera_reading_form
  = true` reaches `reading_form=on`).
- [ ] **Step 2: Run** each, one build at a time: `cargo pgrx test pg18 --features icu icu_field`,
  then `jieba`, `chinese-convert`, `lindera-ja`, `lindera-ko` (Lindera builds with
  `LINDERA_BUILD_DICTIONARY_CACHE_DIR` pointing at a cache seeded from the engine's
  `target/debug/build/lindera-*/out` dictionaries, so nothing is downloaded; if a build would
  download, stop and ask). `lindera-zh`: `cargo check --features "pg18 lindera-zh"` only.
- [ ] **Step 3: Commit** `pg: forward the analysis cargo features`.

### Task 12.3: SQL synonyms

**Files:** Create `pg/src/synonyms.rs` (functions and their `#[pg_schema] mod tests`), modify
`pg/src/lib.rs` (`mod synonyms;`); the three synonym ids' `ENGINE_IDS` rows and pages came with
12.1; their Examples are refreshed from this task's runs.

**Interfaces:**

```rust
#[pg_schema] mod bitbm25 {
    /// TINQL for `words` with `rules` applied on the field's search analyzer.
    #[pg_extern(stable, parallel_safe)]
    fn expand_synonyms(index: Option<PgRelation>, field: Option<&str>, words: Option<&str>,
        rules: Option<pgrx::Array<&str>>, mode: default!(Option<&str>, "'all'"),
        max_alternatives: default!(Option<i32>, 32)) -> Option<String>;
    /// Whether `rule` parses (true), else `synonym-rule-invalid`.
    #[pg_extern(immutable, parallel_safe, strict)]
    fn check_synonym_rule(rule: &str) -> bool;
}
/// The engine field each name stands for, in schema order (rule 11).
fn field_names(index: &PgRelation, d: &Descriptor) -> Vec<String>;
```

SQL: `bitbm25.expand_synonyms(index regclass, field text, words text, rules text[], mode text
DEFAULT 'all', max_alternatives integer DEFAULT 32) RETURNS text STABLE PARALLEL SAFE` (not
STRICT); `bitbm25.check_synonym_rule(rule text) RETURNS boolean IMMUTABLE STRICT PARALLEL SAFE`.

Errors (`synonyms.rs` builds each `Diag` from the engine's `Refused` values; the `ENGINE_IDS`
rows carry the same ids, SQLSTATEs and a static HINT for any other path):

| Id | SQLSTATE | When | HINT |
|---|---|---|---|
| `synonym-argument-invalid` | 22023 | unknown `field` (DETAIL: `The index's fields are title, body.`); NULL `field` on a multi-field index; `mode` not `all`/`any`; `max_alternatives` outside 1..=4096; a stacking search analyzer; a multi-word alternative without positions | per cause: `Name one of the fields the detail lists: bitbm25.expand_synonyms('<index>', '<first name>', ...)`; `Pass mode => 'all' or mode => 'any'.`; `Pass max_alternatives from 1 to 4096.`; `Recreate the index with a search analyzer that doesn't stack: search_tokenizer = 'unicode' for an n-gram field, search_jieba_search_mode = false for Jieba; or use another field.`; no text field: `Pass an index with a text field.`; `Index the field with positions (WITH (positions = true), or the field's opclass parameter positions = true) and rebuild the index.` |
| `synonym-rule-invalid` | 22023 | a rule doesn't parse (DETAIL `rule = <i>, offset = <b>`); a rule word the analyzer drops (DETAIL `rule = <i>, word = <w>`) | parse: `Fix rule <i> at byte <b>: write a, b, c or x, y => p, q r, with \, for a comma in a term.`; word (a dropped word, or a left side over 256 words): `Rule <i> can't use "<w>", as the message says: change that term, or use a field whose search analyzer keeps its words.` |
| `synonym-too-many-alternatives` | 54000 | a run has more alternatives than `max_alternatives` (DETAIL `run = <text>, needed = <n>, max_alternatives = <m>`) | `Call it again with max_alternatives => <n>: bitbm25.expand_synonyms('<index>', <field>, ..., max_alternatives => <n>).`; for `needed = more than 4096`: `No max_alternatives takes more than 4096 alternatives: split the rules.` |

- [ ] **Step 1: Write the failing tests** (`synonyms.rs` `mod tests`; table `d (id int, body
  text)` with an index `d_idx ON d USING bitbm25 (body bitbm25_text_ops (positions = true))`
  unless stated):
  - (`d` is `d (id int PRIMARY KEY, body text)`.)
  - `expand_spec_example`: `SELECT bitbm25.expand_synonyms('d_idx', 'body', 'sofa bed',
    ARRAY['sofa, couch, settee chair'])` = `["couch" "settee chair" "sofa"] "bed"`.
  - `expand_mode_any`: `mode => 'any'`, rules `ARRAY['sofa, couch']` → `[["couch" "sofa"] "bed"]`.
  - `expand_search_analyzer`: index `(body bitbm25_text_ops (stemmer = 'en', positions = true))`,
    words `couch`, rules `couches, sofas` → `["couch" "sofas"]` (the typed text kept for the
    shared stem).
  - `expand_rule_forms` (spec "Tests": each rule form, escapes, longest match): directed
    `ARRAY['sofa bed => futon', 'sofa, couch']` on `sofa bed` → `["futon"]` (the longest left side
    wins; the typed words drop); no-op fallback `ARRAY['sofa bed => sofa bed', 'sofa, couch']` →
    `["couch" "sofa"] "bed"`; escape `ARRAY['a\,b, c']` on `c` → `["a,b" "c"]` (`a,b` is one
    term, two words: a phrase on this positions field); one element `E'# a comment\n\nsofa, couch'` on `sofa` → `["couch" "sofa"]`;
    output escaping: words `a_b` with no rule → `"a\_b"`; an autocomplete index (`tokenizer =
    'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode'`) expands `sofa`
    with `sofa, couch` to `["couch" "sofa"]` (the search analyzer is the one used).
  - `expand_nulls`: words NULL → NULL; index NULL, mode NULL, max_alternatives NULL → NULL;
    rules NULL → `"sofa" "bed"`; `ARRAY[NULL, 'sofa, couch']` → `["couch" "sofa"] "bed"`; field
    NULL on the one-field index works.
  - `expand_field_names`: `e (id int, title text, body text, meta jsonb)` with index `(title,
    body, meta)` and a row `meta = '{"a": {"b": "x"}, "c d": "y"}'`: an unknown field raises
    22023 with the DETAIL below;
    `'meta #>> ''{a,b}'''` works; NULL field raises `synonym-argument-invalid`; an expression
    index `((body || ''))` takes `'expr'`. (DETAIL in schema order with intermediate paths: `The
    index's fields are title, body, meta #>> '{a}', meta #>> '{a,b}', meta #>> '{"c d"}'.`)  - `expand_needs_select`: a role without `SELECT` on `e` gets 42501 `permission denied for
    table e`; with `GRANT SELECT (meta) ON e` it works.
  - `expand_no_text_field`: an index on `(n int4)` only → `synonym-argument-invalid`.
  - `expand_any_empty`: `mode => 'any'` with words `the` on a `stopwords = 'en'` field, and with
    words `''`, returns `''` (ruling 16); `'all'` likewise.
  - Errors, `#[pg_test(error = ...)]`: `expand_mode_invalid` (`mode => 'some'` → `mode is "some";
    it must be all or any`); `expand_not_bitbm25` (a btree index → `"d_pkey" is not a bitbm25
    index`); `expand_stacked` (an `edge_ngram` field without `search_tokenizer` → the engine's
    stacking message); `expand_needs_positions` (positions off, `settee chair` →
    `the synonym alternative "settee chair" has several words, ...`); `expand_rule_invalid`
    (`ARRAY['a =>']` → `synonym rule 1 doesn't parse at byte 4: an empty term; ...`: the right
    side starts after `=>`); `expand_dropped_word` (index `stopwords = 'en'`, `ARRAY['the, a']` →
    `synonym rule 1 uses "the", but the field's search analyzer drops a word of it (a stopword):
    ...`); `expand_no_word` (`ARRAY['!!, x']` → `synonym rule 1 uses "!!", but it has no word the
    analyzer keeps: ...`); `expand_too_many` (33 alternatives,
    default 32 → `"w" has 33 synonym alternatives, more than max_alternatives (32): call again
    with max_alternatives => 33`); `expand_max_range` (`max_alternatives => 0`).
  - `error_fields` (`fields()`): too-many → SQLSTATE 54000, HINT `Call it again with
    max_alternatives => 33: bitbm25.expand_synonyms('d_idx', 'body', ..., max_alternatives =>
    33).  See bitbm25 error synonym-too-many-alternatives.`; rule parse → 22023, DETAIL `rule =
    1, offset = 4`; unknown field → 22023 with the DETAIL above.
  - `check_rule`: `check_synonym_rule('a, b')` true; `check_synonym_rule(NULL)` NULL; `CREATE
    TABLE syn (rule text CHECK (bitbm25.check_synonym_rule(rule)))`: inserting `'a, b => c'`
    works, inserting `'a =>'` raises `synonym rule 1 doesn't parse at byte 4`.
  - `function_properties`: `pg_proc` gives `(s, s, f)` for `expand_synonyms`'s `provolatile,
    proparallel, proisstrict` and `(i, s, t)` for `check_synonym_rule`.
  - `synonyms_search_waits_for_phrases`: `EXPLAIN` of `body ==> bitbm25.expand_synonyms('d_idx',
    'body', 'sofa', ARRAY['sofa, couch'])` plans (0b's leaf rule takes a stable right side), and
    running it raises `phrases ("...") are not supported yet` (rule 12).
- [ ] **Step 2: Run** `cargo pgrx test pg18 synonyms` — fails (no functions).
- [ ] **Step 3: Implement** `synonyms.rs`: NULL rule 8; `crate::am::open_bitbm25_index(index.oid())`;
  `SELECT` on the heap (`pg_class_aclcheck(heap, GetUserId(), ACL_SELECT)`, else
  `aclcheck_error`);
  `read_descriptor(&rel, &read_meta(&rel))`; `field_names`; the field's `FieldSpec` from
  `engine_schema_of(&d).fields[f]`; analyzer `search_analyzer.unwrap_or(analyzer)`; `mode`;
  `max_alternatives < 1` → our argument error (`max_alternatives is <n>; it must be 1 to 4096`),
  else `usize`; `bitbm25::expand_synonyms(...)`; engine errors to `Diag`s per the table.
- [ ] **Step 4: Run** `cargo pgrx test pg18` (all) and `cargo pgrx test pg17 synonyms` — pass.
- [ ] **Step 5: Commit** `pg: bitbm25.expand_synonyms and bitbm25.check_synonym_rule`.

### Task 12.4: Lead comparison under TIN's analysis options

**Files:** Create `pg/t/031_lead_analysis.pl`, `pg/t/lead_analysis_queries.txt`.

- 030's shape: skip without `LEAD_PORT`; rows = every line of `fixtures/tin-analysis/corpus.txt`
  then `bitbm25.test_corpus` rows to 5,000; for each of 16 option sets (`long_tokens` ∈
  {truncate, discard} × `graphemes` ∈ {retain, discard} × `max_token_bytes` ∈ {4, 7} ×
  `position_gaps` ∈ {collapse, preserve}) a table copy with `CREATE INDEX ... USING bitbm25 (body)
  WITH (<set>, positions = true)` here and `USING tin (body) WITH (<set>)` on Lead; every query
  line compared as 030 does (`count || md5(ids)`; `refused` lines must say `not supported yet`).
- `lead_analysis_queries.txt` (030's format): `same` for `℃`, `celsius`, `™`, `©`, `←`, `✓`, `∑`,
  `‰`, `§`, `ⓜ`, `abc`, `abcd`, `abcdefg`, `hijklmnopq`, `ñññññ`, `é̂̃`, `omega`, `x`, `y`, `start`,
  `repeated`, `t1`, `t1 OR ℃`, `abcd AND NOT t1`; `refused` for `"℃ celsius"`, `"x y"`, `ab*`, `℃*`.
- Before the `LEAD_PORT` skip (so it always runs): `CREATE INDEX CONCURRENTLY ... (body
  bitbm25_text_ops (trim = 'maybe'))` through psql fails with `invalid value for index option
  "trim"` and `SELECT count(*) FROM pg_index WHERE NOT indisvalid` is 0 (the field validator runs
  in `index_create`, CIC's first phase).
- [ ] **Step 1:** write both; `perl -c t/031_lead_analysis.pl` (with `PERL5LIB` as `check.sh`
  sets it) passes; `PGPORT=29218 ./check.sh 18` shows it skipped.
- [ ] **Step 2: Commit** `tests: Lead comparison under long_tokens, graphemes, max_token_bytes and gaps (t/031)`.

### Task 12.5: Docs

**Files:** `pg/README.md` ("Index options" table: every option of the spec's table with values,
defaults and "applies to"; the level rule in two sentences; `search_<option>`; a "Synonyms"
section with the engine's real output for the spec's example (`["couch" "settee chair" "sofa"]
"bed"`), the rules table with `check_synonym_rule`, the NULL rules, every rule applied (no
1024-rule cap, unlike ParadeDB), alternatives scored as TINQL terms (ParadeDB blends a group into
one term), the TINQL note of rule 12 until piece 1+2; known limits: n-gram tokenizers emit up to
`ngram_max - ngram_min + 1` grams per character, a pattern literal on an n-gram field becomes
grams, Japanese wants `accent_folding = 'preserve'` (default folding strips dakuten, which NFD
makes combining marks); the features and release set); every new docs page has `## Message`,
`## SQLSTATE`, `## Causes`, `## Diagnose`, `## Fix`, `## Example` with output captured from a run.

- [ ] **Step 1:** write; `cargo pgrx test pg18 every_error_id_has_page` — pass.
- [ ] **Step 2: Commit** `docs: analysis options, synonyms and their error pages`.

### Task 12.6: SQL-oracle cases (open-search-bench)

**Files (worktree `/Volumes/ExternalData/repos/open-search-bench-an`, made by `git -C
/Volumes/ExternalData/repos/open-search-bench worktree add
/Volumes/ExternalData/repos/open-search-bench-an -b an-bench found-gate-0b`):** create
`bench/sql_oracle_analysis.py`, `tests/test_sql_oracle_analysis.py`.

- `analyze(text, stop, min_bytes) -> list[str]`: whitespace split, lowercase, drop words in
  `stop`, drop words shorter than `min_bytes` bytes; vocabulary `w0..w99`, the NLTK English
  stopwords `the a of and to in is it`, and short words `x yz`.
- Cases (each its own table, `WITH (tokenizer = 'whitespace', ...)`): `stopwords = 'en'`;
  `stopword_list = 'w1 w2'`; `min_token_bytes = 3`; all three. 40 random queries each (1–3 words,
  AND or OR, stopwords and short words included): count and top-10 by score against a BM25 leaf
  oracle whose lengths and query terms both go through `analyze` (scores within 1e-5 relative,
  ties through `same_ordered`, imported from `bench/sql_oracle.py`, which no other agent edits).
- `expand(words, rules, mode, max)`: the spec's algorithm over `analyze` (longest left side,
  union, no-op fallback, typed words kept iff listed, dedupe keeping the first text, sort by the
  analyzed term tuple, `" \ _ [ ]` escaped, stopwords in `words` dropped; a run matches the
  analyzed token sequence, so it spans a dropped stopword, and its text is the source range from
  its first token's start to its last token's end, as `synonym.rs` does); 200 random cases (rules of
  1–2-word terms from `w0..w19`, equivalence and directed, words of 1–6 vocabulary words) compared
  as strings with `bitbm25.expand_synonyms` on a positions index.
- Unit tests without a server (`expand` on the spec's example and the directed and no-op cases;
  `analyze`); server tests skipped when `BENCH_PG_DSN` isn't reachable.
- [ ] **Step 1:** write tests and module; run `BENCH_PG_DSN=postgresql://localhost:29218/sqloracle
  python3 -m pytest tests/test_sql_oracle_analysis.py` against the pgrx pg18 server with the
  extension installed by `check.sh` — pass (fix any difference in the extension, test first).
- [ ] **Step 2: Commit** (open-search-bench) `SQL oracle: stopwords, stopword lists, short tokens and synonyms (analysis piece)`.

### Task 12.7: Checks and gate

- [ ] `cargo test --no-fail-fast` (engine; `query::tests::parses_patterns` stays red until piece
  1+2), `PGPORT=29218 ./check.sh 18`, `cargo pgrx test pg17`; counts in the ledger.
- [ ] Instruction counts (`bench/det`): base `348c6ff` with this branch's `examples/bench.rs` (only
  the bench driver differs), candidate this head; `sh bench/det/build.sh`; for `whitespace` and
  `standard case=fold accents=fold maxtoken=256`: build (250k docs of the gate corpus) and each
  query workload (`or`, `and`, `phrase` × `MODE=top10|count`, with a zero-query open run
  subtracted), `python3 bench/det/ab.py 6 ...`. Pass: queries <= 1.010, builds <= 1.03.
- [ ] pgbench smoke (measured, not judged): release builds of `348c6ff` and this head installed
  in turn into pg-bench 18.7 (port 28900, lock `/Volumes/ExternalData/bench.lock`, server stopped
  after), a default-analysis index on 100k gate-corpus rows, top-10 OR and count AND, 3 rounds ABA.
- [ ] `.so` size: release `pg_bitbm25.so` of `348c6ff` and of this head (default features, from
  the smoke's builds). Every-feature release `.so` and the cold workload with every feature (the
  outline's Task 11 Step 3) need one all-features release build, heavier than this machine's
  one-feature-at-a-time rule allows beside other agents: a follow-up, with the per-feature debug
  builds' sizes as an indication.
- [ ] Follow-ups listed: pg_search side-by-side workloads, Wikipedia samples (download: the
  user's call), Lead runs of 030/031, `==>` over synonym output after piece 1+2, the
  every-feature `.so` and cold workload.

## Review log

- **Round 1** (Claude Opus, fresh context): NOT READY, 3 blocking, all fixed: the synonym
  offsets (`'a =>'` fails at byte 4) and the dropped-word message; the synonym ids' `ENGINE_IDS`
  rows and pages moved into 12.1 with the scanner that finds them; `expand_rule_forms` (directed,
  no-op fallback, escapes, comments, output escaping, the search analyzer). Minors taken: `SELECT`
  needed for field names (jsonb keys); `pct_encode` made `pub`; `''` clears a default; a field
  validator so `CREATE INDEX CONCURRENTLY` refuses typos before an INVALID index; 4096-byte caps
  for the two encoded options; empty `regex_pattern` and non-UTF-8 text refused; `takes` test with
  not-built and active values; rule 9 reported as a spec amendment; `search_<option>` in `WITH`
  too (spec table); HINTs that can be followed; README limits; Lindera options in tests; no
  per-scan analyzer parse; the bench worktree step and `same_ordered` imported; small fixes.
- **Round 2** (Claude Opus, fresh context): NOT READY, 2 blocking (down from 3), both fixed:
  levels as (scope, side) pairs, so a `WITH` search default is skipped, not refused, on a field
  that sets its own tokenizer, and a field's own setting beats a `WITH` search one; the CIC check
  moved to `t/031` (pgrx tests run inside a transaction). Minors taken: `opts`/`analyzer` helpers,
  the validator's clause form, the not-built HINT names the feature and a test at open, one cap
  per clause and short values in messages, test specs fixed, `mode => 'any'` with no run returns
  `''`, synonym HINTs per cause, column-grant `SELECT` and no-text-field indexes, ledgered edits
  outside the owned files, `.so` size, Postgres's bool and case spellings. Stopped here: blocking
  counts fell 3 → 2, both fixed; what remains is minor.
