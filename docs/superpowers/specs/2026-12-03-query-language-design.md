# Piece 1+2: Query language (all of TINQL's positional and term-pattern syntax)

Date: 2026-12-03. Revision 9 (after review rounds 1 to 6, a stand-in review and Codex's final round; changes at the end). Builds on `2026-12-03-parity-foundation-design.md` (revision 4; "the
foundation" below), whose names it uses; where 0a's plan
(`docs/superpowers/plans/2026-12-03-foundation-engine.md` on `found-engine-0a`) has fixed a name, this
spec uses that name. Wave 2, built beside pieces 6 (Analysis) and 7 (Covering).

Sources. TIN: [ps-tinql] `https://planetscale.com/docs/postgres/search/tinql`, [ps-indexes]
`.../search/reference/indexes`. TIN's source is not public; its open stand-in **Lead**
(`github.com/planetscale/lead`, AGPL-3.0) is the behavioural reference `t/030_lead_compat.pl` runs
against. Lead's own TINQL book (`tinql/docs/src/*.md`, cited as [lead-book]/file) is read for
meaning only; **no Lead code is copied**, and everything below is written from the docs and the
Boldi-Vigna papers. ParadeDB: [pdb-phrase], [pdb-prox], [pdb-phraseprefix], [pdb-regexphrase],
[pdb-fuzzy], [pdb-regex], [pdb-term], [pdb-all] as listed in `competitor-features.md` §5.

## Intent

`==>` speaks TINQL, the only query language (foundation, anti-goals). Today `parse_tin` answers its
boolean subset and refuses the rest. This piece makes every TIN query that TIN accepts mean here
what it means in TIN, rows for rows: phrases (with `_` gaps, `[...]` slots and `~N` slop),
hyphenated and split words, `NEAR/N`, `THEN/N`, `WITHIN N`, the eight span relations, positional
filters, prefix and wildcard terms, fuzzy terms, `MATCHES`, term ranges `A TO B` and match-all
`*`. ParadeDB's phrase, slop, phrase prefix, regex phrase, proximity, fuzzy, regex, exact term and
match-all features are reached through these same TINQL forms (table at the end).

## Goals

1. Every TINQL construct except boosts `^N` and `AT LEAST` (piece 3's) parses exactly as TIN parses
   it and matches the same rows as Lead, under both `position_gaps` modes.
2. Scores follow TIN's `tin.full_score` rule for which terms score (below), inside the foundation's
   leaf rule. Pruned equals unpruned bit for bit.
3. Nothing new costs anything on queries that don't use it (query-only class).
4. Every refusal or error carries a stable id, the byte span in the query and the exact fix.

## Non-goals

- Boosts `^N`, `AT LEAST n OF`, `AT LEAST n% OF` (piece 3). They stay refused here with
  `tinql-unsupported-construct`, naming piece 3's release in the HINT.
- Highlighting what a span matched (piece 4); this piece exposes the intervals it needs.
- ParadeDB's own query-string syntax and builder functions (foundation scope map: one language).
- Matching TIN's scores bit for bit (foundation non-goal); rows must match, scores follow the leaf rule.

## Anti-goals

- A second meaning for valid TIN text. A construct is either TIN's meaning or an error naming it.
- Slower term queries. Term-only and boolean-only queries keep today's plan and paths.
- Copying Lead's AGPL code, or treating Lead's undocumented behaviour as a spec without a test.

## Syntax

The whole grammar, written for this spec (precedence from [ps-tinql] "Precedence" and
[lead-book]/precedence.md). Whitespace separates tokens; inside `"..."` it is significant.

```
query       := or
or          := and ( "OR" and )*
and         := andnot ( ( "AND" | <juxtaposition> ) andnot )*     -- "AND" not followed by "NOT"
andnot      := posexpr ( "AND" "NOT" posexpr )*                    -- not when NOT starts a relation
posexpr     := relexpr [ "IN" posfilter ]
posfilter   := "FIRST" N ( "%" | "WORDS" ) | "LAST" N ( "%" | "WORDS" ) | "MIDDLE" N "%"
             | "WORDS" N "TO" N
relexpr     := spanexpr [ relop spanexpr ]                          -- at most one per level
relop       := ["NOT"] "ENCLOSES" | ["NOT"] "ENCLOSED" "BY" | ["NOT"] "OVERLAPPING" | "BEFORE" | "AFTER"
spanexpr    := atomexpr ( ( "THEN/" N | "NEAR/" N ) atomexpr )*    -- left-associative
atomexpr    := primary [ "WITHIN" N ]
primary     := base [ "^" number ]       -- boost: parsed, then refused (piece 3); number below
base        := "(" or ")" | "ALL" "OF" list | "AT" "LEAST" N ["%"] "OF" list   -- AT LEAST: refused
             | list | phrase | "MATCHES" regex | "CONTAINS" word | word
list        := "[" alt_or* "]"        -- whitespace separates items; no juxtaposition AND inside
alt_or      := alt_and ( "OR" alt_and )*                            -- the same three tiers as
alt_and     := alt_andnot ( "AND" alt_andnot )*                     -- or/and/andnot, minus
alt_andnot  := posexpr ( "AND" "NOT" posexpr )*                     -- juxtaposition
phrase      := '"' ( pword | gap | '[' alt_or* ']' )+ '"' [ "~" N ]   -- a slot: the list grammar
word        := bound "TO" bound | term "~" N [ ":" N ] | term          -- "P:N" written "~P:N"
bound       := "*" | term                                            -- a plain term, no wildcard
```

Lexical rules ([ps-tinql] "Terms", [lead-book]/terms.md, keywords.md):

- **Keywords** are upper case and end at whitespace, end of text, or one of `( ) [ ] " / \ ~ ^`
  (`ANDROID` and `THENSOME` are terms). Reserved, never a bare term: `AND OR NOT TO IN WITHIN THEN
  NEAR ALL AT MATCHES CONTAINS ENCLOSES ENCLOSED OVERLAPPING BEFORE AFTER`. `BY FIRST LAST MIDDLE
  WORDS LEAST OF` are keywords only in their constructs and terms elsewhere. Lower-case forms are
  always terms. Quote a keyword to search for it (`"AND"`). Today's refusal of `INSIDE`, `OVERLAPS`
  and `CONTAINING` is removed: they are plain terms in TIN.
- **Terms** are runs of anything but whitespace and `( ) [ ] " ~ ^`; `-`, `/`, `\`, `:`, `,`, `@`,
  `#` and all of Unicode are term characters; outside phrases a backslash is a term character
  except in `\*` and `\?` (`foo\bar` keeps its backslash). `-` is never negation. A term starting with `:` needs
  an explicit operator before it (`beer :tag` is a syntax error; `beer AND :tag` is not).
- **Wildcards:** an unescaped `*` or `?` in a term makes it a pattern; `\*` and `\?` are literal.
  A lone `*` is match-all (only as a whole primary); as a range bound it is an open end.
- **Lists:** items are separated by whitespace, or by a comma not flanked by digits on both sides
  (`[a,b]` = `[a b]`; `[47,000 48,000]` is two terms); an item left empty by a separator comma
  (`[beer , wine]`) is dropped, not match-nothing (Lead's lowering tests). `[a OR b AND c]` is
  `[a OR (b AND c)]`; phrase `[...]` slots use the same item grammar, separator commas included
  (Lead re-parses slot text with its alternatives rule, `parser-internals.md`; its phrases chapter
  calls commas literal there, so `t/030` carries `"[t1,t2] t3"` and the spec follows Lead's result).
- **Phrases:** inside quotes, keywords, `*` and `?` are literal text; `_` (one or more) is a gap of
  that many positions; `[...]` is one phrase element holding alternatives, each a full expression whose span may cover
  several positions (see "Phrase positions are relative") (an
  escaped `\"` inside it is a syntax error); escapes `\" \\ \_ \[ \]`, and `\x` gives `x` for any other character. `~N` must follow the closing
  quote directly. `""` and `[]` are syntax errors (`tinql-empty`).
- **MATCHES:** the pattern runs to the next unescaped whitespace; an unescaped `)` or `]` ends it
  unless it closes a group or class opened inside it; `\ ` is a space; other escapes pass to the
  regex. Written as is: not folded, not analyzed.
- **Adjacency.** `THEN/N` and `NEAR/N` are single tokens (`THEN /3` is `tinql-syntax`), a fuzzy
  suffix `~N` or `~P:N` touches its term, phrase slop touches the closing quote, and `%` touches its
  number, as in Lead's grammar.
- **Numbers** `N` are ASCII digits fitting in u32, else `tinql-number-out-of-range`. A boost's
  `number` is digits with an optional `.digits` fraction and optional `e[+-]digits` exponent
  (`apple^2`, `"x"^1.5`, `"big bad"~2^1.5`); it is recognized so that it fails with
  `tinql-unsupported-construct` (piece 3), never `tinql-syntax`. `%` in positional filters must
  touch its number (`IN FIRST 10%`; `IN FIRST 10 %` is `tinql-syntax`).

## Semantics

### Literals and analysis

A field has an index analyzer and a search analyzer (foundation, "The built schema"); queries use
the **search analyzer** and the field's `position_gaps` rule (`collapse` or `preserve`).

- A **plain term or phrase word** is analyzed with the search analyzer through 0a's
  `Analyzer::for_each_token` (tokens with position increments). One token: a term. Several tokens: a phrase
  at their positions ([ps-tinql]: `wi-fi` searches as `"wi fi"`), placed by 0a's `field_tokens`
  exactly as the builder places them (see "Phrase positions are relative"; only the differences
  between positions matter). Tokens at an equal position (increment 0, from
  piece 6's analyzers) form one element that requires all of them there (`AllAt`); equal
  positions are grouped into such elements **before** any gap is taken, so every pinned gap below
  is between distinct positions and never negative.
- **A word with no token** (`,`, `...`, a discarded long token) is **match-nothing**, as in TIN
  (Lead's lowering tests: `beer AND ,` matches nothing; `beer AND NOT ,` is `beer`; `beer OR ,` is
  `beer`; a query made only of such words, or empty, matches nothing). One exception, because TIN
  has no index stopwords: a word whose tokens were **all removed by stopwords** drops out (as today
  and as ParadeDB), so `the cat` on a `stopwords = 'en'` field is `cat`. The parser tells them apart with
  `Analyzer::without_stop()` (the same analyzer with only its stopword sources off; 0a declined it
  as dead code on its branch, so this piece adds it to `src/analyzer.rs`, one function modelled on
  `literal()`, and piece 6 keeps it, extended to its custom lists): the word drops out only when the search
  analyzer yields nothing and `without_stop()` yields something, so nothing but stopwords removed
  it. A word removed by any other step (the long-token policy, `min_token_bytes` or
  `alpha_num_only` after stemming, folding to nothing) yields nothing from both and is
  match-nothing, as in TIN. A match-nothing operand is `Query::Or(vec![])` (today's
  "matches nothing"); under `AND` it empties the AND, under `OR` it is dropped, under `AND NOT` the
  `NOT` is dropped, so the old "word returns None and is dropped" path no longer exists.
- **Phrase positions are relative.** A phrase is a sequence of **elements** (tokens and `[...]`
  slots) with a **pinned gap** between each adjacent pair; it may start at any position of the
  field. The phrase text between slots is cut into runs of words; each run is analyzed as **one
  text** (its words joined by single spaces, escapes resolved) through `field_tokens(search
  analyzer, gaps, TextValue::One(run), f)`, so increments carry across the words of a run as in the
  index, and only the **differences** between consecutive positions are kept: the pinned gap
  between two tokens is `p2 − p1 − 1`. Each `_` adds 1 to the gap where it stands. A slot is one
  element whose alternatives are span expressions of any width (a split alternative such as
  `wi-fi` in `"big [wi-fi] wolf"` is the phrase `wi fi` and covers two positions there, as Lead's
  book says); gaps next to a slot come only from `_`. Under `preserve` with English stopwords,
  `"running the cat"` is `running`, gap 1, `cat`, matching `running the cat` anywhere in the field;
  under `collapse` it is `running`, gap 0, `cat`. Analyzer gaps and `_` gaps are lowered alike
  (see "Spans"), so with slop they join the floor: `"running the cat"~1` is `Gaps(1, 2,
  Ordered(running, cat))` under `preserve`. A phrase left with no element matches nothing.
- **Long-token policy on literals.** A plain word follows the field's policy, as the index does:
  `split` makes it a phrase of chunks, `truncate` a truncated term, `discard` match-nothing. A
  pattern, fuzzy or range literal is analyzed with `Analyzer::literal()`, which (as agreed with 0a,
  Task 4) turns stemming, stopwords **and the long-token policy** off; a literal token longer than
  the **index** analyzer's `max_token()` (passed in `TinqlOptions::index_max_token`, since the index
  is what would chop it) is `tinql-literal-split` under every policy (Lead's book: a
  literal chopped by the long-token policy has no faithful rewrite). A literal split by the
  tokenizer itself (`e-mail*`) is the phrase rewrite below.
- A **pattern, fuzzy or range literal** is analyzed with `Analyzer::literal()` (0a: the same
  tokenizer and folding, without stemming, stopwords or long-token policy): TIN's rule that these
  "are not stemmed and search stored stems" ([ps-indexes]).
  - Wildcard: the text between wildcards is analyzed; a single token gives one anchored regex
    (`*` → `.*`, `?` → `.`, literal text escaped), as Lead lowers it, so today's 256-character
    `MAX_WILDCARD` glob limit no longer applies to TINQL; the compiled regex is held to the
    `regex` crate's default size limit (10 MiB of program), past which it is `tinql-bad-regex`; a pattern that is a literal followed by one `*` keeps the lexicon-range
    prefix fast path. A literal that spans a token boundary
    becomes a phrase whose boundary token carries the pattern: `e-mail*` is `"e [mail*]"`,
    `?wi-fi` is `"[?wi] fi"`, `e-mail*tail` is `"e [mail*tail]"` ([lead-book]/terms.md). A pattern
    whose literal analyzes to nothing (`@*`) matches nothing.
  - Fuzzy `t~N` (first character locked) and `t~P:N` (first P characters locked): Levenshtein
    distance over Unicode scalar values, insert, delete and substitute each cost 1, **a swap of
    neighbours costs 2** ([ps-tinql]; core `Query::Fuzzy { transpositions: false }`), unless the
    session sets `bitbm25.fuzzy_transposition_cost = 1` (ParadeDB's `transposition_cost_one`; see
    "Feature class"). Any N and P that fit in u32 are accepted, as in TIN. P larger than the
    literal locks the whole literal (today's documented clamp, and Lead's). `~0` is the exact
    literal. For a candidate term with `m` characters after the lock (and `n` for the literal), a
    distance `N ≥ max(n, m)` matches outright (no edit distance exceeds that); otherwise the
    distance is computed with a band of width `2N + 1`, so the work per term is bounded by
    `n · min(m, 2N + 1)` whatever N is written. A boundary-spanning literal
    becomes a phrase whose last token is fuzzy (`e-mail~1` = `"e [mail~1]"`, [lead-book]/terms.md;
    TIN's public page calls `wi-fi~2` an error — `t/030` settles it, see "Calls").
  - Range `A TO B`, `* TO B`, `A TO *`: every term `t` of the field with `A ≤ t ≤ B` in byte order
    of the stored term (UTF-8, so code point order). Each bound must analyze to exactly one token;
    none or several is `tinql-bad-range-bound`; a wildcard in a bound is `tinql-wildcard-in-range`.
    `* TO *` is every term.
  - `MATCHES re`: every term the regex (the `regex` crate's syntax) matches **whole**, unfolded:
    `MATCHES alpha` matches `alpha`, not `alphabet` ([lead-book]/terms.md). A regex that doesn't
    compile is `tinql-bad-regex`, with the regex error's position.
- **Synonyms** reach the parser as TINQL text: piece 6's `bitbm25.expand_synonyms(...)` returns
  lists of quoted phrases (`["sofa" "settee chair"]`), so the parser needs no synonym interface and
  multi-word alternatives are ordinary phrases (the foundation's "OR of phrases").
- **Match-all `*`:** a row matches iff the field is non-NULL and holds at least one term (Lead never
  matches a document without tokens). Inside a span, relation or positional operand, `*` is the
  single interval `[0, extent−1]` of a row with `len > 0`, where `extent` is the row's position
  extent (0a's `field_extent`: the stored extent when it exceeds the length, else the length), so
  the interval covers every stored position, preserved gaps and array elements included; but only as the **left operand of a
  relation** (TIN's own example `* NOT ENCLOSES spam`, meaning `* AND NOT spam`; Lead rejects it,
  so this is a superset). Anywhere else in a span (a proximity or `WITHIN` operand, a phrase slot,
  a positional filter's operand, a relation's right side) it is `tinql-match-all-in-span`, as in
  Lead.

### Boolean level

Unchanged from today: juxtaposition and `AND` intersect, `OR` unites, `AND NOT` excludes,
`CONTAINS x` is `x`, `[a b]` is `a OR b`, `ALL OF [a b]` is `a AND b`. A leaf is three-valued
(foundation): UNKNOWN when the field or query text is NULL, FALSE on empty text.

### Spans

An expression with any positional operator, or a phrase of more than one position, is a **span
expression**. Its value in a row is a set of intervals `[s, e]` (inclusive positions in the field);
the row matches iff the set is non-empty. Semantics are minimal-interval semantics (Boldi and
Vigna, SPIRE 2006 and TCS 648, 2016, which Lead also follows): every node's value is an
**antichain**, the minimal elements under inclusion of its witness set. Gap filters are **filters
over their operand's antichain**, as Lead compiles them (Lead `boldi-vigna/src/state/mod.rs`,
`compile_gaps`), not a choice among all witnesses: `"t1 _ t3"` does not match `t1 t1 t3`, because
`Ordered(t1, t3)`'s only minimal interval there is `[1, 2]`, with no gap. Precisely:

| Node | Witnesses, then take the minimal ones |
|---|---|
| term or pattern slot | `[p, p]` for every position `p` of a matching term |
| equal-position slot | `[p, p]` where every one of its terms is at `p` |
| `Or(A1..An)` (lists, `OR`) | the union |
| `Ordered(A1..An)` | `[s1, en]` for chains `Ii ∈ Ai` with `ei < s(i+1)`; each minimal interval carries the chain Boldi and Vigna's AND< reports for it (the last child's interval ending at `en` that starts latest, then backwards each child's interval that ends before the next chosen one and starts latest), and its **gap count** is `width − Σ` the chain's widths |
| `Unordered(A1..An)` (`AND` inside a span, not under a gap filter) | `[min si, max ei]` for one choice per child, children may overlap; structurally equal children choose distinct intervals |
| `Unordered(A1..An)` under a gap filter (`NEAR/N`) | the **disjoint form**: `Or` over `Ordered(children in that order)` for every distinct order of the children (Lead's `disjoint_unordered`), each interval carrying its `Ordered` gap count; among equal intervals the smallest gap count is kept |
| `Gaps(lo, hi, X)` | the intervals of `X`'s antichain (in the gap-read forms above; an `Or` passes the gap-read form to its children) whose gap count lies in `lo..=hi` (the width of `[s, e]` is `e − s + 1` throughout) |
| `MaxWidth(w, A)` (`WITHIN w`) | intervals of `A` with `e − s + 1 ≤ w` |
| `Window(lo, hi, A)` (positional filters) | intervals of `A` with `lo ≤ s` and `e ≤ hi` |
| `Containing(A, B)` (`ENCLOSES`) | `a ∈ A` with some `b ∈ B`, `a.s ≤ b.s ∧ b.e ≤ a.e` |
| `ContainedBy(A, B)` (`ENCLOSED BY`) | `a ∈ A` with some `b ∈ B`, `b.s ≤ a.s ∧ a.e ≤ b.e` |
| `Overlapping(A, B)` | `a ∈ A` with some `b ∈ B`, `a.s ≤ b.e ∧ b.s ≤ a.e` |
| `NOT` forms of those three | `a ∈ A` with no such `b` |
| `Before(A, B)` / `After(A, B)` | `a ∈ A` with some `b ∈ B` starting later / earlier (`b.s > a.s` / `b.s < a.s`) |

Lowering from TINQL ([lead-book]/phrases.md, proximity.md, span-relations.md):

- `"a b c"` → `Gaps(0, 0, Ordered(a, b, c))`; `"a b c"~N` → `Gaps(0, N, Ordered(..))`.
- A pinned gap of `k` from the analyzer is lowered exactly as `k` underscores. Pinned gaps without slop: `"a _ b __ c"` → `Gaps(2, 2, Ordered(Gaps(1, 1, Ordered(a, b)), c))`,
  left-nested, so each gap stays at its slot. With slop the phrase is flattened and the gaps become
  a floor on one shared budget (Lead's lowering): `"a _ b"~1` → `Gaps(1, 2, Ordered(a, b))`,
  `"a _ b __ c"~1` → `Gaps(3, 4, Ordered(a, b, c))`.
- Phrase lowering takes the elements and pinned gaps from "Phrase positions are relative"; an
  exact phrase is the all-zero-gaps case. A phrase slot `[...]` holds items parsed by the list
  grammar with juxtaposition off, each item a full expression lowered in span context: `"[A NEAR/3 B C THEN/0 D] wolf"` →
  `Gaps(0, 0, Ordered(Or(A NEAR/3 B, C THEN/0 D), wolf))`. Gaps before the first or after the last word are
  ignored; a phrase of only gaps matches nothing; a phrase of one position is that position.
- `A THEN/N B` → `Gaps(0, N, Ordered(A, B))`; `A NEAR/N B` → `Gaps(0, N, Unordered(A, B))`; chains
  group left. The gap is from the end of the left span to the start of the right one.
- Inside a span operand, `AND` → `Unordered`, `OR` and lists → `Or`, `x AND NOT y` →
  `NotContaining(x, y)`, `ALL OF` → `Unordered`.
- Positional filters, with `len` the row's length in the field (emitted terms, the BM25 length;
  Lead resolves windows from the token count), every window inclusive and a span kept only if it
  lies wholly inside, all arithmetic in u32 as Lead's (`position_filter.rs`), with the products
  for `FIRST`/`LAST` percentages **saturating at u32::MAX** before division (so `IN FIRST 100%` of
  a 50M-term row covers 42,949,673 positions, as in Lead): `IN FIRST n WORDS` → `[0, n−1]` (no window when `n` is 0);
  `IN FIRST p%` → `[0, c−1]` with `c = ceil(sat(len·min(p,100))/100)`; `IN LAST n WORDS` → `[len−min(n,len), len−1]` (no window when `len` or the count is 0, checked
  before any subtraction); `IN LAST p%` → the
  last `c`; `IN MIDDLE p%` → `[x, len−x−1]` with `x = ceil(len·(100−min(p,100))/200)` (Lead's saturating product, which fits since `len` is u32 and the factor at most 100), empty if
  `len−x−1 < x`; `IN WORDS a TO b` counts words from 1 (Lead: `IN WORDS 1 TO n` = `IN FIRST n
  WORDS`) → `[max(a,1)−1, b−1]`, empty if `a > b` or `b = 0`. A count of 0 is an empty window.
- `WITHIN w` → `MaxWidth(w, ..)`.

A span expression nested under a boolean operator is matched as a whole first (non-empty or not);
booleans above it work on rows.

`len` in the positional filters is the row's **term count**, not its last position, because Lead
resolves windows from the token count (`position_filter.rs`, `resolve_window(search_doc_len)`, fed
the document's token count). Under `preserve`, or across array elements (100 apart), positions can
exceed `len`, and such a span falls outside `IN LAST` windows in Lead too; the docs say so. TIN
has no arrays, and under its default analysis drops nothing, so this only shows with options TIN
lacks or under `preserve` gaps. Stacked tokens (piece 6's n-grams and Jieba) make `len` exceed the
number of distinct positions, which shifts `IN LAST` and percentage windows; the docs say so.
Under `preserve`, tokens a stopword list drops at the end of a phrase run, just before a `[...]`
slot or a `_`, leave no gap (the analyzer reports a drop only on the next kept token); write the
gap with `_` there. TIN has no index stopwords, so Lead rows are unaffected.

### Which terms score

The foundation's leaf rule holds (a leaf scores the sum of BM25 over its distinct positive terms
present in the row; tf counts every occurrence in the field). This piece fixes which terms are
positive, following TIN's `tin.full_score` (Lead `postgres/src/score.rs`, its scoring-term walk):

- Plain terms and phrase words score, wherever they sit (phrases, spans, lists), as today.
- A fuzzy term scores its **literal** (the analyzed, unstemmed text) when the row holds it; terms
  matched only through the edit distance do not score.
- Wildcards, prefixes, `MATCHES`, ranges and `*` never score.
- Occurrences on the excluded side of `AND NOT`, `NOT ENCLOSES` (B), `NOT ENCLOSED BY` (B) and
  `NOT OVERLAPPING` (B) add nothing; the same term written on a positive side still scores through
  that occurrence ([lead-book]/span-relations.md, "Negated variants"): in
  `(apple NEAR/5 pie) NOT ENCLOSES apple` both `apple` and `pie` score.

A query whose leaves have no scoring term (`appl*`, `*`) enumerates its matches in id order with
score 0, the foundation's rule for searches without a scored term.

## Engine representation

All in `src/query.rs`, `src/span.rs` and `src/tin.rs` unless stated.

- `Query` gains (it stays `#[non_exhaustive]`):
  - `Span(Box<Span>)`: a span expression; matches iff non-empty.
  - `Unscored { inner: Box<Query>, src: Option<Range<usize>> }`: matches as `inner`; none of its
    terms score. Patterns, ranges, `MATCHES` and `*` are lowered inside it, with `src` the byte
    range of the construct in the original query text (escapes included), so an error found later
    (expansion limits, regex size) still points at it.
  - `Range { lower: Option<String>, upper: Option<String> }`: a pattern over the lexicon.
      - `AnyTerm`: rows whose field holds at least one term (`len > 0`); no scoring terms. It is
    evaluated as a `PosNode` through 0a's `positional`, reading only `field_len` (no positions),
    with `Node::needs_term` false, so every block is visited; `Plan::new`'s positional test (which
    raises `phrase-needs-positions` for any `Node::Pos`) answers false for it, so `*` runs on a
    field without positions. TINQL's `*`. 0a's `Query::All` matches empty text too, which TIN's
    `*` does not, so it is not used for `*`.
  - `Fuzzy` widens `distance` and `prefix` to `u32`. `Edits` keeps today's `u8` automaton for
    `N ≤ 2` and uses the banded rule above beyond it, with `u32` cells and saturating additions,
    so no sentinel can wrap (today's `u8` cells would make `"a"×256 ~0:254` match `bb`). Tests at
    distances 0, 1, 2, 3, 254, 255, 2692, 10,000 and u32::MAX, prefixes 0, n, n+1 and u32::MAX, and
    terms longer than 2692 bytes (`maxtoken=none`).
  - `Phrase(Vec<String>)` stays: a phrase of plain words whose query positions are consecutive
    (no `_`, no slop, no preserved gap, no stacked tokens) lowers to it and keeps today's
    `PosNode::Phrase` path (`adjacent`). `adjacent` is a specialized evaluator of exactly
    `Gaps(0, 0, Ordered(terms))` over the stored positions and is property-tested against
    `span::brute`, so there is one semantics with two implementations. A phrase of one position is
    a plain term (or that position's slot), needs no positions, and runs on a field without them;
    a one-position stack (`AllAt`) requires its terms at one position on a field with positions,
    and the parser lowers it to the AND of its terms on a field without them (it knows which from
    `TinqlOptions::positions`), so the query and the matcher built from it carry the field's
    setting.
  - `t~N` lowers to `Or[Term(t), Unscored(Fuzzy{t, N, P, transpositions})]`, `transpositions`
    from the option below.
- **Parsing and matching per field.** `Query::parse_tin_field(analyzer: &Analyzer, gaps:
  PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<Query>` takes the field's search
  analyzer (`search_analyzer.unwrap_or(analyzer)`), its gaps rule and `TinqlOptions {
  fuzzy_transpositions: bool, index_max_token: Option<usize>, positions: bool }` (the last two
  from the field's `FieldSpec`: the index analyzer's `max_token()` and its `positions` flag); phrase and split-literal positions come from 0a's
  `field_tokens(a, gaps, TextValue::One(literal), f)`, the same function the builder uses.
  `Query::parse_tin(&Analyzer, text)` stays, meaning `parse_tin_field(a, Collapse, text,
  &default)`. 0a's `Matcher::matches_value(&self, a: &Analyzer, gaps: PositionGaps, value:
  TextValue) -> bool` (Task 4; `a` the field's **index** analyzer) evaluates over `field_tokens`
  output, so arrays, gaps and lengths are placed exactly as the builder places them; this piece
  extends its evaluation to spans through `span::eval`. 0b's recheck and matcher scan call it with
  the field's index analyzer, gaps and `TextValue::Many` for arrays (sent to 0b), so this piece
  changes no recheck call site.
- `Span` (`src/span.rs`): `Slot(Query)` (a `Term`; an `Unscored` pattern or range; or a fuzzy's
  `Or[Term(literal), Unscored(Fuzzy)]`, so the literal scores inside spans as outside; each
  expanded to its terms by `expand`, positions unioned), `AllAt(Vec<Query>)`, `Or`, `Ordered`, `Unordered`,
  `Gaps { lo, hi, inner }`, `MaxWidth`, `Window(PosFilter, inner)` (`PosFilter` resolves against
  `len` per row), `Containing`, `ContainedBy`, `NotContaining`, `NotContainedBy`, `Overlapping`,
  `NonOverlapping`, `Before`, `After`, `Empty`.
- `span::eval(&Span, positions: &dyn Fn(slot) -> &[u32], len: u32, extent: u32) -> bool` and
  `span::intervals(..) -> impl Iterator<Item = (u32, u32)>` are the single evaluator for the index
  path, the per-row `Matcher`, and piece 4's highlights. It must be lazy, allocation-free per row
  after warm-up (buffers kept in the scan), and linear in the positions read for `Or`, `Ordered`,
  `Unordered` and the filters (the Boldi-Vigna lazy algorithms meet this); relations read both
  sides once. A gap-read `Unordered` (`NEAR` over a list of k items) costs a factor of its distinct
  child orders (k! at most; 2 for binary `NEAR`), as in Lead; `ALL OF [...]` under a gap filter is
  the case to watch, and a workload measures it. `extent` is the row's position extent: in the
  index 0a's `field_extent(field, b, r)`, and in the matcher and the oracle `max(len, last position +
  1)` over `field_tokens`' output, the same value by 0a's definition (the stored extent when it
  exceeds the length, else the length), so `*`'s interval `[0, extent − 1]` is the same on every
  path.
- `span::brute` (behind `oracle` and `cfg(test)`): the table above computed by enumeration (every
  chain, then the minimal ones, then the reported chain and its gap count, then the filters). It
  shares no code with `span::eval`.
- **Candidate blocks** follow 0a's rule as agreed with 0a and written into its plan (Task 9):
  `PredPlan::needs_term` is decided over **all plan terms, whatever their weight**, by asking each
  leaf `Node::needs_term(&self) -> bool` (in `src/lib.rs`, next to `Node::new`/`Node::eval`);
  this piece adds the arms for its nodes there (`AnyTerm` false; a span its presence formula's
  answer). When true, the scan visits the blocks where any plan term occurs. Unscored expansion
  terms are plan terms of weight 0: located for matching and positions, never tf-decoded for
  scoring, adding no bound. So `appl*` visits the blocks of its expansions and `"a b"~2` the blocks
  of `a` (ANDed with `b` by the mask), and a visited block with bound 0 is still scored until the
  threshold is above 0 (0a's positive-threshold rule). Queries with these nodes run 0a's general
  `Pred` path; only a consecutive-position `Phrase` keeps today's `Shape` paths.
- **Presence formula** (the per-block row mask inside the visited blocks). Each span compiles to a
  boolean `Node` over term masks that every matching row satisfies: slot → its terms ORed; `Ordered`, `Unordered`, `AllAt`, `Containing`,
  `ContainedBy`, `Overlapping`, `Before`, `After` → AND of both sides; `Or` → OR; `NotContaining`,
  `NotContainedBy`, `NonOverlapping` → the kept side only; filters → their inner. The block mask
  is that formula; then 0a's `Scan::positional(&self, b, rows, field, &PosNode)` (commit `d0ab6ae` on
  `found-engine-0a`) runs `PosNode::Span(i)` on the remaining rows through `span::eval`, with
  `field` the leaf's field: inside it, `field_len(field, b, r)` gives each row's term count (the
  `len` of the positional filters) and `field_extent(field, b, r)` its extent (for `*`'s interval).
  On 0a's general path `rank_tree` evaluates a leaf's truth, positions included, before scoring it;
  only today's one-field phrase path scores first and reads positions only for rows that would
  enter the top k. This piece keeps both orders as they are.
- **Expansion.** `expand` (in `src/lib.rs`) turns each pattern, fuzzy and range node into the OR of
  the field's matching terms: prefix and range by a lexicon range (terms of one field are
  contiguous, foundation format 7), wildcard and regex by their longest fixed prefix, fuzzy with
  the widened `Edits` above (prefix lock; any distance, banded past 2; `transpositions` from
  `TinqlOptions`, so cost-1 swaps are found when the GUC says so). Limits: 64 patterns a query
  (`query-too-many-patterns`), 65,536 terms in all for unscored expansions and today's 8,192 for
  scored ones from `Query::parse` (`query-too-many-terms`).
- **Scoring list.** A leaf's scored terms are its positive terms outside `Unscored`, `Not` and the
  excluded side of negated relations (`positive_terms` and `positive_weighted`, which this piece
  teaches to walk spans' positive slots and to skip `Unscored`; the oracle's scores go through the
  same two functions after `expand_in`); its bound is 0a's sum of
  `max(0, w)·bound(term)`. Unscored subtrees add 0 to bounds and are never scored; their postings
  are read only as row masks and, inside a span, for positions (the position reader still steps
  over each row's tf to find its positions, which is not a scoring read).
- `Query::parse` (the core's own syntax for the Python host) is unchanged: its patterns still score
  every expansion.

## Storage and format

None. Format 7 already holds per-field positions, extents and per-field lexicon ranges (0a). No
section, encoding tag or descriptor field is added. A query whose lowered form holds a `Phrase` of
two or more positions or a `Span` (a multi-word phrase, hyphenated word, split literal, proximity,
relation or positional filter) on a field without positions is `phrase-needs-positions` (0a's id), whose HINT is the
foundation's switchover written out by the host (0b's `raise_engine` fills the index, table and
column names and the index's other options from the catalog, so the SQL runs as given):
`CREATE INDEX CONCURRENTLY <new> ON <table> USING bitbm25 (<columns, this one with positions =
true>) WITH (<options>, retired = true);` then, in one transaction, `ALTER INDEX <new> SET (retired
= false); ALTER INDEX <old> SET (retired = true);`, then `DROP INDEX CONCURRENTLY <old>;`.

## Feature class and switches

Everything here is **query-only**: no stored bytes, no cost when unused. It depends on positions,
which are **storage** (0a/0b; on by default if the speed gate allows). One **execution-class**
setting (a GUC, as the foundation's table puts session switches, though it costs nothing):
`bitbm25.fuzzy_transposition_cost` (GUC, `2` default as TIN, or `1` as ParadeDB's
`transposition_cost_one`), settable per session, role or database; it changes which rows a fuzzy
term matches, so it is part of the query's meaning.

## Exactness

- Pruned equals unpruned bit for bit: bounds count every positive term of a leaf (an upper bound
  of any row's leaf score); positional checks only remove rows; unscored subtrees contribute 0 to
  both score and bound.
- `span::eval` equals `span::brute` on every input (property test). The index path and
  `Matcher::matches_value` both use `span::eval`, and so does 0a's oracle, whose leaf truth is
  `Matcher::matches_value` (0a's commit "Oracle split by owner"); the oracle is therefore not an
  independent check of span semantics, so independence comes from `span::brute`, the SQL oracle's
  own TINQL module and Lead.
- Rows equal Lead's on every `same` line of `t/lead_queries.txt`, in both gap modes.
- The positions a query, the builder, the matcher and the oracle see follow one placement rule
  (`field_tokens`; 0a's one-field `add_row` fast path now places stacked tokens the same way,
  commit `d0ab6ae`, test `fast_path_places_as_field_tokens`), so they can't disagree about gaps,
  arrays, stacked tokens or lengths. Tests compare index and `Matcher` answers on a one-field
  `collapse` index with positions and a stacking analyzer, and on a non-zero field whose lengths
  differ from field 0's (`IN LAST`, `*`), counted and ranked.

## Errors

Engine errors are `io::ErrorKind::InvalidInput` with 0a's `Diagnostic::Refused { id, construct,
span, values }`; the span is the byte range in the **original** query text (the parser tracks
offsets through escapes; a phrase word's span is the word's, a split literal's is the literal's;
expansion errors take `Unscored.src`), which 0b turns into the caret and CONTEXT. Errors found
while a search is built (expansion limits, regex size) also carry `("leaf", n)` in `values`, and
the host raises them with the leaf's query text (`EngineAt::Query`) instead of 0b's
`EngineAt::Other` at its `Search::in_schema` sites, so they get the caret and CONTEXT too. Each new
id gets a row in 0b's `ENGINE_IDS` table (`pg/src/diag.rs`) with its SQLSTATE (`42601` for the
`tinql-*` syntax and value errors, `54000` for limits) and HINT; without the row 0b's fallback
would turn it into `query-syntax`. The `phrase-needs-positions` HINT is built by the host from the
catalog through `EngineAt::Query`'s relation (index, table, columns and options filled in), so the
switchover SQL runs as given, instead of 0b's placeholder text. New ids, each with
its page in `pg/docs/errors/<id>.md` (0b's catalog). HINTs say what to check; none is runnable SQL
unless it is certainly the fix:

| Id | When | HINT |
|---|---|---|
| `tinql-syntax` | grammar error: "expected X, found Y" | the construct's correct form and the docs page |
| `tinql-empty` | `""` or `[]` | remove it, or put a word inside |
| `tinql-number-out-of-range` | a number past u32 | its maximum |
| `tinql-wildcard-in-range` | `ban* TO cat` | bounds are plain terms |
| `tinql-bad-range-bound` | a bound analyzes to no term or several | a bound must be one term after analysis (DETAIL lists what it became); pick one of those terms as the bound, or use `MATCHES` with a regex over whole terms |
| `tinql-bad-regex` | `MATCHES` regex error | the regex crate's message and position |
| `tinql-literal-split` | a pattern literal cut by `long_tokens` | shorten the literal below `max_token_bytes` |
| `tinql-match-all-in-span` | `*` in a span anywhere but a relation's left side | `*` matches documents, not positions: put a term, phrase or list there; to exclude documents use `* AND NOT x` |
| `tinql-unsupported-construct` | `^N`, `AT LEAST` (0a's id) | not available in this version: remove `^N`; write `AT LEAST n OF [...]` as an `OR` of the `ALL OF` combinations, or drop it |

Plus 0a's `query-too-many-patterns`, `query-too-many-terms`, `query-too-deep` (depth stays 64) and
`phrase-needs-positions`. `NOT` alone keeps today's message under `tinql-syntax`.

## Speed risks and gate workloads

Risks: a new arm in the hot `Node::eval` match (term-only queries must keep today's `Shape`
paths, which don't use it); position reads per candidate row; leading-wildcard and regex
expansions scanning a whole field lexicon per segment; large unscored expansions.

Default paths are guarded by every foundation workload (the eight on clean and churned heaps, the
two-field, sparse-field, steady-insert and cold runs; all must pass). Workloads added, each
top 10 and count, 1 and 8 clients, on the Wikipedia corpus, compared with pg_search where it has
the feature (ratios below 1.0 go to the README and to the user):

| Ours | pg_search |
|---|---|
| `"common phrase"`, 3-word phrase | `###` |
| `"a b"~2` | `### ... pdb.slop(2)` |
| `a NEAR/5 b`, `a THEN/0 b THEN/3 c` | `##` / `##>` |
| `(a NEAR/10 b) IN FIRST 100 WORDS`, `a ENCLOSED BY (b NEAR/20 c)` | none |
| `"united [stat*]"` | `pdb.phrase_prefix` |
| `inter*`, `*tion`, `MATCHES colou?r`, `apple TO apricot` | prefix, `pdb.regex`, `pdb.regex`, none |
| `colour~2` with `bitbm25.fuzzy_transposition_cost = 1` | `pdb.fuzzy` with `transposition_cost_one` |
| `a*` (tens of thousands of expansions), `a* NEAR/3 b*` | regex, `pdb.prox_regex` |
| `(a NEAR/5 b NEAR/5 c NEAR/5 d) WITHIN 30`, `[a b c d e] NEAR/10 [f g h]` | `##` chains, `pdb.prox_array` |
| `ALL OF [a b c d e] NEAR/10 f`, `(ALL OF [a b c d]) WITHIN 20` (gap-read `Unordered`) | none |

The engine benchmark adds phrase, `NEAR/5` and `IN FIRST` latency and pruning counters. Every
ratio below 1.0 against pg_search goes to the README and to the user with this spec's
recommendation, as the foundation requires: ship as is, since a query-only construct costs nothing
unless it is written.

## Tests

- `tests/query_language.rs`:
  - parser: every row of TIN's precedence table and keyword table, lists with commas and digits,
    every escape, every error id with its span;
  - lowering: each construct's `Span` tree as listed above;
  - `span::eval` vs `span::brute`: 100,000 random trees (all node kinds, depth ≤ 5) over random
    position lists with equal positions, repeats and gaps;
  - engine vs oracle: random TINQL over random rows (both gap modes, NULL and empty fields, arrays),
    `count`, `for_each` and `top_k` with pruned equal to exhaustive bit for bit;
  - scoring: fuzzy literal present and absent, patterns and ranges unscored, negated relation sides
    unscored, `*` alone in id order with score 0.
- **SQL oracle** (open-search-bench): a TINQL module of the Python oracle, written from this spec
  (parser and the declarative span table, over the token positions its analysis already produces),
  with cases for each construct on randomized tables with NULL, empty and array texts, combined with
  covered-column filters and `ORDER BY score`.
- **`t/030_lead_compat.pl`** creates every pg_bitbm25 index with `positions = true` explicitly,
  gains a third and fourth table pair, `position_gaps = 'preserve'` and `'collapse'` on both sides,
  and a fourth expectation kind, `error`, for text both must reject (`t1~`, `t1 NEAR t2`,
  `t1 THEN t2`, `t1 :tag`, `""`, `[]`, `NOT t1`), asserting only that both reject. `t/lead_queries.txt`
  moves every other refused line but `^` and `AT LEAST` to `same`, and adds at least these: `"t1 t2"`, `"t1 _ t3"`, `"t1 __ t4"`,
  `"t1 [t2 t9] t3"`, `"t1 [wi-fi] t2"`, `"[wi-fi] t1"`, a phrase across the corpus's
  fold-to-nothing token (so `preserve` and `collapse` differ inside a phrase), `t1~2` and `t1~3`, `"t1 t3"~1`, `"t1 _ t3"~1`, `"_ t1"`, `"t1 t2 t3"~5`, `wi-fi`, `e-mail`,
  `state-of-the-art OR t1`, `e-mail*`, `?wi-fi`, `e-mail~1`, `"fuji [app*]"`,
  `"[MATCHES t1.*] t2"`, `t1*`, `t?1`, `*1`, `t1\*`, `t1~1`, `t1~0:2`, `t1~3:1`, `MATCHES t1.*`,
  `MATCHES T1`, `t1 TO t3`, `* TO t2`, `t5 TO *`, `*`, `* AND NOT t1`, `t1 NEAR/0 t2`,
  `t1 NEAR/3 t1`, `t1 NEAR/0 [t1 t2]`, `t1 THEN/2 t2 THEN/5 t3`, `"t1 t2" NEAR/5 t3 THEN/10 t4`,
  `(t1 NEAR/10 t2) WITHIN 4`, `(t1 NEAR/10 t2) ENCLOSES t3`, `t3 ENCLOSED BY (t1 NEAR/10 t2)`,
  `t1 NOT ENCLOSED BY (t2 NEAR/5 t3)`, `(t1 NEAR/5 t2) OVERLAPPING (t3 NEAR/5 t4)`,
  `t1 NOT OVERLAPPING t2`, `t1 BEFORE t2`, `t1 AFTER t2`, `(t1 AND t2) NEAR/3 t3`,
  `(t1 AND NOT t2) NEAR/3 t3`, `"t1 _ t3"` on a row `t1 t1 t3` (no match), `t1 NEAR/0 [t1 t2]` on a
  row `t1 t2` (match, through the disjoint form), `* NOT ENCLOSES t1` on an array row under `preserve` (the interval
  covers both elements), `(* ENCLOSES t1) IN FIRST 2 WORDS` on the string `t1 t2` and on the array
  `["t1", "t2"]` under `preserve` (only the string matches); `t1 IN FIRST 3 WORDS`, `t1 IN FIRST 25%`, `t1 IN LAST 2 WORDS`,
  `t1 IN LAST 50%`, `t1 IN MIDDLE 50%`, `t1 IN WORDS 1 TO 1`, `t1 IN WORDS 2 TO 4`,
  `t1 IN FIRST 3 WORDS AND t2`, `INSIDE OR t1`, `t1 AND ,`, `t1 AND NOT ,`, `t1 OR ,`, `,`,
  `[t1 , t2]`, `[t1 OR t2 AND t3]`, `"t1\x t2"`, `t1~0:300`, `t1~1:9`, `"t1 _ t2 __ t3"~1`,
  `"[t1 NEAR/3 t2 t3 THEN/0 t4] t5"`, `"[t1,t2] t3"`, `t1^2` and `"t1 t2"~2^1.5` (still
  `refused`), `* NOT ENCLOSES t1` and `wi-fi~2` (each a `superset` line: a fifth
  expectation kind asserting Lead rejects the text and pg_bitbm25 accepts it with the rows this spec
  gives), plus a corpus fixture with a
  token that folds to nothing, so `preserve` differs from `collapse`. Fuzzy lines also run under
  `SET bitbm25.fuzzy_transposition_cost = 2` only (Lead has no other).

## Interfaces consumed

From 0a (names per its plan and its replies): `Analyzer::for_each_token(text, f(&str,
Range<usize>, u32))`, `Analyzer::literal()` and `field_tokens(a: &Analyzer, gaps: PositionGaps,
value: TextValue, f(&str, u32))`, `Analyzer::max_token()` and `Matcher::matches_value` (Task 4);
`Node::needs_term` (Task 9); `PositionGaps`; `FieldSpec`; `fn positional(&self, b, rows, field, &PosNode) -> u64`
with `field_len` and `field_extent` (commit `d0ab6ae`)
with `PosNode::Phrase` (this piece adds `PosNode::Span`); `Node::new`/`Node::eval` and `expand`;
`PosCursor` and per-field row lengths; `Query::Boost` (kept intact); `Diagnostic::Refused` and
`diagnostic(&io::Error)`; `oracle::search`. From 0b: per-field opclass parameters `positions` and
`position_gaps` and `FieldOptions` (`pg/src/options.rs`); `raise_engine` in `pg/src/diag.rs`
(caret, CONTEXT, HINT, docs id); the SQL oracle's `leaf_rows` in `bench/sql_oracle.py`, whose
TINQL subset this piece extends.

## File ownership (wave 2)

Owns: `src/tin.rs`, `src/query.rs`, `src/span.rs` (new), `tests/query_language.rs` (new),
`pg/t/030_lead_compat.pl`, `pg/t/lead_queries.txt`, the docs pages of its error ids, and its own
case and workload files in open-search-bench; `pg/src/tinql.rs` (new: the GUC and
`pub(crate) fn parse(field: &bitbm25::FieldSpec, text: &str) -> io::Result<Query>`, fallible
like `parse_tin`, over the field's resolved engine `FieldSpec` (analyzers, gaps, positions), which
0b's parse sites switch to: `to_engine`'s leaf in `pg/src/scan/pred.rs`, whose `Inputs` gains
`field_spec_of: &dyn Fn(u16) -> FieldSpec` beside 0b's `analyzer_of` (this piece edits `Inputs`
and its construction sites; piece 7 edits other functions of that file), the recheck and matcher
parse in `exec.rs` and `matcher.rs`, `count.rs`, and `cost.rs` (which keeps its `let Ok(..)`
form); the `Search::in_schema` raise sites in `exec.rs` (to pass the leaf's text); and in
`pg/src/diag.rs`, its rows of `ENGINE_IDS` and the `phrase-needs-positions` HINT builder (pieces 6
and 7 add their own rows, separate lines), plus one
`mod` line in `pg/src/lib.rs`; the recheck's `Matcher::matches_value` call itself is 0b's and unchanged); in `bench/sql_oracle.py`, `leaf_rows` only (piece 7 edits
`random_stmt` and `compare`). Edits only these functions elsewhere: in
`src/lib.rs`, `expand` (including its pattern count, where a span gets its own arm), the `Node`
arms (`Node::new`, `Node::needs_term`), nothing for the fast path: 0a's `Query::leaf_path(&self)` in `src/query.rs` (exhaustive, no
wildcard arm) now guards `Search::build`'s one-leaf fast path, its fused filter shape and
`pred::collapse`, so this piece makes `Unscored`, `Span` and `AnyTerm` return false there and such
leaves take the general `Pred` path, whose `rank_tree` drives every plan term (unscored entries
stay out of `LeafPlan.positive`, since `positive_weighted` skips them), `Plan::new`'s positional
test (`AnyTerm` needs no positions), `PosNode::terms` and `remap`, and the test helpers that build
`Query::Fuzzy` (the pattern generator) and `expanded_by_hand`; in `src/scan.rs`, `Node::eval`'s (its `Pos` arm uses the span's presence formula, and every valid row for
`AnyTerm`, instead of ANDing `PosNode::terms`)
arms and `positional`; in `src/analyzer.rs` (piece 6's), one added function, `without_stop()`; in `src/oracle.rs`,
`expand_in` only (arms for the new variants, which
today fall to `pattern().expect(..)` and would panic; unscored expansions stay unscored) — piece 7
no longer edits `src/oracle.rs`; in
`src/highlight.rs`, match arms for the new variants (compile only; piece 4 owns its behaviour;
piece 6 edits that file's `words` only). `without_stop()` is added at this piece's branch point;
if piece 6 merges first, this piece rebases onto its version, and piece 6 extends it either way.
Pieces 6 and 7 edit none of these.

## Left to the builder

The lazy algorithms inside `span::eval`; buffer reuse; how slot position lists merge for expanded
patterns; the parser's structure (hand-written recursive descent preferred, no parser generator
dependency); exact message wording; the internal shape of `PosNode::Span`.

## Calls made without the user

0. **Goal 1's "same rows as Lead" has listed exceptions**: calls 4, 6 and the `superset` lines of
   the Lead manifest.
1. **Patterns don't score; fuzzy scores only its literal** (TIN's `full_score` rule) instead of the
   core's rule of scoring every expansion. Keeps TIN's ranking and keeps patterns cheap (no
   frequencies, no bounds).
2. **The `position_gaps` default stays `collapse`** (the foundation's) though TIN's default is
   `preserve` ([ps-indexes]). Under TIN's default analysis the two differ only where a token folds
   to nothing; with piece 6's stopwords and `long_tokens = discard` they differ more. Flagged for
   the foundation: switching the default to `preserve` would match TIN out of the box.
3. **Limits kept, raised:** 64 patterns and 65,536 unscored expansion terms a query; TIN documents
   none.
4. **Where TIN's public page and Lead disagree, Lead wins, or the superset of the two.** Lead is the
   only executable TIN reference we have, and `t/030` can only see Lead.
   - `IN WORDS a TO b` counts words from 1 (Lead's code and comment); TIN's page says positions are
     0-based `[X, Y]`. Decided by the user on 2026-12-05: 1-based, to match Postgres's `tsvector`
     positions (and `substring`, array subscripts) and Lead, unlike TIN's docs.
   - A boundary-spanning fuzzy literal (`wi-fi~2`) is a phrase (Lead's book); TIN's page calls it
     an error. Accepting is a superset.
   - `*` as a span operand is the whole-row interval; TIN's page uses `* NOT ENCLOSES spam`, Lead
     rejects it. Accepting is a superset.
5. **`len` in positional filters is the term count** (Lead), not the position extent.
6. **List commas separate items** (Lead) although TIN's page says lists are whitespace-separated;
   `[a,b]` therefore means `[a b]`, not the one term `a,b`.
7. **ParadeDB's cost-1 transpositions are a GUC** (`bitbm25.fuzzy_transposition_cost`), not TINQL
   syntax, so valid TIN text keeps one meaning by default.
8. **A word with no token is match-nothing (TIN), except one removed by stopwords, which drops out**
   (ParadeDB and today's behaviour; TIN has no index stopwords).

## ParadeDB features reached through TINQL

| ParadeDB | TINQL |
|---|---|
| `###` phrase, `pdb.slop(n)` | `"a b"`, `"a b"~n` |
| `pdb.phrase_prefix` | `"a b [c*]"` |
| `pdb.regex_phrase` | `"[MATCHES re1] [MATCHES re2]"` |
| `##`, `##>`, `pdb.prox_regex`, `pdb.prox_array` | `NEAR/n`, `THEN/n`, with `MATCHES` or `[...]` operands |
| `pdb.fuzzy` (distance, prefix) | `t~n`, `t~p:n` |
| `pdb.regex` | `MATCHES re` |
| `===` exact term, `pdb.term_set` | `MATCHES exact\ text` (unanalyzed, escaped), `[MATCHES a MATCHES b]` |
| `pdb.all` | `*` |
| `pdb.exists` | `*`, or SQL `IS NOT NULL` |

## Revision 2: what changed and why

Codex round 1 (NOT ALIGNED, 7 blocking): zero-token words are match-nothing as in TIN, with the
stopword exception; list items keep the OR/AND/AND NOT tiers; fuzzy distance and prefix widened
to u32 with clamping and saturating `u16` cells; percentage windows saturate in u32 as Lead does;
field-aware `parse_tin_field`, `Matcher::matches_value` and 0a's `field_tokens` (agreed with 0a);
synonyms arrive as TINQL text; error spans tracked through escapes and kept on `Unscored`; hints
corrected; cost-1 transpositions offered as a GUC. Minors: position reads versus scoring reads,
every foundation workload kept plus expansion-heavy and wide proximity workloads, an `error`
expectation in the Lead manifest, explicit `positions = true`, `\x` escapes.

Grok round 1 (NOT ALIGNED, 9 blocking): phrase slots and gap-plus-slop
lowering spelled out (flattened shared budget); candidate blocks for leaves with unscored or span
subtrees come from the presence formula, so unscored-only rows are never skipped; the TIN-page
versus Lead conflicts listed with the rule "Lead or the superset" and `*` accepted in span context.
Also: negated-side occurrences add nothing but the same term on a positive side scores; boost
numbers recognized (decimal, exponent) and refused as unsupported; long-token chunks told apart from
tokenizer splits by their empty byte range; a one-position phrase needs no positions; the exact
phrase fast path only for consecutive query positions, property-tested as `Gaps(0,0,Ordered)`;
wildcards lowered to regex (no 256-character glob cap); `%` must touch its number; a ship rule for
ratios below 1.0. Declined: windows from the position extent. Lead (the reference `t/030` runs) resolves them from
the token count, so using the extent would differ from Lead under `preserve`.

## Revision 3: what changed and why

Codex round 2 could not run (usage limit until 00:43). Grok round 2 (NOT ALIGNED, 5 blocking):
phrase positions come from runs analyzed as one text through `field_tokens`, so `preserve` gaps
carry across words; `field_tokens` and the candidate-block rule over all plan terms (weight 0
included) are now in 0a's plan, agreed with 0a; fuzzy uses a band of `2N + 1` with an outright
match when `N ≥ max(n, m)`, no 2692-byte assumption, and the literal scores inside spans through the
fuzzy slot's `Or[Term, Unscored]`; a `superset` expectation kind in the Lead manifest; `*` is
`AnyTerm` (0a's `Query::All` admits empty text). Minors: the transposition GUC is execution class;
token adjacency for `THEN/N`, `NEAR/N`, `~N`; width defined; list commas listed as a call;
match-nothing is `Or([])`; the fuzzy workload compares like with like.

## Revision 4: what changed and why

Grok round 3 (NOT ALIGNED, 5 blocking): phrase positions are relative (pinned gaps from position
differences; analyzer gaps and `_` lowered alike, slop floors included); a slot is one element of
any width (`"big [wi-fi] wolf"`); `*`'s `AnyTerm` answers 0a's new `Node::needs_term`, so piece 7's
`src/pred.rs` is untouched, and 0a's plan no longer maps `*` to `Query::All`; recheck goes through
0a's `Matcher::matches_value` with the index analyzer (0a Task 4; 0b told), so no recheck call
site changes here; `Analyzer::literal()` skips the long-token policy and `max_token()` detects a
chopped literal under every policy (agreed with 0a). Minors: 0a task numbers corrected; Goal 1's
exceptions listed; `IN LAST` at `len = 0`; the regex size limit stated.
Declined: Grok's boost minors (`^10001`, `^-1`) belong to piece 3, which owns `^N`; until then
both are refused (by different ids), and piece 3's spec settles the accepted range.

## Revision 5: what changed and why

Grok round 4 (NOT ALIGNED, 5 blocking): the syntax now says a slot is one element of any width;
tokens at an equal position form one `AllAt` element (no negative gaps); a long-token drop is told
apart from a stopword drop by `max_token()`, so `beer AND <discarded>` stays match-nothing; fuzzy
expansion uses the widened `Edits` with the GUC's transposition flag; the oracle's leaf truth is
0a's `Matcher::matches_value` (0a moved it there), so `src/oracle.rs` leaves this piece's edits
and span independence rests on `span::brute`, the SQL oracle and Lead. Minors: `*` only as a
relation's left operand (else Lead's error); `bound` production; `IN MIDDLE` wording; Lead lines
for slot width, phrase gaps and fuzzy distance 3.

## Revision 6: what changed and why

Grok round 5 (NOT ALIGNED, 3 blocking), read against 0a's code: a leaf with `Unscored`, `Span` or
`AnyTerm` leaves 0a's one-field fast path, fused shape and collapse through 0a's new
`Query::leaf_path` (in `src/query.rs`, this piece's file; agreed with 0a),
so edit-only fuzzy rows and pattern rows are reached; the oracle's `expand_in` gets this piece's
arms (piece 7 no longer touches `src/oracle.rs`), and `positive_weighted` walks spans and skips
`Unscored`, so the oracle scores TINQL as the engine does; a stopword drop is now detected with
`without_stop()`, so a stem removed by a later filter is match-nothing. Minors: equal positions
grouped before gaps; `tinql-literal-split` uses the index analyzer's limit; a one-position stack
without positions is an AND; `IN FIRST 0`; spans in the pattern count; `expanded_by_hand`.

## Revision 7: what changed and why

Codex round 6 (NOT ALIGNED, 3 blocking), all against 0a's code, fixed by 0a at our request (commit
`d0ab6ae` on `found-engine-0a`): `positional` now receives the leaf's field and offers `field_len`
and `field_extent`, so spans use the right field's length and `AnyTerm` is a `PosNode` reading
lengths only; 0a's one-field build fast path places stacked tokens as `field_tokens` does; `*`'s
whole-row interval is `[0, extent − 1]`, so `* NOT ENCLOSES spam` equals `* AND NOT spam` under
`preserve` and across array elements. Minors: the evaluation order stated as 0a's general path has
it; the phrase-slot example wrapped in `Gaps(0, 0, ..)`.

## Revision 8: what changed and why

Claude stand-in review (NOT ALIGNED, 2 blocking): gap filters are filters over the operand's
antichain, with `Unordered` under a gap filter in its disjoint form, exactly as Lead's
`compile_gaps` builds them (checked in Lead's `state/mod.rs`); the table, `span::brute` and the Lead
lines (`"t1 _ t3"` on `t1 t1 t3`, `t1 NEAR/0 [t1 t2]` on `t1 t2`) now share that one meaning; `*`
answers false in `Plan::new`'s positional test, so it runs on a field without positions. Minors:
trailing drops before a slot or `_` under `preserve` documented, stacked tokens and windows
documented, `LeafPlan.positive` wording, `AnyTerm` formatting, the 0a test helpers and `Node::eval`'s
`Pos` arm listed, `to_engine` named as a parse call site, the EXPLAIN claim for the GUC dropped. The
fold-to-nothing preserve fixture depends on piece 6's increment rule landing; until then it is
skipped. Declined: the reviewer read Lead as rejecting `t1 NEAR/0 [t1 t2]` on `t1 t2`; Lead's
disjoint form for gap-read `Unordered` matches it, as its book says.

## Revision 9: what changed and why

Codex final round (NOT ALIGNED, 4 blocking): `AllAt` is lowered by the parser according to the
field's `positions` flag (`TinqlOptions::positions`), so query and matcher agree; `span::eval`
receives the row's extent, with the matcher and oracle computing the same value as 0a's
`field_extent`; the new ids get rows in 0b's `ENGINE_IDS`, the positions HINT is built from the
catalog, and errors from search construction carry their leaf so they keep the caret; the pg
adapter is a fallible `parse(&FieldSpec, text)` with `to_engine`'s `Inputs` gaining the field spec,
and every call site is named. Minors: the `positional` signature in the interfaces list; the cost
of gap-read `Unordered` stated, with a wide `ALL OF` workload.
