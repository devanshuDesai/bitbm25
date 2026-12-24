//! Queries: terms and phrases combined with AND, OR and NOT, nested, and a small text syntax for them.
//!
//! A row matches by ordinary boolean logic. Its score is the sum of the BM25 scores of the query's
//! positive terms (those not under a NOT, a phrase's words included) that it contains, wherever
//! they sit in the query. A phrase narrows which rows match; it does not change how they score.
//!
//! A pattern (prefix, wildcard, fuzzy or regex) stands for the OR of the terms it matches: a search
//! replaces it by those of its segments' terms that match, and each then scores with its own idf.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;

use regex_syntax::hir::{literal::Extractor, Hir, Look};

use crate::regexes::For;
use crate::span::{Scratch, Span};
use crate::value::keyword;
use crate::{bad_input, Analyzer, Diagnostic, PositionGaps, TextValue};

/// Deepest nesting a query may have: deeper ones are refused rather than risk the stack.
pub(crate) const MAX_DEPTH: usize = 64;

/// Longest wildcard pattern, in characters. Matching one against a term can take as many steps as
/// the two lengths multiplied, and a term can be long (a base64 blob): 256 times a megabyte is
/// about 0.2 seconds.
const MAX_WILDCARD: usize = 256;

/// Most patterns a query may hold: each may read a whole lexicon (one that fixes no start does),
/// and a regex can take tens of milliseconds to compile. `check` counts them before building any.
pub(crate) const MAX_PATTERNS: usize = 64;

/// Most span nodes a query may hold in all: each is evaluated per candidate row, and an
/// `Unordered`'s children are grouped by shape when it compiles and expands.
const MAX_SPAN_NODES: usize = 1 << 14;

/// Longest fuzzy literal, in characters. Testing a term of m characters costs at most the
/// literal's length (plus one) times m whatever the distance (rows are banded, and a distance at
/// least both lengths matches outright), so this bounds a fuzzy term's work per term as
/// `MAX_WILDCARD` bounds a wildcard's.
pub(crate) const MAX_FUZZY: usize = 256;

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Query {
    Term(String),
    /// These terms one after another, with nothing between. Needs an index that stores positions.
    /// A phrase of one term is that term; of none, it matches nothing.
    Phrase(Vec<String>),
    /// Every child matches. `And([])` matches nothing.
    And(Vec<Query>),
    /// Any child matches. `Or([])` matches nothing.
    Or(Vec<Query>),
    /// Allowed only as a direct child of an `And` that has a positive child: a bare negation would
    /// mean "every other row".
    Not(Box<Query>),
    /// Any term that starts with this text.
    Prefix(String),
    /// Any term this pattern matches whole: `*` stands for any run of characters (none too) and `?`
    /// for any one character.
    Wildcard(String),
    /// Any term within `distance` edits (any number) of `term` whose first `prefix` characters are the
    /// same as `term`'s (all of them, if it has fewer). An edit inserts, removes or replaces one
    /// character or, with `transpositions`, swaps two neighbours that are not edited again: `ca` is
    /// three edits from `abc`, as in Lucene. Characters are Unicode scalar values, not bytes.
    Fuzzy { term: String, distance: u32, prefix: u32, transpositions: bool },
    /// Any term this regular expression (the `regex` crate's syntax) matches whole.
    Regex(String),
    /// The query, each term it scores with weighted by this factor (any finite number; nested
    /// boosts multiply). A term written twice counts twice: its weight is the sum, over its
    /// scoring occurrences, of the product of the boosts above each (foundation revision 5).
    Boost(Box<Query>, f32),
    /// Every row whose field is not NULL, whatever its text; it scores nothing. Only the whole of a
    /// leaf's query (optionally under `Boost`): with a constant score, a leaf that holds no terms.
    All,
    /// Rows where this span expression has an interval (see `Span`). Needs positions (TINQL lowers
    /// a span with no positional part to a plain query instead).
    Span(Box<Span>),
    /// Matches as `inner`; none of its terms score. `src` is where it came from in the query
    /// text, which an error found later (an expansion limit) points at.
    Unscored { inner: Box<Query>, src: Option<std::ops::Range<usize>> },
    /// Any term between the bounds, inclusive, in byte order (UTF-8: code point order); a missing
    /// bound is open.
    Range { lower: Option<String>, upper: Option<String> },
    /// Rows whose field holds at least one term (TINQL's `*`): unlike `All`, not empty text. Scores
    /// nothing; needs no positions; may stand anywhere.
    AnyTerm,
    /// TRUE where at least `min` kids match; `min = 0`: where the field holds at least one term
    /// (empty text never matches, as `AnyTerm`). Every positive term of every kid scores where
    /// present (TINQL's `AT LEAST n OF [..]`).
    AtLeast { min: u32, kids: Vec<Query> },
}

#[derive(Clone, Copy, PartialEq)]
enum Tok<'a> {
    Open,
    Close,
    And,
    Or,
    Not,
    Word(&'a str),
    Phrase(&'a str), // the text between two double quotes
}

impl Query {
    /// Whether the one-leaf paths can run this query: the fast path, with column filters fused
    /// in, and same-field leaves folded into one (`pred::collapse`). Exhaustive on purpose: a new
    /// variant (wave 2's unscored and span forms) decides here, and only here.
    pub(crate) fn leaf_path(&self) -> bool {
        match self {
            Query::Term(_) | Query::Phrase(_) | Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::All => true,
            Query::And(qs) | Query::Or(qs) => qs.iter().all(Query::leaf_path),
            Query::Not(q) | Query::Boost(q, _) => q.leaf_path(),
            // the general path: its plan drives every term, scored or not, and positions
            Query::Span(_) | Query::Unscored { .. } | Query::Range { .. } | Query::AnyTerm | Query::AtLeast { .. } => false,
        }
    }

    /// Reads query text: words, `"quoted phrases"`, `AND`, `OR`, `NOT` (or `-word`) and parentheses.
    /// Adjacent words are ORed; NOT binds tighter than AND, AND tighter than OR. A negation among ORed parts excludes
    /// from all of them: `a b -c` is `(a OR b) AND NOT c`. Each word goes through `analyzer`: one
    /// that yields no terms (a stopword, punctuation) is dropped, and one that yields several (`wi-fi`)
    /// becomes their AND. Text with no terms left matches nothing.
    ///
    /// A word may be a pattern instead: `inter*` (a prefix), `c?l*r` (a wildcard), `colour~` or
    /// `colour~2` (fuzzy: within one or two edits, a swap of neighbours counting as one) and
    /// `/colou?r/` (a regex; it may hold parentheses, but no space or double quote). A pattern is
    /// matched against whole terms: its text gets the analyzer's lowercasing and accent folding but
    /// is not split, stopped or stemmed. A quoted word is never a pattern.
    pub fn parse(analyzer: &Analyzer, text: &str) -> io::Result<Query> {
        let mut toks = Vec::new();
        // split words where the analyzer would, so a term the index holds can be typed back in
        let space = char::is_whitespace;
        // Odd parts of a split on double quotes are inside them; a quote left open runs to the end.
        for (i, part) in text.split('"').enumerate() {
            if i % 2 == 1 {
                toks.push(Tok::Phrase(part));
                continue;
            }
            for chunk in part.split(space).filter(|c| !c.is_empty()) {
                // A regex, `/.../` or `-/.../`, keeps its parentheses; other words end at one. It runs to
                // the chunk's last `/`, after which only `)` may follow: found once, so a long chunk is
                // split in linear time.
                let close = chunk.rfind('/').filter(|&at| chunk[at + 1..].bytes().all(|b| b == b')'));
                let mut rest = chunk;
                while !rest.is_empty() {
                    let at = chunk.len() - rest.len();
                    let open = at + rest.starts_with('-') as usize;
                    let end = match close {
                        Some(close) if close > open && chunk[open..].starts_with('/') => close + 1 - at,
                        _ => rest.find(['(', ')']).unwrap_or(rest.len()),
                    };
                    let (word, after) = if end == 0 { rest.split_at(1) } else { rest.split_at(end) };
                    toks.push(match word {
                        "(" => Tok::Open,
                        ")" => Tok::Close,
                        "AND" => Tok::And,
                        "OR" => Tok::Or,
                        "NOT" => Tok::Not,
                        w => Tok::Word(w),
                    });
                    rest = after;
                }
            }
        }
        let mut p = Parser { toks, pos: 0, analyzer, depth: 0 };
        let q = p.or()?;
        if p.pos < p.toks.len() {
            return Err(bad_input("unbalanced ')' in query"));
        }
        let q = q.unwrap_or(Query::Or(vec![]));
        q.check()?;
        // this syntax's fuzzy terms allow one or two edits (`word~`, `word~2`)
        fn far(q: &Query) -> Option<u32> {
            match q {
                Query::Fuzzy { distance, .. } if !(1..=2).contains(distance) => Some(*distance),
                Query::And(qs) | Query::Or(qs) => qs.iter().find_map(far),
                Query::Not(q) | Query::Boost(q, _) => far(q),
                _ => None,
            }
        }
        if let Some(d) = far(&q) {
            return Err(bad_input(format!("a fuzzy term allows 1 or 2 edits, not {d}")));
        }
        Ok(q)
    }

    /// Reads TINQL (see `tin.rs` and `parse_tin_field`) for a field with `Collapse` gaps and the
    /// default options. A word that yields several terms is a phrase; one removed by stopwords
    /// alone drops out; one that yields no term otherwise matches nothing. A constant score
    /// (`^=c`) is refused (`tinql-constant-not-whole-query`). Errors are `InvalidInput`.
    pub fn parse_tin(analyzer: &Analyzer, text: &str) -> io::Result<Query> {
        Query::parse_tin_field(analyzer, PositionGaps::Collapse, text, &crate::TinqlOptions::default())
    }

    /// Reads TINQL for one field: `analyzer` is the field's search analyzer (its
    /// `search_analyzer`, else its `analyzer`), `gaps` its position gaps (phrase positions are
    /// placed as the index places them). Every TINQL construct means here what it means in TIN,
    /// plus negative boosts (`^-N`); a constant score (`^=c`) has no place in a bare query and is
    /// refused (`tinql-constant-not-whole-query`): see `parse_tin_leaf`. Errors are `InvalidInput`
    /// with a stable id and the span of `text` they are about.
    pub fn parse_tin_field(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &crate::TinqlOptions) -> io::Result<Query> {
        crate::tin::parse(analyzer, gaps, text, opts)
    }

    /// TINQL for one leaf: the query and how it scores. `(q)^=c` around the whole text scores
    /// the leaf `c` wherever `q` matches (`Weighting::Constant(c)`); anything else is `Bm25`.
    pub fn parse_tin_leaf(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &crate::TinqlOptions) -> io::Result<(Query, crate::Weighting)> {
        crate::tin::parse_leaf(analyzer, gaps, text, opts)
    }

    /// Whether the query needs positions: a phrase of other than one term, or a span. A search
    /// over a field without positions refuses it (`phrase-needs-positions`), and a host matching
    /// it row by row (`matcher`, which could answer it) refuses it alike.
    pub fn is_positional(&self) -> bool {
        match self {
            Query::Phrase(ts) => ts.len() != 1,
            Query::Span(_) => true,
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().any(Query::is_positional),
            Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => q.is_positional(),
            _ => false,
        }
    }

    /// What tests one row, from its text alone, against this query: the recheck a host runs when
    /// it has a row's text but no index. Its patterns are compiled once, here. It agrees with a
    /// search on every row, given the analyzer the row was indexed with. Fails as `check` does.
    pub fn matcher(&self) -> io::Result<Matcher> {
        self.matcher_for(For::Search)
    }

    /// `matcher`, its regular expressions compiled for `who`.
    pub(crate) fn matcher_for(&self, who: For) -> io::Result<Matcher> {
        self.check()?;
        let mut patterns = Vec::new();
        self.each_pattern(&mut |p| {
            patterns.extend(p.pattern_for(who)?);
            Ok(())
        })?;
        // each span compiled once, in the order `eval` reaches them
        let mut spans = Vec::new();
        self.each_span(&mut |s| {
            spans.push(std::sync::Arc::new(s.compile(&mut counter())?));
            Ok(())
        })?;
        Ok(Matcher { q: self.clone(), patterns, spans })
    }

    /// Calls `f` with each pattern node, in the order `eval` reaches them (spans' slots in order).
    fn each_pattern(&self, f: &mut dyn FnMut(&Query) -> io::Result<()>) -> io::Result<()> {
        match self {
            Query::Term(_) | Query::Phrase(_) | Query::All | Query::AnyTerm => Ok(()),
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().try_for_each(|q| q.each_pattern(f)),
            Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => q.each_pattern(f),
            Query::Span(s) => s.each_query(&mut |q| q.each_pattern(f)),
            pattern => f(pattern),
        }
    }

    /// Calls `f` with each span node, in the order `eval` reaches them.
    fn each_span(&self, f: &mut dyn FnMut(&Span) -> io::Result<()>) -> io::Result<()> {
        match self {
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().try_for_each(|q| q.each_span(f)),
            Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => q.each_span(f),
            Query::Span(s) => f(s),
            _ => Ok(()),
        }
    }

    /// The AND (or OR) of `words` as terms, without analysis: for text that is already terms.
    #[cfg(any(test, feature = "python", feature = "lab"))]
    pub(crate) fn words(words: &[&str], and: bool) -> Query {
        let terms = words.iter().map(|w| Query::Term(w.to_string())).collect();
        if and { Query::And(terms) } else { Query::Or(terms) }
    }

    /// Whether a row with these terms (from the same analyzer as the index) matches. A query that
    /// fails `check` matches nothing. Each pattern is built on every call, a regex compiled: to
    /// re-check many rows, call this on what `expand` makes of the query instead.
    pub(crate) fn matches(&self, terms: &[String]) -> bool {
        let row = Row::of(terms.iter().map(String::as_str).zip(0..));
        let mut spans = |s: &Span| s.compile(&mut counter()).map(std::sync::Arc::new);
        self.check_shape().is_ok() && self.eval(&row, &mut |p| p.pattern(), &mut spans).unwrap_or(false)
    }

    /// `row` is the row's terms with their positions. Reads every part, in order, so that a
    /// pattern that fails to build fails the query wherever it sits; `pattern` builds (or hands
    /// out, already built) each pattern node's matcher as it is reached.
    /// `span` compiles (or hands out, compiled) each span node's program as it is reached.
    fn eval(&self, row: &Row, pattern: &mut dyn FnMut(&Query) -> io::Result<Option<Pattern>>, span: &mut dyn FnMut(&Span) -> io::Result<std::sync::Arc<crate::span::Prog>>) -> io::Result<bool> {
        Ok(match self {
            Query::Term(t) => row.0.contains_key(t.as_str()),
            Query::Phrase(ts) => row.phrase(ts),
            Query::And(qs) => qs.iter().try_fold(!qs.is_empty(), |all, q| q.eval(row, pattern, span).map(|m| all & m))?,
            Query::Or(qs) => qs.iter().try_fold(false, |any, q| q.eval(row, pattern, span).map(|m| any | m))?,
            Query::Not(q) => !q.eval(row, pattern, span)?,
            Query::Boost(q, _) | Query::Unscored { inner: q, .. } => q.eval(row, pattern, span)?,
            Query::All => true,
            Query::AnyTerm => row.len > 0,
            // every kid in order, none skipped: patterns and spans are handed out in walk order
            Query::AtLeast { min, kids } => {
                let mut n = 0u64;
                for q in kids {
                    n += q.eval(row, pattern, span)? as u64;
                }
                if *min == 0 { row.len > 0 } else { n >= *min as u64 }
            }
            Query::Span(s) => {
                // each slot's positions in the row, then the span over them
                let prog = span(s)?;
                let mut lists = Vec::new();
                for q in s.slot_queries() {
                    let mut at = Vec::new();
                    q.positions(row, pattern, &mut at)?;
                    at.sort_unstable();
                    at.dedup();
                    lists.push(at);
                }
                prog.eval(&mut Scratch::default(), &|k| lists[k].as_slice(), row.len, row.extent)
            }
            node => pattern(node)?.is_some_and(|mut m| row.0.keys().any(|t| m.matches(t.as_bytes()))),
        })
    }

    /// The positions in `row` of every term a span slot's query matches (a term, a pattern, an OR
    /// of them, unscored or not), appended to `out` unsorted.
    fn positions(&self, row: &Row, pattern: &mut dyn FnMut(&Query) -> io::Result<Option<Pattern>>, out: &mut Vec<u32>) -> io::Result<()> {
        match self {
            Query::Term(t) => out.extend(row.0.get(t.as_str()).into_iter().flatten()),
            Query::Or(qs) => qs.iter().try_for_each(|q| q.positions(row, pattern, out))?,
            Query::Unscored { inner, .. } | Query::Boost(inner, _) => inner.positions(row, pattern, out)?,
            node => {
                if let Some(mut m) = pattern(node)? {
                    row.0.iter().filter(|(t, _)| m.matches(t.as_bytes())).for_each(|(_, ps)| out.extend(ps));
                }
            }
        }
        Ok(())
    }

    /// Refuses nesting deeper than `MAX_DEPTH`, more than `MAX_PATTERNS` patterns, a NOT anywhere
    /// but under an AND with a positive child, a regex that doesn't compile, a wildcard longer
    /// than `MAX_WILDCARD` and a fuzzy literal longer than `MAX_FUZZY`. The search functions call
    /// it too; hosts that build queries in code can call it first.
    pub fn check(&self) -> io::Result<()> {
        self.check_depth()?;
        self.check_at(1, false, true)
    }

    /// Refuses nesting deeper than `MAX_DEPTH` before anything else walks the query, so no walk
    /// recurses further than that; then more patterns than `MAX_PATTERNS`, before any is built.
    fn check_depth(&self) -> io::Result<()> {
        if self.deeper_than(MAX_DEPTH) {
            return Err(crate::refuse("query-too-deep", format!("query nested deeper than {MAX_DEPTH}")));
        }
        if let n @ 1.. = self.pattern_count().saturating_sub(MAX_PATTERNS) {
            return Err(crate::refuse("query-too-many-patterns", format!("a query may hold {MAX_PATTERNS} patterns, not {}", n + MAX_PATTERNS)));
        }
        match self.span_nodes() {
            n if n > MAX_SPAN_NODES => Err(crate::refuse("query-too-many-terms", format!("a query's spans may hold {MAX_SPAN_NODES} parts in all, not {n}"))),
            _ => Ok(()),
        }
    }

    /// How many span nodes (slots included) the query's spans hold in all.
    fn span_nodes(&self) -> usize {
        let mut n = 0;
        self.each_span(&mut |s| {
            n += s.nodes();
            Ok(())
        })
        .expect("counting fails nothing");
        n
    }

    /// How many pattern nodes (prefix, wildcard, fuzzy, regex, range) the query holds, spans'
    /// slots included.
    pub(crate) fn pattern_count(&self) -> usize {
        let mut n = 0;
        self.each_pattern(&mut |_| {
            n += 1;
            Ok(())
        })
        .expect("counting fails nothing");
        n
    }

    /// Whether this query nests more than `limit` levels, found without recursing past them.
    pub(crate) fn deeper_than(&self, limit: usize) -> bool {
        match self {
            _ if limit == 0 => true,
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().any(|q| q.deeper_than(limit - 1)),
            Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => q.deeper_than(limit - 1),
            Query::Span(s) => s.deeper_than(limit - 1),
            _ => false,
        }
    }

    /// Drops this query a node at a time: a tree too deep to check is also too deep to drop by
    /// recursion.
    pub(crate) fn dispose(self) {
        let (mut stack, mut spans) = (vec![self], Vec::new());
        while !stack.is_empty() || !spans.is_empty() {
            if let Some(s) = spans.pop() {
                Span::take_apart(s, &mut spans, &mut stack);
                continue;
            }
            match stack.pop().expect("one of the two is not empty") {
                Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => stack.extend(qs),
                Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => stack.push(*q),
                Query::Span(s) => spans.push(*s),
                _ => {}
            }
        }
    }

    /// `check` but for building the patterns, the costly part: for a caller that builds them next.
    pub(crate) fn check_shape(&self) -> io::Result<()> {
        self.check_depth()?;
        self.check_at(1, false, false)
    }

    fn check_at(&self, depth: usize, not_ok: bool, build: bool) -> io::Result<()> {
        if depth == 1 {
            fn all_inside(q: &Query, root: bool) -> bool {
                match q {
                    Query::All => !root,
                    Query::Boost(q, _) | Query::Unscored { inner: q, .. } => all_inside(q, root),
                    Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().any(|q| all_inside(q, false)),
                    Query::Not(q) => all_inside(q, false),
                    _ => false,
                }
            }
            if all_inside(self, true) {
                return Err(bad_input("`All` (match every row) may only be a leaf's whole query"));
            }
        }
        // a pattern becomes an OR of terms, which are one level deeper
        let pattern = matches!(self, Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. });
        if depth + pattern as usize > MAX_DEPTH {
            return Err(crate::refuse("query-too-deep", format!("query nested deeper than {MAX_DEPTH}")));
        }
        match self {
            Query::Term(_) | Query::Phrase(_) | Query::All | Query::AnyTerm => Ok(()),
            // a NOT right under it would be a bare negation: the AND above counts it as positive
            Query::Unscored { inner, src } => inner.check_at(depth + 1, false, build).map_err(|e| at_span(e, src)),
            Query::Span(s) => {
                // its shape (the disjoint form's limit), then each slot as a leaf of its own
                s.compile(&mut |_| 0)?;
                s.each_query(&mut |q| match q.slot_like() {
                    true => q.check_at(depth + 1, false, build),
                    false => Err(bad_input(format!("a span slot holds terms and patterns only, not {q:?}"))),
                })
            }
            Query::Boost(_, w) if !w.is_finite() => Err(bad_input(format!("a boost must be finite, not {w}"))),
            Query::Boost(q, _) => q.check_at(depth + 1, not_ok, build),
            Query::Not(_) if !not_ok => Err(bad_input("NOT must sit in an AND with a positive term")),
            Query::Not(q) => q.check_at(depth + 1, false, build),
            Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().try_for_each(|q| q.check_at(depth + 1, false, build)),
            Query::And(qs) => {
                let positive = qs.iter().any(|q| !matches!(q, Query::Not(_)));
                qs.iter().try_for_each(|q| q.check_at(depth + 1, positive, build))
            }
            pattern if build => pattern.pattern().map(drop),
            _ => Ok(()),
        }
    }

    /// This query with what never changes where it matches taken off: every `Unscored` and
    /// `Boost` wrapper, sources with them (`span::shape`'s structure).
    pub(crate) fn clear_src(&mut self) {
        match self {
            // an AT LEAST copy (unscored) groups with the item it copies (query-shape ruling 9)
            Query::Unscored { inner, .. } => {
                *self = std::mem::replace(&mut **inner, Query::Or(Vec::new()));
                self.clear_src();
            }
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter_mut().for_each(Query::clear_src),
            Query::Not(q) => q.clear_src(),
            // a weight never changes what matches where: two expansions of one pattern, one of
            // them weighing 0 (foundation revision 5), keep one shape
            Query::Boost(q, _) => {
                *self = std::mem::replace(&mut **q, Query::Or(Vec::new()));
                self.clear_src();
            }
            Query::Span(s) => s.clear_src(),
            _ => {}
        }
    }

    /// Whether this can be a span slot's query: a term, a pattern, or an OR of them, unscored or
    /// weighted or not.
    fn slot_like(&self) -> bool {
        match self {
            Query::Term(_) | Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => true,
            Query::Or(qs) => qs.iter().all(Query::slot_like),
            // a weight in a slot (expansion weighs a pattern's repeated terms 0) matches alike
            Query::Unscored { inner, .. } | Query::Boost(inner, _) => inner.slot_like(),
            _ => false,
        }
    }

    /// The positive terms with at least one scoring occurrence under an explicit `Boost` (TIN's
    /// `explicitly_boosted`: `^1.0` counts). Piece 4's elision keeps them.
    pub fn pinned_terms(&self) -> HashSet<&str> {
        fn walk<'a>(q: &'a Query, boosted: bool, out: &mut HashSet<&'a str>) {
            match q {
                Query::Term(t) if boosted => {
                    out.insert(t);
                }
                Query::Phrase(ts) if boosted => out.extend(ts.iter().map(String::as_str)),
                Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| walk(q, boosted, out)),
                Query::Boost(q, _) => walk(q, true, out),
                Query::Span(s) => s.each_positive(&mut |q| walk(q, boosted, out)),
                _ => {} // a NOT, a pattern, `All`, anything `Unscored`
            }
        }
        let mut out = HashSet::new();
        walk(self, false, &mut out);
        out
    }

    /// The distinct terms not under a NOT, in order of first appearance: the terms that score. A
    /// pattern has none of its own: a search replaces it by the terms it matches first.
    pub(crate) fn positive_terms(&self) -> Vec<&str> {
        fn walk<'a>(q: &'a Query, out: &mut Vec<&'a str>, seen: &mut HashSet<&'a str>) {
            match q {
                Query::Term(t) if seen.insert(t) => out.push(t),
                Query::Phrase(ts) => ts.iter().filter(|t| seen.insert(t)).for_each(|t| out.push(t)),
                Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| walk(q, out, seen)),
                Query::Boost(q, _) => walk(q, out, seen),
                Query::Span(s) => s.each_positive(&mut |q| walk(q, out, seen)),
                _ => {} // a term already seen, a NOT, a pattern, `All`, anything `Unscored`
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out, &mut HashSet::new());
        out
    }

    /// `positive_terms`, each with its weight: the sum, over its scoring occurrences (plain terms
    /// and phrase words wherever they sit, never under a NOT), of the product of the boosts above
    /// each (1 with none). A term written once weighs as before; `apple apple` weighs 2
    /// (foundation revision 5, TIN's rule).
    pub fn positive_weighted(&self) -> Vec<(&str, f64)> {
        // each term's place in `out`: looked up in place while few (a search's usual handful),
        // then in a map
        fn add<'a>(t: &'a str, w: f64, out: &mut Vec<(&'a str, f64)>, at: &mut std::collections::HashMap<&'a str, usize>) {
            let found = match out.len() < 32 {
                true => out.iter().position(|&(x, _)| x == t),
                false => {
                    if at.is_empty() {
                        at.extend(out.iter().enumerate().map(|(i, &(x, _))| (x, i)));
                    }
                    at.get(t).copied()
                }
            };
            match found {
                Some(i) => out[i].1 += w,
                None => {
                    if out.len() >= 32 {
                        at.insert(t, out.len());
                    }
                    out.push((t, w));
                }
            }
        }
        fn walk<'a>(q: &'a Query, w: f64, out: &mut Vec<(&'a str, f64)>, at: &mut std::collections::HashMap<&'a str, usize>) {
            match q {
                Query::Term(t) => add(t, w, out, at),
                Query::Phrase(ts) => ts.iter().for_each(|t| add(t, w, out, at)),
                Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| walk(q, w, out, at)),
                Query::Boost(q, b) => walk(q, w * *b as f64, out, at),
                Query::Span(s) => s.each_positive(&mut |q| walk(q, w, out, at)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(self, 1.0, &mut out, &mut Default::default());
        out
    }

    /// For a prefix, wildcard, fuzzy or regex node, what tests a term against it; None for the
    /// other kinds. Fails on a regex that doesn't compile and a
    /// wildcard longer than `MAX_WILDCARD`.
    pub(crate) fn pattern(&self) -> io::Result<Option<Pattern>> {
        self.pattern_for(For::Search)
    }

    /// `pattern`, a regular expression compiled for `who`.
    pub(crate) fn pattern_for(&self, who: For) -> io::Result<Option<Pattern>> {
        let (prefix, kind) = match self {
            Query::Prefix(start) => (start.as_str(), Kind::Prefix),
            Query::Wildcard(pattern) => {
                if pattern.chars().count() > MAX_WILDCARD {
                    return Err(bad_input(format!("a wildcard may be {MAX_WILDCARD} characters long")));
                }
                // the text before the first wildcard, what lies from there to the last one, the text after
                let (start, rest) = pattern.split_at(pattern.find(['*', '?']).unwrap_or(pattern.len()));
                let (middle, end) = rest.split_at(rest.rfind(['*', '?']).map_or(0, |last| last + 1));
                (start, Kind::Wildcard(middle.into(), keyword(end.as_bytes())))
            }
            Query::Fuzzy { term, distance, prefix, transpositions } => {
                if term.chars().count() > MAX_FUZZY {
                    return Err(crate::refuse("value-out-of-range", format!("a fuzzy term may be {MAX_FUZZY} characters long, not {}", term.chars().count())));
                }
                let locked = term.char_indices().nth(*prefix as usize).map_or(term.len(), |(at, _)| at);
                (&term[..locked], Kind::Fuzzy(Edits::new(term, *distance, *transpositions)))
            }
            Query::Regex(pattern) => {
                let hir = regex_syntax::parse(pattern).map_err(|e| bad_regex(pattern, &e))?;
                // every match starts with one of the regex's prefix literals, so with what they share
                let prefix = Extractor::new().extract(&hir).longest_common_prefix().map_or(Vec::new(), <[u8]>::to_vec);
                let regex = crate::regexes::query(&whole(hir), who).map_err(|e| bad_regex(pattern, &e))?;
                return Ok(Some(Pattern { prefix: keyword(prefix), kind: Kind::Regex(regex) }));
            }
            Query::Range { lower, upper } => {
                let (lo, hi) = (lower.as_deref().unwrap_or(""), upper.as_deref());
                // what every term in range starts with: the bounds' shared start
                let shared = hi.map_or(0, |hi| lo.bytes().zip(hi.bytes()).take_while(|(a, b)| a == b).count());
                let kind = Kind::Range(keyword(lo.as_bytes()), hi.map(|h| keyword(h.as_bytes())));
                return Ok(Some(Pattern { prefix: keyword(&lo.as_bytes()[..shared]), kind }));
            }
            _ => return Ok(None),
        };
        Ok(Some(Pattern { prefix: keyword(prefix.as_bytes()), kind }))
    }
}

fn bad_regex(pattern: &str, e: &dyn std::fmt::Display) -> io::Error {
    bad_input(format!("bad regex /{pattern}/: {e}"))
}

/// A regular expression that matches a term whole: anchored as parsed, then printed back. Text put
/// around the pattern could be escaped by a pattern like `a)|(b`, or swallowed by a comment in one
/// that sets the `x` flag.
fn whole(hir: Hir) -> String {
    Hir::concat(vec![Hir::look(Look::Start), hir, Hir::look(Look::End)]).to_string()
}

/// The programs a query's regular expression `pattern` compiles to (`regexes::query_programs`),
/// for the bound on what testing terms with it takes. Fails as `Query::pattern` does.
pub(crate) fn regex_programs(pattern: &str) -> io::Result<(crate::regexes::Program, crate::regexes::Program)> {
    let hir = regex_syntax::parse(pattern).map_err(|e| bad_regex(pattern, &e))?;
    crate::regexes::query_programs(&whole(hir)).ok_or_else(|| bad_regex(pattern, &"it doesn't compile"))
}

/// Tests one row's text against a query (`Query::matcher`).
#[derive(Clone)]
pub struct Matcher {
    q: Query,
    patterns: Vec<Pattern>,                        // the query's pattern nodes, built, in the order `eval` reaches them
    spans: Vec<std::sync::Arc<crate::span::Prog>>, // its spans, compiled, in that order
}

impl Matcher {
    /// Whether a row whose text is `text`, analyzed by `analyzer`, matches: `matches_value` of one
    /// string, positions collapsed.
    pub fn matches(&self, analyzer: &Analyzer, text: &str) -> io::Result<bool> {
        self.matches_value(analyzer, PositionGaps::Collapse, TextValue::One(text))
    }

    /// Whether a row whose field holds `value` matches, its terms placed as the index places them
    /// (`analyzer` being the field's index analyzer, `gaps` its position gaps): a phrase can span
    /// array elements under `Collapse`, as in the index, and can't under `Preserve`. A value whose
    /// positions pass the builder's limit (one an earlier version indexed, narrowing them) is
    /// `row-positions-over-limit` (I21), never a guess.
    pub fn matches_value(&self, analyzer: &Analyzer, gaps: PositionGaps, value: TextValue) -> io::Result<bool> {
        let mut terms = Vec::new();
        crate::analyzer::try_field_tokens(analyzer, gaps, value, |t, p| terms.push((t.to_string(), p)))?;
        Ok(self.matches_row(&Row::of(terms.iter().map(|(t, p)| (t.as_str(), *p)))))
    }

    /// The query's regular expressions, each text once: added to `into`, compiled as here.
    pub(crate) fn regexes(&self, into: &mut Vec<(String, Pattern)>) -> io::Result<()> {
        let mut built = self.patterns.iter();
        self.q.each_pattern(&mut |p| {
            // one built pattern for each node, in this order (`Query::matcher`)
            if let (Query::Regex(text), Some(m)) = (p, built.next()) {
                if !into.iter().any(|(t, _)| t == text) {
                    into.push((text.clone(), m.clone()));
                }
            }
            Ok(())
        })
    }

    pub(crate) fn matches_row(&self, row: &Row) -> bool {
        let mut built = self.patterns.iter();
        // a pattern's state (fuzzy rows) is per row, so each row gets fresh copies; nothing compiles
        let mut spans = self.spans.iter();
        let mut span = |_: &Span| spans.next().cloned().ok_or_else(|| bad_input("a span the matcher didn't compile"));
        self.q.eval(row, &mut |_| Ok(built.next().cloned()), &mut span).unwrap_or(false)
    }
}

/// One row's terms, each with its positions, ascending; and, when no two terms share a position,
/// the terms in position order with `""` standing for each run of empty positions (no term is
/// empty), so a phrase is found in linear time.
pub(crate) struct Row<'a>(HashMap<&'a str, Vec<u32>>, Option<Vec<&'a str>>, RowSize);

/// A row's length (terms) and position extent (past its last position).
pub(crate) struct RowSize {
    len: u32,
    extent: u32,
}

impl<'a> std::ops::Deref for Row<'a> {
    type Target = RowSize;
    fn deref(&self) -> &RowSize {
        &self.2
    }
}

impl<'a> Row<'a> {
    /// `terms` in ascending order of position (as `try_field_tokens` gives them).
    pub(crate) fn of(terms: impl Iterator<Item = (&'a str, u32)>) -> Row<'a> {
        let (mut m, mut seq, mut last): (HashMap<&str, Vec<u32>>, Option<Vec<&str>>, Option<u32>) = (HashMap::new(), Some(Vec::new()), None);
        let mut len = 0u32;
        for (t, p) in terms {
            len += 1;
            m.entry(t).or_default().push(p);
            match (&mut seq, last) {
                (Some(_), Some(l)) if p <= l => seq = None, // a shared position: no single sequence
                (Some(s), Some(l)) if p > l + 1 => s.extend(["", t]),
                (Some(s), _) => s.push(t),
                (None, _) => {}
            }
            last = Some(p);
        }
        // the extent as the index has it (`field_extent`): past the last position, or the length
        // if that is more (stacked tokens)
        Row(m, seq, RowSize { len, extent: last.map_or(0, |l| l + 1).max(len) })
    }

    /// `of` for terms given by number (`names`), in ascending order of position: each term's
    /// positions and the sequence sized exactly from a first pass, a term hashed once however
    /// often it occurs, every buffer reserved fallibly (a highlight's: `Reserve::Rows`).
    pub(crate) fn of_numbered(names: &[&'a str], terms: impl Iterator<Item = (u32, u32)> + Clone) -> io::Result<Row<'a>> {
        use crate::analyzed::{reserve_exact, reserve_map, Reserve};
        let mut count: Vec<u32> = Vec::new();
        reserve_exact(&mut count, names.len(), Reserve::Rows)?;
        count.resize(names.len(), 0);
        let (mut len, mut last, mut seq_len) = (0u32, None, Some(0usize));
        for (t, p) in terms.clone() {
            len += 1;
            count[t as usize] += 1;
            seq_len = match (seq_len, last) {
                (Some(_), Some(l)) if p <= l => None,
                (Some(n), Some(l)) if p > l + 1 => Some(n + 2),
                (n, _) => n.map(|n| n + 1),
            };
            last = Some(p);
        }
        let mut lists: Vec<Vec<u32>> = Vec::new();
        reserve_exact(&mut lists, names.len(), Reserve::Rows)?;
        for &n in &count {
            let mut v = Vec::new();
            reserve_exact(&mut v, n as usize, Reserve::Rows)?;
            lists.push(v);
        }
        let mut seq = match seq_len {
            Some(n) => {
                let mut s = Vec::new();
                reserve_exact(&mut s, n, Reserve::Rows)?;
                Some(s)
            }
            None => None,
        };
        let mut prev = None;
        for (t, p) in terms {
            lists[t as usize].push(p);
            if let Some(s) = &mut seq {
                if prev.is_some_and(|l| p > l + 1) {
                    s.push("");
                }
                s.push(names[t as usize]);
            }
            prev = Some(p);
        }
        let mut m = HashMap::new();
        reserve_map(&mut m, names.len(), Reserve::Rows)?;
        m.extend(names.iter().copied().zip(lists));
        // the extent as `of` has it
        Ok(Row(m, seq, RowSize { len, extent: last.map_or(0, |l| l + 1).max(len) }))
    }

    /// Whether the phrase's words stand at consecutive positions somewhere; an empty phrase
    /// matches nothing.
    fn phrase(&self, ts: &[String]) -> bool {
        if ts.is_empty() || ts.iter().any(String::is_empty) {
            return false;
        }
        if let Some(seq) = &self.1 {
            return places(seq, ts).next().is_some();
        }
        // ponytail: terms sharing positions (overlapping alternatives) intersect position lists,
        // the phrase's length times the row's in the worst case
        let Some(first) = self.0.get(ts[0].as_str()) else { return false };
        let mut starts = first.clone();
        for (k, t) in ts.iter().enumerate().skip(1) {
            let Some(ps) = self.0.get(t.as_str()) else { return false };
            starts.retain(|&p| ps.binary_search(&(p + k as u32)).is_ok());
        }
        !starts.is_empty()
    }
}

/// A pattern ready to test terms against.
#[derive(Clone)]
pub(crate) struct Pattern {
    prefix: Cow<'static, [u8]>, // (its texts are `keyword`s: a term is compared with '' too)
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Prefix,
    Wildcard(Vec<u8>, Cow<'static, [u8]>), // the pattern from its first `*` or `?` to its last, and the text after that
    Fuzzy(Edits),
    Regex(regex_automata::meta::Regex),
    Range(Cow<'static, [u8]>, Option<Cow<'static, [u8]>>), // inclusive bounds, the upper one open if none
}

impl Pattern {
    /// Whether a regular expression may run on the backtracker, for tests of who it is compiled for.
    #[cfg(test)]
    pub(crate) fn backtracks(&self) -> bool {
        matches!(&self.kind, Kind::Regex(regex) if regex.get_config().get_backtrack())
    }

    /// What every matching term starts with: where they are in a sorted lexicon.
    pub(crate) fn prefix(&self) -> &[u8] {
        &self.prefix
    }

    pub(crate) fn matches(&mut self, term: &[u8]) -> bool {
        match &mut self.kind {
            Kind::Prefix => term.starts_with(&self.prefix),
            Kind::Wildcard(pattern, end) => {
                let middle = term.strip_prefix(&self.prefix[..]).and_then(|rest| rest.strip_suffix(&end[..]));
                middle.is_some_and(|middle| glob(pattern, middle))
            }
            // the distance first: it follows the terms as they come, so it must see each of them
            Kind::Fuzzy(edits) => edits.within(term) && term.starts_with(&self.prefix),
            Kind::Regex(regex) => regex.is_match(term),
            Kind::Range(lo, hi) => term >= &lo[..] && hi.as_ref().is_none_or(|hi| term <= &hi[..]),
        }
    }

    /// What `term` is to a walk of a sorted lexicon from `seek`, in order, over the terms that start
    /// with `prefix`: `matches` without asking again what the walk's order has shown.
    pub(crate) fn reach(&mut self, term: &[u8]) -> Reached {
        let hit = match &mut self.kind {
            Kind::Prefix => true,
            Kind::Wildcard(pattern, end) => {
                let rest = &term[self.prefix.len()..];
                (end.is_empty() || rest.ends_with(end)) && glob(pattern, &rest[..rest.len() - end.len()])
            }
            Kind::Fuzzy(edits) => edits.within(term),
            Kind::Regex(regex) => regex.is_match(term),
            Kind::Range(_, Some(hi)) if term > &hi[..] => return Reached::Past,
            Kind::Range(..) => true,
        };
        if hit { Reached::Match } else { Reached::Miss }
    }

    /// Where in a sorted lexicon the first term that can match is: the prefix, or a range's lower
    /// bound.
    pub(crate) fn seek(&self) -> &[u8] {
        match &self.kind {
            Kind::Range(lo, _) => lo,
            _ => &self.prefix,
        }
    }

    /// After a term that didn't match: how many of its leading bytes rule a term out, if reading
    /// it has just shown that some do. Every term starting with them can be skipped.
    pub(crate) fn dead(&self) -> Option<usize> {
        match &self.kind {
            Kind::Fuzzy(edits) if edits.died => Some(edits.bytes.len()),
            _ => None,
        }
    }
}

/// `Pattern::reach`'s answer.
pub(crate) enum Reached {
    Match,
    Miss,
    /// Past the last term that can match.
    Past,
}

/// Whether `text` is `pattern`, in which `*` stands for any run of characters and `?` for any one.
/// Both are UTF-8, compared as bytes: no byte of a longer character is a `*` or a `?`, and a
/// character that starts with the same byte as another is as long, so the two stay in step.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    // where the character after the one at `at` starts: past the bytes 10xxxxxx that continue it
    let next = |at: usize| (at + 1..text.len()).find(|&i| text[i] & 0xC0 != 0x80).unwrap_or(text.len());
    let (mut p, mut t) = (0, 0); // how much of the pattern is matched, by how much of the text
    let mut star = None; // where the pattern goes on after its last `*` so far, and where that `*` ends in the text
    loop {
        match (pattern.get(p), text.get(t)) {
            (Some(b'*'), _) => {
                p += 1;
                star = Some((p, t));
            }
            (Some(b'?'), Some(_)) => (p, t) = (p + 1, next(t)),
            (Some(want), Some(byte)) if want == byte => (p, t) = (p + 1, t + 1),
            (None, None) => return true,
            // A dead end: the last `*` takes one more character, and what follows it is tried again.
            _ => {
                let Some((after, end)) = star.filter(|&(_, end)| end < text.len()) else { return false };
                (p, t) = (after, next(end));
                star = Some((p, t));
            }
        }
    }
}

/// Tests terms for being within `max` edits of one term (any `max`).
///
/// The edit distances between a term's first i characters and the query's first j are kept in a row
/// per i, each needing only the row before it (two with transpositions). Row i holds only the
/// cells `j` within `max` of `i` (and within the query): the others are more than `max` edits away.
/// Once a row holds nothing within `max`, no term starting with those i characters can match. So
/// testing terms in sorted order costs little: the rows of the characters a term shares with the
/// last one are kept, and a term that starts with characters already found too far is refused
/// without being read. Cells are u32, added with saturation, so no distance wraps.
#[derive(Clone)]
struct Edits {
    term: Vec<char>,
    max: u32, // at most u32::MAX - 1, so `max + 1` (too far) fits
    transpositions: bool,
    // The last term tested, as far as it was read: its characters and their bytes.
    chars: Vec<char>,
    bytes: Vec<u8>,
    /// Row i's cells, for the query's first `lo(i) ..= hi(i)` characters, start at `starts[i]`.
    rows: Vec<u32>,
    starts: Vec<usize>,
    dead: bool, // the last row holds nothing within `max`
    died: bool, // ...which the term just tested is the one to have shown
}

/// Most cells a term's rows may take before it is tested alone, in three rows, instead of kept
/// for the terms after it (a long literal against a long term at a large distance).
pub(crate) const MAX_EDIT_CELLS: u64 = 1 << 22;

impl Edits {
    fn new(term: &str, max: u32, transpositions: bool) -> Edits {
        let term: Vec<char> = term.chars().collect();
        let max = max.min(u32::MAX - 1);
        let mut e = Edits { term, max, transpositions, chars: Vec::new(), bytes: Vec::new(), rows: Vec::new(), starts: vec![0], dead: false, died: false };
        // before any character, the query's first j characters are j insertions away
        let hi = e.hi(0);
        e.rows.extend((0..=hi).map(|j| j as u32));
        e
    }

    fn lo(&self, i: usize) -> usize {
        i.saturating_sub(self.max as usize)
    }

    fn hi(&self, i: usize) -> usize {
        self.term.len().min(i.saturating_add(self.max as usize))
    }

    /// Row i's cell for the query's first j characters (too far if the row doesn't hold it).
    fn get(&self, i: usize, j: usize) -> u32 {
        let (lo, hi) = (self.lo(i), self.hi(i));
        if j < lo || j > hi {
            return self.max + 1;
        }
        self.rows[self.starts[i] + j - lo]
    }

    /// Adds the row for one more character of the term being tested; false if it holds nothing
    /// within `max`.
    fn push(&mut self, c: char) -> bool {
        let far = self.max + 1;
        let i = self.chars.len() + 1;
        let (lo, hi) = (self.lo(i), self.hi(i));
        let at = self.rows.len();
        self.starts.push(at);
        let mut alive = false;
        for j in lo..=hi.max(lo) {
            if j > hi {
                break; // past the query: an empty row
            }
            let cell = match j {
                0 => (i as u64).min(far as u64) as u32,
                _ => {
                    let mut edits = self.get(i - 1, j - 1).saturating_add((c != self.term[j - 1]) as u32); // `c` replaces, or is, the query's
                    edits = edits.min(self.get(i - 1, j).saturating_add(1)); // `c` is one too many
                    if j > lo {
                        edits = edits.min(self.rows[at + j - 1 - lo].saturating_add(1)); // the query's character is missing
                    }
                    if self.transpositions && i > 1 && j > 1 && c == self.term[j - 2] && self.chars[i - 2] == self.term[j - 1] {
                        edits = edits.min(self.get(i - 2, j - 2).saturating_add(1)); // the last two are swapped
                    }
                    edits.min(far)
                }
            };
            alive |= cell < far;
            self.rows.push(cell);
        }
        self.chars.push(c);
        self.bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        alive
    }

    fn within(&mut self, term: &[u8]) -> bool {
        self.died = false;
        if self.dead && term.starts_with(&self.bytes) {
            return false;
        }
        // a term of ASCII, as most are, has a character a byte: nothing to check or decode
        let text = match term.is_ascii() {
            true => None,
            false => match std::str::from_utf8(term) {
                Ok(text) => Some(text),
                Err(_) => return false,
            },
        };
        // by length alone: a term that many characters longer or shorter is too far, and any term
        // is within the longer length of the two
        let (n, m) = (self.term.len(), text.map_or(term.len(), |t| t.chars().count()));
        if n.abs_diff(m) > self.max as usize {
            return false;
        }
        if self.max as usize >= n.max(m) {
            return true;
        }
        let shared = term.iter().zip(&self.bytes).take_while(|(a, b)| a == b).count();
        // Keep the rows of the whole characters among the shared bytes; read the rest.
        let (mut keep, mut at) = if self.bytes.len() == self.chars.len() { (shared, shared) } else { (0, 0) };
        while keep < self.chars.len() && at + self.chars[keep].len_utf8() <= shared {
            at += self.chars[keep].len_utf8();
            keep += 1;
        }
        // every row is at most the band's width (the last row's may be narrower: fixes-fr2 F2)
        let width = (n as u64 + 1).min(2 * u64::from(self.max) + 1);
        if width * (m as u64 + 1) > MAX_EDIT_CELLS {
            return std::str::from_utf8(term).is_ok_and(|text| self.alone(text)); // ponytail: no reuse for huge rows; the work stays n·m
        }
        self.chars.truncate(keep);
        self.bytes.truncate(at);
        self.rows.truncate(self.starts[keep + 1..].first().copied().unwrap_or(self.rows.len()));
        self.starts.truncate(keep + 1);
        self.dead = false;
        let alive = match text {
            None => term[at..].iter().all(|&b| self.push(b as char)),
            Some(text) => text[at..].chars().all(|c| self.push(c)),
        };
        if !alive {
            (self.dead, self.died) = (true, true);
            return false;
        }
        self.get(m, n) <= self.max
    }

    /// The distance test for one term without keeping its rows: three full rows.
    fn alone(&self, text: &str) -> bool {
        let n = self.term.len();
        let (far, mut before, mut last): (u32, Vec<u32>, Vec<u32>) = (self.max + 1, vec![self.max + 1; n + 1], (0..=n as u32).collect());
        let mut prev = None;
        let mut row = vec![far; n + 1];
        for (i, c) in text.chars().enumerate().map(|(i, c)| (i + 1, c)) {
            row.iter_mut().for_each(|x| *x = far);
            row[0] = (i as u64).min(far as u64) as u32;
            for j in 1..=n {
                let mut e = last[j - 1].saturating_add((c != self.term[j - 1]) as u32).min(last[j].saturating_add(1)).min(row[j - 1].saturating_add(1));
                if self.transpositions && i > 1 && j > 1 && c == self.term[j - 2] && prev == Some(self.term[j - 1]) {
                    e = e.min(before[j - 2].saturating_add(1));
                }
                row[j] = e.min(far);
            }
            if row.iter().all(|&x| x >= far) {
                return false;
            }
            std::mem::swap(&mut before, &mut last); // three rows, reused
            std::mem::swap(&mut last, &mut row);
            prev = Some(c);
        }
        last[n] <= self.max
    }
}

/// Numbers a span's slots 0, 1, 2... in the order `Span::compile` asks (`Span::slot_queries`).
fn counter() -> impl FnMut(&Query) -> usize {
    let mut n = 0;
    move |_| {
        n += 1;
        n - 1
    }
}

/// `e` pointing at `src` of the query text, if it points nowhere yet.
fn at_span(mut e: io::Error, src: &Option<std::ops::Range<usize>>) -> io::Error {
    if let Some(Diagnostic::Refused { span, .. }) = e.get_mut().and_then(|e| e.downcast_mut::<Diagnostic>()) {
        if span.is_none() {
            *span = src.clone();
        }
    }
    e
}

/// Where `phrase` starts in `row`, in order, overlapping places too; nowhere if it is empty.
/// This is Knuth-Morris-Pratt: it costs the row's length plus the phrase's, even when both repeat
/// one word, where comparing the phrase at every place would cost their product.
pub(crate) fn places<'a, S: AsRef<str>>(row: &'a [S], phrase: &'a [String]) -> impl Iterator<Item = usize> + 'a {
    // border[i]: the length of the longest proper prefix of phrase[..=i] that also ends it
    let mut border = vec![0; phrase.len()];
    let mut k = 0;
    for i in 1..phrase.len() {
        while k > 0 && phrase[i] != phrase[k] {
            k = border[k - 1];
        }
        k += (phrase[i] == phrase[k]) as usize;
        border[i] = k;
    }
    // k: the longest start of the phrase that the words read so far end with
    let mut k = 0;
    row.iter().enumerate().filter_map(move |(i, word)| {
        let word = word.as_ref();
        while k > 0 && (k == phrase.len() || phrase[k] != word) {
            k = border[k - 1];
        }
        k += (phrase.get(k).is_some_and(|p| p == word)) as usize;
        (k > 0 && k == phrase.len()).then(|| i + 1 - k)
    })
}

/// Recursive descent; each rule returns None for a part that analyzed to nothing.
struct Parser<'a> {
    toks: Vec<Tok<'a>>,
    pos: usize,
    analyzer: &'a Analyzer,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<Tok<'a>> {
        self.toks.get(self.pos).copied()
    }

    fn deeper(&mut self) -> io::Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(crate::refuse("query-too-deep", format!("query nested deeper than {MAX_DEPTH}")));
        }
        Ok(())
    }

    /// or := and (["OR"] and)*
    fn or(&mut self) -> io::Result<Option<Query>> {
        let mut kids = Vec::new();
        while !matches!(self.peek(), None | Some(Tok::Close)) {
            kids.extend(self.and()?);
            if self.peek() == Some(Tok::Or) {
                self.pos += 1;
                if matches!(self.peek(), None | Some(Tok::Close)) {
                    return Err(bad_input("OR needs something after it"));
                }
            }
        }
        // "a b -c": a negation among ORed parts excludes from all of them (Lucene, websearch_to_tsquery)
        let (nots, pos): (Vec<_>, Vec<_>) = kids.into_iter().partition(|q| matches!(q, Query::Not(_)));
        if nots.is_empty() || pos.is_empty() {
            return Ok(join(pos.into_iter().chain(nots).collect(), Query::Or));
        }
        Ok(join(join(pos, Query::Or).into_iter().chain(nots).collect(), Query::And))
    }

    /// and := unary ("AND" unary)*
    fn and(&mut self) -> io::Result<Option<Query>> {
        let mut kids: Vec<Query> = self.unary()?.into_iter().collect();
        while self.peek() == Some(Tok::And) {
            self.pos += 1;
            kids.extend(self.unary()?);
        }
        Ok(join(kids, Query::And))
    }

    /// unary := "NOT" unary | "-" atom | atom   ("-word" is "-" then "word")
    fn unary(&mut self) -> io::Result<Option<Query>> {
        match self.peek() {
            Some(Tok::Not) => {
                self.pos += 1;
                self.deeper()?;
                let q = self.unary()?;
                self.depth -= 1;
                Ok(q.map(|q| Query::Not(Box::new(q))))
            }
            Some(Tok::Word(w)) if w.len() > 1 && w.starts_with('-') => {
                self.pos += 1;
                Ok(self.word(&w[1..]).map(|q| Query::Not(Box::new(q))))
            }
            Some(Tok::Word("-")) => {
                // a lone '-' negates what follows: "-(a OR b)", "- a"
                self.pos += 1;
                self.deeper()?;
                let q = self.atom()?;
                self.depth -= 1;
                Ok(q.map(|q| Query::Not(Box::new(q))))
            }
            _ => self.atom(),
        }
    }

    /// atom := "(" or ")" | word | phrase
    fn atom(&mut self) -> io::Result<Option<Query>> {
        match self.peek() {
            Some(Tok::Open) => {
                self.pos += 1;
                self.deeper()?;
                let q = self.or()?;
                if self.peek() != Some(Tok::Close) {
                    return Err(bad_input("unbalanced '(' in query"));
                }
                self.pos += 1;
                self.depth -= 1;
                Ok(q)
            }
            Some(Tok::Word(w)) => {
                self.pos += 1;
                Ok(self.word(w))
            }
            Some(Tok::Phrase(text)) => {
                self.pos += 1;
                let mut terms = self.analyzer.terms(text);
                Ok(match terms.len() {
                    0 => None,
                    1 => terms.pop().map(Query::Term),
                    _ => Some(Query::Phrase(terms)),
                })
            }
            _ => Err(bad_input("query expects a word, a phrase or '(' here")),
        }
    }

    /// A word: a pattern if it is written as one, else its terms ANDed. Which pattern is read from
    /// the word as typed; only then does its text get the analyzer's lowercasing and folding, which
    /// must not add syntax: a fullwidth `？` (as Chinese and Japanese text is typed) folds to `?`.
    fn word(&self, w: &str) -> Option<Query> {
        let a = self.analyzer;
        if let Some(mut regex) = w.strip_prefix('/').and_then(|w| w.strip_suffix('/')) {
            // a backslash and the character after it are kept as typed: `\D` must not turn into `\d`
            let mut text = String::new();
            while let Some(at) = regex.find('\\') {
                let end = at + 1 + regex[at + 1..].chars().next().map_or(0, char::len_utf8);
                text += &self.regex_text(&regex[..at]);
                text += &regex[at..end];
                regex = &regex[end..];
            }
            return Some(Query::Regex(text + &self.regex_text(regex)));
        }
        if let Some(start) = w.strip_suffix('*').filter(|start| !start.contains(['*', '?'])) {
            return Some(Query::Prefix(a.normalize(start)));
        }
        if w.contains(['*', '?']) {
            // Each run between wildcards normalized alone. One that would fold to a `*` or `?` holds a
            // character no term has, as no term has those either: kept as typed, it still matches none.
            let mut pattern = String::new();
            for run in w.split_inclusive(['*', '?']) {
                let text = run.trim_end_matches(['*', '?']);
                let folded = a.normalize(text);
                pattern += if folded.contains(['*', '?']) { text } else { &folded };
                pattern += &run[text.len()..];
            }
            return Some(Query::Wildcard(pattern));
        }
        // "word~" and "word~2"; any other number is refused by `check`
        let fuzzy = w.rsplit_once('~').filter(|(_, edits)| edits.bytes().all(|b| b.is_ascii_digit()));
        if let Some((term, edits)) = fuzzy.map(|(term, edits)| (a.normalize(term), edits)).filter(|(term, _)| !term.is_empty()) {
            let distance = if edits.is_empty() { 1 } else { edits.parse().unwrap_or(u32::MAX) };
            return Some(Query::Fuzzy { term, distance, prefix: 0, transpositions: true });
        }
        join(a.terms(w).into_iter().map(Query::Term).collect(), Query::And)
    }

    /// Regex text normalized as the analyzer normalizes a term, except that what a character folds
    /// to is escaped: in `/どこ？/` the `？` is a character to match, not the `?` it folds to.
    fn regex_text(&self, text: &str) -> String {
        if !self.analyzer.folds() {
            return text.into();
        }
        let mut out = String::new();
        // lowercased whole, as the analyzer lowercases a word: a final `Σ` becomes `ς`
        for c in self.analyzer.lower(text).chars() {
            if c.is_ascii() {
                out.push(c);
                continue;
            }
            for f in self.analyzer.normalize(c.encode_utf8(&mut [0; 4])).chars() {
                if regex_syntax::is_meta_character(f) || f == ' ' {
                    out.push('\\'); // `\ ` is a space even where `(?x)` ignores spaces
                }
                out.push(f);
            }
        }
        out
    }
}

/// None for no parts, the part itself for one, `kind` of them for more.
fn join(mut kids: Vec<Query>, kind: fn(Vec<Query>) -> Query) -> Option<Query> {
    match kids.len() {
        0 => None,
        1 => kids.pop(),
        _ => Some(kind(kids)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Foundation revision 5: weights add over a term's scoring occurrences.
    #[test]
    fn additive_weights() {
        let t = |w: &str| Query::Term(w.into());
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let q = Query::Boost(Box::new(Query::Phrase(words("to be or not to be"))), 2.0);
        assert_eq!(q.positive_weighted(), vec![("to", 4.0), ("be", 4.0), ("or", 2.0), ("not", 2.0)]);
        let q = Query::Or(vec![Query::Boost(Box::new(Query::Phrase(words("craft beer"))), 3.0), Query::And(vec![t("craft"), t("beer")])]);
        assert_eq!(q.positive_weighted(), vec![("craft", 4.0), ("beer", 4.0)]);
        assert_eq!(Query::Or(vec![t("apple"), t("apple")]).positive_weighted(), vec![("apple", 2.0)]);
        // a negated occurrence doesn't score
        let q = Query::And(vec![t("a"), Query::Not(Box::new(t("a")))]);
        assert_eq!(q.positive_weighted(), vec![("a", 1.0)]);
        // past the in-place lookup: 40 terms, each twice
        let many: Vec<Query> = (0..80).map(|i| t(&format!("w{}", i % 40))).collect();
        assert!(Query::Or(many).positive_weighted().iter().all(|&(_, w)| w == 2.0));
    }
    use Query::*;

    fn t(s: &str) -> Query {
        Term(s.into())
    }
    fn p(s: &str) -> Query {
        Query::parse(&Analyzer::default(), s).unwrap()
    }

    #[test]
    fn parses_and_matches_phrases() {
        let ph = |ws: &[&str]| Phrase(ws.iter().map(|w| w.to_string()).collect());
        assert_eq!(p("\"new york\""), ph(&["new", "york"]));
        assert_eq!(p("\"New  York!\" city"), Or(vec![ph(&["new", "york"]), t("city")]));
        assert_eq!(p("a AND -\"b c\""), And(vec![t("a"), Not(Box::new(ph(&["b", "c"])))]));
        assert_eq!(p("\"solo\""), t("solo"));
        assert_eq!(p("\"\" a"), t("a"));
        assert_eq!(p("\"open to the end"), ph(&["open", "to", "the", "end"]));
        let row: Vec<String> = "to be or not to be".split(' ').map(String::from).collect();
        for (q, want) in [("\"to be\"", true), ("\"not to be\"", true), ("\"be to\"", false), ("\"be or not to be that\"", false), ("\"or not\" AND -\"be be\"", true)] {
            assert_eq!(Query::parse(&Analyzer::whitespace(), q).unwrap().matches(&row), want, "{q}");
        }
        assert!(!Phrase(vec![]).matches(&row));
    }

    #[test]
    fn places_are_where_a_phrase_starts() {
        // three words only, so that places overlap and near misses abound
        let mut s = 7u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut words = |most: u64| {
            let n = next() % most;
            (0..n).map(|_| ["a", "b", "c"][(next() % 3) as usize].to_string()).collect::<Vec<_>>()
        };
        for _ in 0..5_000 {
            let (row, phrase) = (words(40), words(7));
            let want: Vec<usize> = (0..row.len()).filter(|&i| !phrase.is_empty() && row[i..].starts_with(&phrase)).collect();
            assert_eq!(places(&row, &phrase).collect::<Vec<_>>(), want, "{phrase:?} in {row:?}");
        }
    }

    #[test]
    fn parses_the_grammar() {
        assert_eq!(p("a b"), Or(vec![t("a"), t("b")]));
        assert_eq!(p("a AND b c"), Or(vec![And(vec![t("a"), t("b")]), t("c")]));
        assert_eq!(p("a AND (b OR c) AND NOT d"), And(vec![t("a"), Or(vec![t("b"), t("c")]), Not(Box::new(t("d")))]));
        assert_eq!(p("a AND -b"), And(vec![t("a"), Not(Box::new(t("b")))]));
        // negations among ORed parts exclude from all of them, as in Lucene and websearch_to_tsquery
        let not = |s| Not(Box::new(t(s)));
        assert_eq!(p("a -b"), And(vec![t("a"), not("b")]));
        assert_eq!(p("-b a"), And(vec![t("a"), not("b")]));
        assert_eq!(p("a b -c"), And(vec![Or(vec![t("a"), t("b")]), not("c")]));
        assert_eq!(p("a OR NOT b"), And(vec![t("a"), not("b")]));
        assert_eq!(p("x AND (a -b)"), And(vec![t("x"), And(vec![t("a"), not("b")])]));
        assert_eq!(p("a AND b -c"), And(vec![And(vec![t("a"), t("b")]), not("c")]));
        for bad in ["-a -b", "(-a) OR (-b)"] {
            assert_eq!(Query::parse(&Analyzer::default(), bad).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
        // built in code, an Or holding a Not is still refused: only the text syntax rewrites it
        assert!(Or(vec![t("a"), not("b")]).check().is_err());
        assert_eq!(p("Wi-Fi"), And(vec![t("wi"), t("fi")]));
        let excl = |kid| And(vec![t("cat"), Not(Box::new(kid))]);
        assert_eq!(p("cat AND -(dog OR fish)"), excl(Or(vec![t("dog"), t("fish")])));
        assert_eq!(p("cat AND - dog"), excl(t("dog")));
        assert_eq!(Query::parse(&Analyzer::default(), "cat AND -").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // the README's examples
        assert!(Query::parse(&Analyzer::default(), "fox AND (quick OR fast) AND -slow").is_ok());
        assert!(Query::parse(&Analyzer::default(), "new AND york AND -city").is_ok());
        assert_eq!(p("cat AND -wi-fi"), And(vec![t("cat"), Not(Box::new(And(vec![t("wi"), t("fi")])))]));
    }

    #[test]
    fn parse_edge_cases() {
        let en = "standard stop=english".parse::<Analyzer>().unwrap();
        assert_eq!(Query::parse(&en, "the AND cat").unwrap(), t("cat"));
        assert_eq!(Query::parse(&en, "").unwrap(), Or(vec![]));
        assert_eq!(Query::parse(&en, "the of !!!").unwrap(), Or(vec![]));
        assert_eq!(Query::parse(&en, "cat AND NOT the").unwrap(), t("cat"));
        for bad in ["(a", "a)", "a AND", "OR a", "NOT cat", "-cat", "cat OR"] {
            assert_eq!(Query::parse(&en, bad).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    #[test]
    fn query_words_split_like_the_analyzer() {
        // the whitespace analyzer splits on a no-break space, so query text does too
        let ws = Analyzer::whitespace();
        assert_eq!(Query::parse(&ws, "foo\u{a0}bar baz").unwrap(), Or(vec![t("foo"), t("bar"), t("baz")]));
        assert!(Query::parse(&ws, "foo\u{a0}bar").unwrap().matches(&ws.terms("foo\u{a0}bar")));
        // the standard analyzer splits on any Unicode space, so query words do too (ideographic space)
        assert_eq!(p("Tokyo\u{3000}Osaka"), Or(vec![t("tokyo"), t("osaka")]));
    }

    #[test]
    fn huge_queries_take_linear_time() {
        let words: Vec<String> = (0..100_000).map(|i| format!("w{i}")).collect();
        let q = Or(words.iter().map(|w| t(w)).chain([And(vec![t("w1"), Not(Box::new(t("x")))])]).collect());
        let start = std::time::Instant::now();
        assert_eq!(q.positive_terms().len(), 100_000);
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn long_words_split_in_linear_time() {
        // A word of 600 KB without spaces splits into 300,000 tokens at its parentheses. In the last
        // two, many tokens start with a `/` as a regex would, and a megabyte without one follows.
        let (start, tail) = (std::time::Instant::now(), "a".repeat(1_000_000));
        for text in ["(".repeat(300_000), "a)".repeat(300_000), "/(".repeat(150_000) + &tail, "-/(".repeat(100_000) + &tail] {
            assert_eq!(Query::parse(&Analyzer::whitespace(), &text).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(1), "{:?}", start.elapsed());
    }

    #[test]
    fn deep_nesting_is_refused() {
        let a = Analyzer::default();
        assert!(Query::parse(&a, &format!("{}a{}", "(".repeat(64), ")".repeat(64))).is_ok());
        assert_eq!(Query::parse(&a, &"(".repeat(10_000)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut q = t("a");
        for _ in 0..100 {
            q = And(vec![q, t("b")]);
        }
        assert!(q.check().is_err());
    }

    #[test]
    fn matches_rows() {
        let row = |s: &str| Analyzer::whitespace().terms(s);
        let q = And(vec![t("a"), Or(vec![t("b"), t("c")]), Not(Box::new(t("d")))]);
        assert!(q.matches(&row("a c")));
        assert!(!q.matches(&row("a c d")));
        assert!(!q.matches(&row("a")));
        assert!(!Or(vec![]).matches(&row("a")));
        assert_eq!(Query::words(&["x", "y", "x"], true), And(vec![t("x"), t("y"), t("x")]));
        assert_eq!(And(vec![t("x"), t("b"), t("x"), Not(Box::new(t("y")))]).positive_terms(), ["x", "b"]);
    }

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }
    fn fuzzy(term: &str, distance: u32, prefix: u32, transpositions: bool) -> Query {
        Query::Fuzzy { term: term.into(), distance, prefix, transpositions }
    }
    /// Whether the pattern `q` matches `term`.
    fn hits(q: &Query, term: &str) -> bool {
        q.pattern().unwrap().expect("a pattern").matches(term.as_bytes())
    }
    /// Every string of up to `max` characters of `alphabet`.
    fn strings(alphabet: &[char], max: usize) -> Vec<String> {
        let (mut all, mut from) = (vec![String::new()], 0);
        for _ in 0..max {
            let upto = all.len();
            for i in from..upto {
                all.extend(alphabet.iter().map(|&c| format!("{}{c}", all[i])).collect::<Vec<_>>());
            }
            from = upto;
        }
        all
    }

    #[test]
    fn wildcards() {
        for (pattern, text, want) in [
            ("", "", true),
            ("", "a", false),
            ("*", "", true),
            ("*", "abc", true),
            ("?", "", false),
            ("?", "a", true),
            ("?", "ab", false),
            ("abc", "abc", true),
            ("abc", "abcd", false),
            ("a*b", "ab", true),
            ("a*b", "axxb", true),
            ("a*b", "abx", false),
            ("a*b", "b", false),
            ("a**b", "ab", true),
            ("ab*ab", "ab", false),
            ("ab*ab", "abab", true),
            ("*ation", "nation", true),
            ("*ation", "nations", false),
            ("*a*a*", "banana", true),
            ("*a*a*a*a*", "banana", false),
            ("b?n*a", "banana", true),
            ("b?n*a", "bnana", false),
            // a character is one `?` however many bytes it takes
            ("caf?", "café", true),
            ("caf??", "café", false),
            ("*é", "café", true),
            ("?*?", "é", false),
            ("?*?", "éé", true),
        ] {
            assert_eq!(hits(&Wildcard(pattern.into()), text), want, "{pattern:?} on {text:?}");
        }
        // every short pattern on every short text, against trying every way to match
        let texts = strings(&['a', 'é', 'è'], 4); // the last two start with the same byte
        for pattern in strings(&['a', 'é', '*', '?'], 4) {
            for text in &texts {
                let want = crate::tests::wild(&chars(&pattern), &chars(text));
                assert_eq!(hits(&Wildcard(pattern.clone()), text), want, "{pattern:?} on {text:?}");
            }
        }
        // terms are looked up by what comes before the first wildcard
        for (pattern, start) in [("inter*al", "inter"), ("in?er*", "in"), ("*ation", ""), ("abc", "abc")] {
            assert_eq!(Wildcard(pattern.into()).pattern().unwrap().unwrap().prefix(), start.as_bytes(), "{pattern}");
        }
        // Matching can take the pattern's length times the term's: so a long pattern is refused, and
        // the longest allowed is quick enough on a long term (a megabyte, as a base64 blob makes).
        let (long, start) = ("a".repeat(1_000_000), std::time::Instant::now());
        let many = |end: &str| Wildcard(format!("*{}{end}", "?".repeat(MAX_WILDCARD - 3)));
        assert!(!hits(&many("b*"), &long) && hits(&many("a"), &long) && !hits(&many("*b"), &long));
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
        assert!(Wildcard("é".repeat(MAX_WILDCARD)).check().is_ok());
        assert_eq!(Wildcard("é".repeat(MAX_WILDCARD + 1)).check().unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn edit_distances() {
        // a character replaced, inserted, removed; none; two; a term of none
        let apart = [("color", "colon", 1), ("color", "colour", 1), ("colour", "color", 1), ("color", "color", 0)];
        for (term, other, distance) in apart.into_iter().chain([("color", "colours", 2), ("", "ab", 2), ("ab", "", 2)]) {
            for (max, swaps) in [(1, false), (1, true), (2, false), (2, true)] {
                assert_eq!(hits(&fuzzy(term, max, 0, swaps), other), distance <= max, "{term} {other} {max}");
            }
        }
        // two neighbours swapped are one edit with transpositions, two without
        assert!(hits(&fuzzy("form", 1, 0, true), "from") && !hits(&fuzzy("form", 1, 0, false), "from"));
        assert!(hits(&fuzzy("form", 2, 0, false), "from"));
        assert!(hits(&fuzzy("abcd", 2, 0, true), "badc") && !hits(&fuzzy("abcd", 2, 0, false), "badc"));
        // ...unless one of them is edited again: three edits, where Damerau's distance says two
        assert!(!hits(&fuzzy("ca", 2, 0, true), "abc"));
        // a locked prefix must be the same; one longer than the term locks all of it
        assert!(hits(&fuzzy("color", 1, 0, true), "dolor") && !hits(&fuzzy("color", 1, 1, true), "dolor"));
        for locked in [1, 4, 5, 9] {
            let q = fuzzy("color", 1, locked, true);
            assert!(hits(&q, "colors") && hits(&q, "color") && hits(&q, "colon") == (locked < 5), "{locked}");
        }
        // characters, not bytes: an accent is one edit, and a locked prefix counts characters
        assert!(hits(&fuzzy("café", 1, 0, true), "cafe") && hits(&fuzzy("naive", 1, 0, true), "naïve"));
        assert!(hits(&fuzzy("日本語", 1, 0, true), "日本") && !hits(&fuzzy("日本語", 1, 0, true), "日"));
        assert!(hits(&fuzzy("éa", 1, 0, true), "aé") && hits(&fuzzy("éab", 1, 1, true), "éb"));
        assert!(!hits(&fuzzy("éab", 1, 1, true), "eab") && hits(&fuzzy("éab", 1, 0, true), "eab"));
        for bad in ["color~0", "color~3", "color~255", "color~99999999999"] {
            assert_eq!(Query::parse(&Analyzer::whitespace(), bad).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
        assert!(hits(&fuzzy("color", 0, 0, true), "color") && !hits(&fuzzy("color", 0, 0, true), "colon"));
        assert!(hits(&fuzzy("color", 3, 0, false), "cl") && !hits(&fuzzy("color", 3, 0, false), "c"));
    }

    /// One matcher given many terms, in order or not, agrees with the textbook distance on each;
    /// and no term matches that starts with what it says rules a term out.
    #[test]
    fn a_fuzzy_matcher_follows_its_terms() {
        let letters = ['a', 'é', 'è']; // the last two start with the same byte, which terms may share
        let mut sorted = strings(&letters, 5);
        sorted.sort_unstable();
        let mut shuffled = sorted.clone();
        shuffled.sort_by_key(|s| s.bytes().fold(7u64, |h, b| (h ^ b as u64).wrapping_mul(0x9E3779B97F4A7C15)));
        let (mut tested, mut ruled_out) = (0, 0);
        for term in strings(&letters, 4).iter().step_by(5) {
            // (edits allowed, swaps count as one, characters locked)
            let cases = [(1, false, 0), (1, true, 0), (2, false, 0), (2, true, 0), (1, true, 1), (2, true, 2), (2, false, 9)];
            for (max, swaps, locked) in cases {
                let q = fuzzy(term, max as u32, locked as u32, swaps);
                let term = chars(term);
                let near = |other: &str| {
                    let other = chars(other);
                    other.starts_with(&term[..term.len().min(locked)]) && crate::tests::edits(&term, &other, swaps) <= max
                };
                let want: Vec<bool> = sorted.iter().map(|other| near(other)).collect();
                for order in [&sorted, &shuffled] {
                    let mut m = q.pattern().unwrap().unwrap();
                    for other in order {
                        assert_eq!(m.matches(other.as_bytes()), near(other), "{q:?} on {other:?}");
                        tested += 1;
                        let Some(n) = m.dead() else { continue };
                        // the terms that start with those bytes are a run of the sorted ones
                        let out = &other.as_bytes()[..n];
                        let from = sorted.partition_point(|s| s.as_bytes() < out);
                        let run = sorted[from..].iter().take_while(|s| s.as_bytes().starts_with(out)).count();
                        assert!(run > 0 && want[from..from + run].iter().all(|w| !w), "{q:?} rules out {out:?}");
                        ruled_out += 1;
                    }
                }
            }
        }
        assert!(tested > 100_000 && ruled_out > 10_000, "{tested} {ruled_out}");
    }

    /// A term that isn't UTF-8 (a corrupt lexicon's) matches nothing, and the terms after it are
    /// tested as if it hadn't come.
    #[test]
    fn a_fuzzy_matcher_refuses_what_is_not_text() {
        for max in [1, 9] {
            let mut m = fuzzy("abcd", max, 0, true).pattern().unwrap().unwrap();
            let terms: [(&[u8], bool); 10] = [(b"abcd", true), (b"abc\xff", false), (b"abce", true), (b"\xc3", false), (b"zzzz", max == 9), (b"zzz\xff", false), (b"zzzz", max == 9), ("abcé".as_bytes(), true), (b"abc\xc3", false), (b"abcd", true)];
            for (term, near) in terms {
                assert_eq!(m.matches(term), near, "{term:?} within {max}");
            }
        }
    }

    /// Any distance and locked prefix, through one pattern over sorted terms (the incremental
    /// path) and over shuffled ones: the textbook distance, with no cell wrapping.
    #[test]
    fn fuzzy_any_distance() {
        let letters = ['a', 'b', 'é'];
        let mut sorted = strings(&letters, 5);
        sorted.push("ab".repeat(1500)); // 3,000 characters
        sorted.push("é".repeat(1500));
        sorted.sort_unstable();
        let mut shuffled = sorted.clone();
        shuffled.sort_by_key(|s| s.bytes().fold(7u64, |h, b| (h ^ b as u64).wrapping_mul(0x9E3779B97F4A7C15)));
        let literals = ["", "a", "ab", "abé", "babab", &"ab".repeat(128)];
        for literal in literals {
            let n = literal.chars().count() as u32;
            for max in [0, 1, 2, 3, 254, 255, 2692, 10_000, u32::MAX] {
                for locked in [0, n, n + 1, u32::MAX] {
                    for swaps in [false, true] {
                        let q = fuzzy(literal, max, locked, swaps);
                        let lit = chars(literal);
                        let near = |other: &str| {
                            let other = chars(other);
                            let lock = lit.len().min(locked as usize);
                            other.starts_with(&lit[..lock]) && crate::tests::edits(&lit, &other, swaps) <= max as usize
                        };
                        for order in [&sorted, &shuffled] {
                            let mut m = q.pattern().unwrap().unwrap();
                            for other in order.iter().filter(|o| o.len() < 100 || literal.len() > 100 || max > 2) {
                                assert_eq!(m.matches(other.as_bytes()), near(other), "{literal:.20} ~{locked}:{max} {swaps} on {other:.20}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// u8 cells would wrap here: 256 characters at distance 254 from "bb" are not within it.
    #[test]
    fn fuzzy_no_wrap() {
        assert!(!hits(&fuzzy(&"a".repeat(256), 254, 0, false), "bb"));
        assert!(hits(&fuzzy(&"a".repeat(256), 256, 0, false), "bb"));
        assert!(!hits(&fuzzy(&"a".repeat(256), 255, 0, false), "bb"));
        assert!(hits(&fuzzy("abc", 0, 0, false), "abc") && !hits(&fuzzy("abc", 0, 0, false), "abd"));
        // rows too large to keep: a term tested alone, in three rows
        let lit: String = (0..256).map(|i| if i % 3 == 0 { 'b' } else { 'a' }).collect();
        for (len, max) in [(17_200, 17_000), (17_200, 16_950), (17_300, 17_100)] {
            let other: String = (0..len).map(|i| if i % 5 == 0 { 'b' } else { 'a' }).collect();
            let want = crate::tests::edits(&chars(&lit), &chars(&other), false) <= max as usize;
            assert_eq!(hits(&fuzzy(&lit, max, 0, false), &other), want, "{len} {max}");
        }
    }

    #[test]
    fn regexes_match_whole_terms() {
        let re = |pattern: &str| Regex(pattern.into());
        // the whole term, by whichever alternative does it
        assert!(hits(&re("a|ab"), "ab") && !hits(&re("a|ab"), "abc") && !hits(&re("b"), "ab"));
        assert!(hits(&re(""), "") && !hits(&re(""), "a"));
        assert!(hits(&re("colou?r"), "color") && hits(&re("colou?r"), "colour") && !hits(&re("colou?r"), "colours"));
        // the anchors hold though the pattern ends in a comment, and can't be broken out of
        let commented = re("(?x) colo u? r  # either spelling");
        assert!(hits(&commented, "colour") && !hits(&commented, "colours"));
        for bad in ["(", "a)|(b", "a{2,1}", r"\p{Nope}", r"(?-u:\xFF)"] {
            assert_eq!(re(bad).check().unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
        // terms are looked up by what every match starts with: nothing, if matches start differently
        let prefix = |pattern: &str| re(pattern).pattern().unwrap().unwrap().prefix().to_vec();
        assert_eq!((prefix("colou?r.*"), prefix("abc|abd")), (b"colo".to_vec(), b"ab".to_vec()));
        for none in ["ab.*|cd.*", "a?bc", ".*abc", "(?i)abc", "[a-c]x", ""] {
            assert_eq!(prefix(none), b"", "{none}");
        }
    }

    /// fixes-fr9: a search runs a regular expression on every engine the `regex` crate would, the
    /// backtracker among them, so no search gets slower for a highlight's limit; a highlight's has no
    /// backtracker. A search's is what `pattern` (the scan over an index's terms) and `matcher` (a
    /// host's recheck of a row) build. Neither compiles a group.
    #[test]
    fn a_search_keeps_every_engine() {
        let q = Regex(r"\b(\w+)e\b".into());
        let no_group = |p: &Pattern| matches!(&p.kind, Kind::Regex(regex) if matches!(regex.get_config().get_which_captures(), regex_automata::nfa::thompson::WhichCaptures::None));
        let (search, highlight) = (q.pattern().unwrap().unwrap(), q.pattern_for(For::Highlight).unwrap().unwrap());
        assert!(search.backtracks() && !highlight.backtracks());
        assert!(no_group(&search) && no_group(&highlight));
        assert!(q.matcher().unwrap().patterns.iter().all(Pattern::backtracks));
        assert!(!q.matcher_for(For::Highlight).unwrap().patterns.iter().any(Pattern::backtracks));
    }

    /// fixes-fr9: a query's regular expression, compiled for a search and for a highlight, matches the
    /// terms it matched when the `regex` crate ran it: ordinary ones, groups (with flags, nested,
    /// repeated), word boundaries, long alternations, a DFA of many states and 500 groups, over every
    /// string of up to 4 of six characters and words made of longer pieces, ASCII and past it.
    #[test]
    fn regular_expressions_match_as_the_regex_crate_does() {
        let alternation = (0..200).map(|i| format!("foo{i}|bar{}é", i * 3)).collect::<Vec<_>>().join("|");
        let groups = format!(r"{}|\b\w{{50}}\b", "(a)".repeat(500));
        let patterns = [
            r"\w+", "foo.*bar", "[a-z]{3,8}", alternation.as_str(), groups.as_str(), "", ".*", "a|ab", "(a|ab)(b|1é)?", "((a)(b)?)+", "(?i)(A)É*", "(?x) a  b?", "[^a]+", ".*b", r"\d+|\p{Thai}+", "a{2,4}", r"\b\w+\b", r"\b(a|é)+\b.*",
            r"\B..\B", r"(?-u:\w)+", r"(?s-u:[\x00-\x7F])*", "[ab]*a[ab]{10}", "(?:foo|bar|é)*", "(?P<x>foo)(?P<y>.)(bar)",
        ];
        let mut terms = strings(&['a', 'b', 'é', 'ก', '1', '-'], 4);
        let pieces = ["foo", "bar", "7", "é", "ก", "_", "ab"];
        let mut r = 0x9E37_79B9_7F4A_7C15u64;
        terms.extend((0..4000).map(|i| {
            (0..1 + i % 40).map(|_| {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                pieces[(r % 7) as usize]
            }).collect::<String>()
        }));
        terms.extend([49, 50, 51].map(|n| "ก".repeat(n)));
        terms.extend(["foo_bar", "fooébar", "aaaa", "word"].map(String::from));
        // long enough for the DFA of many states
        terms.extend((0..500u32).map(|i| (0..11 + i % 16).map(|k| if (i.wrapping_mul(2_654_435_761) >> k) & 1 == 1 { 'a' } else { 'b' }).collect::<String>()));
        let mut wrong = Vec::new();
        for pattern in patterns {
            let theirs = regex::bytes::Regex::new(&format!("^(?:{pattern})$")).unwrap();
            let mut ours = [For::Search, For::Highlight].map(|who| Query::Regex(pattern.into()).pattern_for(who).unwrap().unwrap());
            let mut matched = 0;
            for t in &terms {
                let (got, want) = (ours.each_mut().map(|m| m.matches(t.as_bytes())), theirs.is_match(t.as_bytes()));
                matched += usize::from(want);
                if got != [want; 2] {
                    wrong.push(format!("{pattern:.30}: {t:?} matches {got:?} for a search and a highlight, for the regex crate {want}"));
                }
            }
            assert!(matched > 0, "{pattern:.30} matches no term, so it tests nothing");
        }
        assert!(wrong.is_empty(), "{} wrong: {:?}", wrong.len(), &wrong[..wrong.len().min(10)]);
    }

    #[test]
    fn parses_patterns() {
        let near = |term: &str, distance| fuzzy(term, distance, 0, true);
        let (pre, wild, re) = (|s: &str| Prefix(s.into()), |s: &str| Wildcard(s.into()), |s: &str| Regex(s.into()));
        assert_eq!(p("Inter*"), pre("inter"));
        assert_eq!(p("*"), pre(""));
        assert_eq!(p("c?l*r"), wild("c?l*r"));
        assert_eq!(p("*ation"), wild("*ation"));
        assert_eq!(p("in*al*"), wild("in*al*"));
        assert_eq!(p("cat?"), wild("cat?"));
        assert_eq!(p("Colour~"), near("colour", 1));
        assert_eq!(p("colour~1 colour~2"), Or(vec![near("colour", 1), near("colour", 2)]));
        assert_eq!(p("a~b~2"), near("a~b", 2));
        assert_eq!(p("/Colou?r(s|ed)?/"), re("colou?r(s|ed)?"));
        // text is lowercased and its accents folded, as terms are; an escape in a regex is kept
        assert_eq!(p("CAFÉ* Ünïted~"), Or(vec![pre("cafe"), near("united", 1)]));
        assert_eq!(p(r"/caf[ÉE]\D+X\\D/"), re(r"caf[ee]\D+x\\d"));
        // folded exactly as the analyzer folds terms (a capital sigma's case depends on its rules:
        // piece 6 folds per character, as Lead), so a pattern finds the terms it names; and
        // text without spaces ending in `?` is one wildcard
        let fold = |s: &str| Analyzer::default().normalize(s);
        assert_eq!(Or(vec![p("ΟΔΟΣ*"), p("ΣΑΣ~"), p("/ΟΔΟΣ/")]), Or(vec![pre(&fold("ΟΔΟΣ")), near(&fold("ΣΑΣ"), 1), re(&fold("ΟΔΟΣ"))]));
        assert_eq!(Analyzer::default().terms("ΟΔΟΣ"), [fold("ΟΔΟΣ")]);
        assert_eq!(p("東京はどこ?"), wild("東京はとこ?"));
        // ...but not for the whitespace analyzer, whose terms are as typed
        let ws = |s: &str| Query::parse(&Analyzer::whitespace(), s).unwrap();
        assert_eq!(ws(r"CAFÉ* /[A-Z]\d/"), Or(vec![pre("CAFÉ"), re(r"[A-Z]\d")]));
        // a pattern is neither stemmed nor dropped as a stopword
        let en = "standard stem=english stop=english".parse::<Analyzer>().unwrap();
        assert_eq!(Query::parse(&en, "running* the~ the").unwrap(), Or(vec![pre("running"), near("the", 1)]));
        // patterns take part in the grammar like words
        let not = |q| Not(Box::new(q));
        assert_eq!(p("cat -do*"), And(vec![t("cat"), not(pre("do"))]));
        assert_eq!(p("cat AND -/d(o|i)g/"), And(vec![t("cat"), not(re("d(o|i)g"))]));
        assert_eq!(p("(/a(b|c)/ OR x~) AND y?"), And(vec![Or(vec![re("a(b|c)"), near("x", 1)]), wild("y?")]));
        assert_eq!(p("(/ab/) // /a/b/"), Or(vec![re("ab"), re(""), re("a/b")]));
        // a quoted word is taken as typed, and slashes that don't enclose a word make no regex
        assert_eq!(p("\"inter*\" \"colour~\""), Or(vec![t("inter"), t("colour")]));
        let plain = ["what?", "/usr/bin", "a/b/", "/", "~", "~2", "x~y"];
        assert_eq!(ws("\"what?\" /usr/bin a/b/ / ~ ~2 x~y"), Query::words(&plain, false));
        for bad in ["/(/", "/a)|(b/", "/a)/", "colour~0", "colour~3", "colour~300", "-inter*", "cat AND -/x/ AND"] {
            assert_eq!(Query::parse(&Analyzer::default(), bad).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    /// Fullwidth `？` and `～` (as Japanese and Chinese text is typed) and other compatibility forms
    /// of `?`, `*` and `~` are punctuation, not pattern syntax: such a word is its terms ANDed, as
    /// before patterns existed. Accent folding (canonical) never turns them into wildcards or fuzzy edits.
    #[test]
    fn compatibility_forms_are_not_pattern_syntax() {
        // a question, a price range, an interrobang
        for text in ["東京タワーはどこ？", "価格１～３", "価格１～２", "really⁉"] {
            let terms: Vec<Query> = Analyzer::default().terms(text).into_iter().map(Term).collect();
            let want = if terms.len() == 1 { terms[0].clone() } else { And(terms) };
            assert_eq!(Query::parse(&Analyzer::default(), text).ok(), Some(want), "{text}");
        }
        // Inside a pattern they are characters to match: accent folding is canonical, so they stay
        // as typed (kept in a wildcard, literal in a regex), and terms hold them as typed too.
        let (row, re) = (Analyzer::default().terms("ａ．ｂ どこ ＡＢ"), |s: &str| Regex(s.into()));
        assert_eq!(row, ["ａ．ｂ", "と", "こ", "ａｂ"]);
        for (text, want, hit) in [
            ("どこ？*", Prefix("とこ？".into()), false),
            ("Ｄ*？", Wildcard("ｄ*？".into()), false),
            ("/どこ？/", re("とこ？"), false),
            ("/ａ．ｂ/", re("ａ．ｂ"), true),
            ("/ａ．/", re("ａ．"), false),
            ("/[Ａ－Ｃ]ｂ/", re("[ａ－ｃ]ｂ"), true),
            ("/(?x)a¨b/", re("(?x)a¨b"), false),
            ("どこ？~", fuzzy("とこ？", 1, 0, true), false),
        ] {
            let q = Query::parse(&Analyzer::default(), text).unwrap();
            assert_eq!((&q, q.matches(&row)), (&want, hit), "{text}");
        }
    }

    #[test]
    fn patterns_match_rows_and_nest_one_deeper() {
        let row = |s: &str| Analyzer::whitespace().terms(s);
        let q = And(vec![Prefix("col".into()), Not(Box::new(Wildcard("*s".into())))]);
        assert!(q.matches(&row("red colour")) && !q.matches(&row("red colours")) && !q.matches(&row("red")));
        assert!(Regex("colou?r".into()).matches(&row("a color")) && !Regex("colo".into()).matches(&row("a color")));
        assert!(fuzzy("colour", 1, 0, true).matches(&row("a color")) && !fuzzy("colour", 1, 0, true).matches(&row("a colon")));
        // a query that fails `check` matches nothing, wherever the bad pattern sits
        assert!(!Or(vec![t("a"), Regex("(".into())]).matches(&row("a")));
        assert!(Or(vec![t("a"), fuzzy("a", 3, 0, true)]).matches(&row("a"))); // any distance is valid
        // a pattern scores through the terms it becomes, and is as deep as they will be
        assert_eq!(Or(vec![Prefix("a".into()), t("b")]).positive_terms(), ["b"]);
        let nested = |leaf: Query, levels: usize| (0..levels).fold(leaf, |q, _| And(vec![q, t("b")]));
        assert!(nested(t("a"), 63).check().is_ok() && nested(t("a"), 64).check().is_err());
        assert!(nested(Prefix("a".into()), 62).check().is_ok() && nested(Prefix("a".into()), 63).check().is_err());
    }

    /// `parse_tin` under `whitespace` (or `a`), and the error it gives, if any.
    fn tin(text: &str) -> Query {
        Query::parse_tin(&Analyzer::whitespace(), text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
    }
    fn tin_err(a: &Analyzer, text: &str) -> String {
        let e = Query::parse_tin(a, text).expect_err(text);
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{text}");
        e.to_string()
    }

    #[test]
    fn tin_juxtaposition_is_and() {
        assert_eq!(tin("a b"), And(vec![t("a"), t("b")]));
        assert_eq!(tin("a"), t("a"));
    }

    #[test]
    fn tin_and_not() {
        assert_eq!(tin("a AND NOT b"), And(vec![t("a"), Not(Box::new(t("b")))]));
        assert_eq!(tin("a AND NOT b AND NOT c"), And(vec![t("a"), Not(Box::new(t("b"))), Not(Box::new(t("c")))]));
        for bad in ["NOT b", "a NOT b", "a AND", "OR a", "a OR", "(a", "a)", "()"] {
            tin_err(&Analyzer::whitespace(), bad);
        }
    }

    #[test]
    fn tin_minus_is_not_negation() {
        assert_eq!(Query::parse_tin(&Analyzer::default(), "-apple").unwrap(), t("apple"));
        assert_eq!(tin("-apple"), t("-apple"));
    }

    #[test]
    fn tin_precedence() {
        assert_eq!(tin("a OR b c AND NOT d"), Or(vec![t("a"), And(vec![t("b"), t("c"), Not(Box::new(t("d")))])]));
        assert_eq!(tin("a AND b OR c"), Or(vec![And(vec![t("a"), t("b")]), t("c")]));
        assert_eq!(tin("(a OR b) c"), And(vec![Or(vec![t("a"), t("b")]), t("c")]));
    }

    #[test]
    fn tin_alternatives() {
        let abc = Or(vec![t("a"), t("b"), t("c")]);
        assert_eq!(tin("[a b c]"), abc);
        assert_eq!(tin("[a, b, c]"), abc);
        assert_eq!(tin("[a,b,c]"), abc);
        assert_eq!(tin("ALL OF [a b]"), And(vec![t("a"), t("b")]));
        assert_eq!(tin("x [a b]"), And(vec![t("x"), Or(vec![t("a"), t("b")])]));
        tin_err(&Analyzer::whitespace(), "ALL [a]"); // ALL is reserved: quote it to search for it
        assert_eq!(Query::parse_tin(&Analyzer::default(), "1,000 [a, b]").unwrap(), And(vec![t("1,000"), Or(vec![t("a"), t("b")])]));
        assert_eq!(tin("[(a b)]"), And(vec![t("a"), t("b")])); // an item is any expression
        for bad in ["[]", "[a", "a]", "ALL OF a"] {
            tin_err(&Analyzer::whitespace(), bad);
        }
    }

    #[test]
    fn tin_contains() {
        assert_eq!(tin("CONTAINS a"), t("a"));
        assert_eq!(tin("CONTAINS a b"), And(vec![t("a"), t("b")]));
    }

    #[test]
    fn tin_lowercase_keywords_are_terms() {
        assert_eq!(tin("a and b"), And(vec![t("a"), t("and"), t("b")]));
        assert_eq!(tin("a or not b"), And(vec![t("a"), t("or"), t("not"), t("b")]));
    }

    #[test]
    fn tin_multi_term_word_is_a_phrase() {
        assert_eq!(Query::parse_tin(&Analyzer::default(), "wi-fi").unwrap(), Phrase(vec!["wi".into(), "fi".into()]));
        assert_eq!(tin("wi-fi"), t("wi-fi")); // one term under whitespace
    }

    #[test]
    fn tin_unsupported_constructs() {
        // boosts and AT LEAST arrived with piece 3 (query shape): every TIN construct parses
        for text in ["a^2", "\"a b\"^1.5", "AT LEAST 2 OF [a b c]", "\"a b\"", "a_b", "a~2", "a*", "p?ach", "a TO c", "MATCHES a.*", "a THEN/1 b", "a NEAR/2 b", "(a b) WITHIN 3", "a ENCLOSES b", "a IN FIRST 3 WORDS", "*"] {
            Query::parse_tin(&Analyzer::default(), text).unwrap_or_else(|e| panic!("{text}: {e}"));
        }
    }

    #[test]
    fn pinned_terms_cases() {
        let t = |s: &str| Term(s.into());
        let b = |q: Query, w: f32| Query::Boost(Box::new(q), w);
        let set = |v: &[&'static str]| v.iter().copied().collect::<HashSet<&str>>();
        assert_eq!(Or(vec![b(t("a"), 1.0), t("b")]).pinned_terms(), set(&["a"]));
        assert_eq!(And(vec![b(Or(vec![t("a"), t("b")]), 2.0), t("c")]).pinned_terms(), set(&["a", "b"]));
        assert_eq!(Or(vec![b(t("a"), 2.0), t("a")]).pinned_terms(), set(&["a"]));
        assert_eq!(And(vec![t("x"), Not(Box::new(b(t("y"), 2.0)))]).pinned_terms(), set(&[]));
        use crate::span::Span as S;
        let span = Query::Span(Box::new(S::Gaps { lo: 0, hi: 3, inner: Box::new(S::Unordered(vec![S::Slot(b(t("a"), 3.0)), S::Slot(t("c"))])) }));
        assert_eq!(span.pinned_terms(), set(&["a"]));
        assert_eq!(b(Phrase(vec!["to".into(), "be".into()]), 1.0).pinned_terms(), set(&["to", "be"]));
        assert_eq!(Query::AtLeast { min: 2, kids: vec![b(t("a"), 2.0), t("b")] }.pinned_terms(), set(&["a"]));
    }

    #[test]
    fn tin_empty() {
        assert_eq!(tin(""), Or(vec![]));
        assert_eq!(Query::parse_tin(&Analyzer::default(), "!!").unwrap(), Or(vec![]));
        // a word with no term matches nothing, as in TIN (stopwords alone drop out)
        assert_eq!(Query::parse_tin(&Analyzer::default(), "!! a").unwrap(), And(vec![Or(vec![]), t("a")]));
        tin_err(&Analyzer::default(), "\"\"");
    }

    #[test]
    fn tin_deep_nesting_refused() {
        let a = Analyzer::default();
        assert!(Query::parse_tin(&a, &format!("{}a{}", "(".repeat(60), ")".repeat(60))).is_ok());
        tin_err(&a, &"(".repeat(10_000));
    }

    #[test]
    fn tin_linear_time() {
        let start = std::time::Instant::now();
        let words = (0..100_000).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        assert_eq!(Query::parse_tin(&Analyzer::whitespace(), &words).unwrap().positive_terms().len(), 100_000);
        let ors = (0..100_000).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" OR ");
        assert!(Query::parse_tin(&Analyzer::whitespace(), &ors).is_ok());
        assert!(Query::parse_tin(&Analyzer::whitespace(), &"[a, ".repeat(200_000)).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    fn uns(q: Query) -> Query {
        Query::Unscored { inner: Box::new(q), src: None }
    }

    /// Spans through the matcher: rows placed by `try_field_tokens`, gap modes and arrays included.
    #[test]
    fn matcher_spans() {
        use crate::span::Span as S;
        let w = Analyzer::whitespace();
        let sl = |t: &str| S::Slot(t_(t));
        let b = Box::new;
        let near0 = Query::Span(b(S::Gaps { lo: 0, hi: 0, inner: b(S::Unordered(vec![sl("t1"), S::Or(vec![sl("t1"), sl("t2")])])) }));
        let m = near0.matcher().unwrap();
        assert!(m.matches(&w, "t1 t2").unwrap() && !m.matches(&w, "t1 x t2").unwrap());
        let gap = Query::Span(b(S::Gaps { lo: 1, hi: 1, inner: b(S::Ordered(vec![sl("t1"), sl("t3")])) }));
        assert!(!gap.matcher().unwrap().matches(&w, "t1 t1 t3").unwrap() && gap.matcher().unwrap().matches(&w, "t1 x t3").unwrap());
        // across array elements: collapse joins them, preserve puts 100 positions between
        let pair = Query::Span(b(S::Gaps { lo: 0, hi: 0, inner: b(S::Ordered(vec![sl("a"), sl("b")])) }));
        let m = pair.matcher().unwrap();
        assert!(m.matches_value(&w, PositionGaps::Collapse, TextValue::Many(&["x a", "b"])).unwrap());
        assert!(!m.matches_value(&w, PositionGaps::Preserve, TextValue::Many(&["x a", "b"])).unwrap());
        // `*` NOT ENCLOSES z covers both elements under preserve
        let all = Query::Span(b(S::NotContaining(b(S::Whole), b(sl("z")))));
        let m = all.matcher().unwrap();
        assert!(m.matches_value(&w, PositionGaps::Preserve, TextValue::Many(&["a", "b"])).unwrap());
        assert!(!m.matches_value(&w, PositionGaps::Preserve, TextValue::Many(&["a", "z"])).unwrap());
        assert!(!m.matches(&w, "").unwrap());
        // IN LAST 1 WORDS reads the term count, not the extent
        let last = Query::Span(b(S::Window(crate::span::PosFilter::LastWords(1), b(sl("b")))));
        assert!(last.matcher().unwrap().matches_value(&w, PositionGaps::Collapse, TextValue::Many(&["a", "b"])).unwrap());
        assert!(!last.matcher().unwrap().matches_value(&w, PositionGaps::Preserve, TextValue::Many(&["a", "b"])).unwrap());
    }

    fn t_(s: &str) -> Query {
        Query::Term(s.into())
    }

    #[test]
    fn matcher_unscored_patterns() {
        use crate::span::Span as S;
        let w = Analyzer::whitespace();
        let m = |q: Query, text: &str| q.matcher().unwrap().matches(&w, text).unwrap();
        assert!(m(uns(Query::Wildcard("c*t".into())), "a cat") && !m(uns(Query::Wildcard("c*t".into())), "a cap"));
        assert!(m(uns(Query::Regex("colou?r".into())), "color") && !m(uns(Query::Regex("colo".into())), "color"));
        let range = |lo: Option<&str>, hi: Option<&str>| uns(Query::Range { lower: lo.map(Into::into), upper: hi.map(Into::into) });
        assert!(m(range(Some("b"), Some("c")), "x bz") && !m(range(Some("b"), Some("c")), "x cz"));
        assert!(m(range(None, Some("b")), "a") && m(range(Some("b"), None), "zz") && m(range(None, None), "q"));
        assert!(m(uns(Query::AnyTerm), "x") && !m(uns(Query::AnyTerm), "") && !m(uns(Query::AnyTerm), "  "));
        let slot = Query::Span(Box::new(S::Gaps { lo: 0, hi: 0, inner: Box::new(S::Ordered(vec![S::Slot(t_("e")), S::Slot(uns(Query::Prefix("mail".into())))])) }));
        assert!(m(slot.clone(), "an e mailbox") && !m(slot, "an e x mailbox"));
    }

    #[test]
    fn positive_terms_skip_unscored_and_negated() {
        use crate::span::Span as S;
        assert_eq!(And(vec![t("a"), uns(t("b"))]).positive_terms(), ["a"]);
        let apple = Query::Span(Box::new(S::NotContaining(Box::new(S::Gaps { lo: 0, hi: 5, inner: Box::new(S::Unordered(vec![S::Slot(t("apple")), S::Slot(t("pie"))])) }), Box::new(S::Slot(t("apple"))))));
        assert_eq!(apple.positive_terms(), ["apple", "pie"]);
        let excluded = Query::Span(Box::new(S::NotContaining(Box::new(S::Slot(t("a"))), Box::new(S::Slot(t("b"))))));
        assert_eq!(excluded.positive_terms(), ["a"]);
        let fuzzy = Or(vec![t("lit"), uns(Query::Fuzzy { term: "lit".into(), distance: 2, prefix: 1, transpositions: false })]);
        assert_eq!(fuzzy.positive_weighted(), [("lit", 1.0)]);
        // foundation revision 5: weights add over scoring occurrences, spans included; an excluded
        // side and an unscored pattern add nothing
        assert_eq!(apple.positive_weighted(), [("apple", 1.0), ("pie", 1.0)]);
        let twice = Query::Span(Box::new(S::Gaps { lo: 0, hi: 3, inner: Box::new(S::Unordered(vec![S::Slot(t("a")), S::Slot(t("a"))])) }));
        assert_eq!(twice.positive_weighted(), [("a", 2.0)]);
        assert_eq!(Or(vec![t("lit"), fuzzy.clone()]).positive_weighted(), [("lit", 2.0)]);
    }

    #[test]
    fn deep_span_refused() {
        use crate::span::Span as S;
        let deep = |n: usize| (0..n).fold(S::Slot(t("a")), |s, _| S::MaxWidth(9, Box::new(s)));
        assert!(Query::Span(Box::new(deep(40))).check().is_ok());
        let e = Query::Span(Box::new(deep(70))).check().unwrap_err();
        assert!(matches!(crate::diagnostic(&e), Some(crate::Diagnostic::Refused { id: "query-too-deep", .. })));
        Query::Span(Box::new(deep(100_000))).dispose();
        // a slot holds terms and patterns only
        assert!(Query::Span(Box::new(S::Slot(And(vec![t("a"), t("b")])))).check().is_err());
        // the disjoint form's limit, in `check`
        let wide = |n: usize| Query::Span(Box::new(S::Gaps { lo: 0, hi: 3, inner: Box::new(S::Unordered((0..n).map(|i| S::Slot(t(&format!("w{i}")))).collect())) }));
        assert!(wide(6).check().is_ok() && wide(7).check().is_err());
    }

    #[test]
    fn matcher_agrees_with_matches() {
        let a = Analyzer::default();
        let rows = ["the quick brown fox", "colour and color", "Café au lait", "", "a b c"];
        for text in ["quick", "fox OR lait", "colou?r", "col*", "/c.l.*/", "cafe~", "\"quick brown\"", "b AND NOT x", "a -b"] {
            let q = Query::parse(&a, text).unwrap();
            let m = q.matcher().unwrap();
            for row in rows {
                assert_eq!(m.matches(&a, row).unwrap(), q.matches(&a.terms(row)), "{text} on {row:?}");
            }
        }
        assert!(Query::Regex("(".into()).matcher().is_err());
        assert!(Query::Not(Box::new(t("a"))).matcher().is_err()); // fails check
    }
}

#[cfg(test)]
mod matches_value {
    use super::*;
    use crate::{PositionGaps, TextValue};

    #[test]
    fn positions() {
        let a: Analyzer = "standard stop=english".parse().unwrap();
        let m = Query::Phrase(vec!["cat".into(), "hat".into()]).matcher().unwrap();
        let text = TextValue::One("the cat of the hat");
        assert!(m.matches_value(&a, PositionGaps::Collapse, text).unwrap());
        assert!(!m.matches_value(&a, PositionGaps::Preserve, text).unwrap());
        assert!(m.matches(&a, "the cat of the hat").unwrap(), "matches is Collapse over one string");
        let w = Analyzer::whitespace();
        let arr = TextValue::Many(&["a cat", "hat b"]);
        assert!(m.matches_value(&w, PositionGaps::Collapse, arr).unwrap());
        assert!(!m.matches_value(&w, PositionGaps::Preserve, arr).unwrap());
        let t = Query::And(vec![Query::Term("a".into()), Query::Term("b".into())]).matcher().unwrap();
        assert!(t.matches_value(&w, PositionGaps::Preserve, arr).unwrap(), "terms match across elements in either mode");
        // a phrase with a repeated word, and a one-word phrase
        let rep = Query::Phrase(vec!["x".into(), "x".into()]).matcher().unwrap();
        assert!(rep.matches(&w, "y x x").unwrap() && !rep.matches(&w, "x y x").unwrap());
    }
}
