//! The regular expressions of queries and of `regex` tokenizers, run on regex-automata 0.4.19's
//! meta engine (what the `regex` crate runs on): how each compiles, and what of a compiled one the
//! heap of its searches follows (`heap_bound`'s `regex_state` and `tokenizer_state`).
//!
//! Nothing here reads a capture group, so none is compiled: with one, an engine keeps a slot of
//! every group for every state of the program (fixes-fr9: 282 MB for 500 groups). What a search
//! keeps then follows the program's states and the pushes its closures make, both counted here.

use regex_automata::hybrid::dfa;
use regex_automata::meta;
use regex_automata::nfa::thompson::{self, State, WhichCaptures};
use regex_automata::util::syntax;
use regex_automata::MatchKind;
use regex_syntax::hir::Hir;

/// The heap a lazy DFA's cache may account for, its `cache_capacity` (the `regex` crate's own). It
/// counts the cache's entries, not its heap: `heap_bound::lazy_dfa` bounds that.
pub(crate) const CACHE: usize = 2 << 20;
/// The most a program may account for: a query's expression (the `regex` crate's default), and a
/// tokenizer's.
///
/// So a query's compiled expression keeps at most 33 MiB, the error page's figure:
/// - its forward and its reverse program, 15 MiB each: a program is built from states of 32 bytes
///   and their transitions and alternates, which account for at most 10 MiB, and keeps at most as
///   many of 24 bytes in a list that doubles (48 each), and the same transitions and alternates in
///   exact lists (nfa/thompson/builder.rs, `build`);
/// - the one-pass DFA's table, at most 1 MiB (its default limit) in a list that doubles;
/// - the dense DFA's, only for programs of up to 30 states and 40 KiB; and no prefilter, which an
///   expression anchored at its start has none of (meta/strategy.rs, `new`).
const QUERY_PROGRAM: usize = 10 << 20;
pub(crate) const TOKENIZER_PROGRAM: usize = 8 << 20;

/// A program, as the heap of its searches follows it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Program {
    /// Its states.
    pub(crate) states: u64,
    /// The entries one closure over its states can push on a stack: each state is followed once,
    /// a union pushing every alternate but its first, and a group's end pushing its old offset.
    pub(crate) pushes: u64,
    /// The transitions a lazy DFA of it keeps for each of its own states; None where it is too
    /// large for one.
    pub(crate) stride: Option<u64>,
}

impl Program {
    /// `hir` compiled as the meta engine compiles it (its `Config::to_thompson_config`): forward,
    /// or in reverse, where it has no captures. None where it doesn't compile.
    fn of(hir: &Hir, most: usize, utf8_empty: bool, captures: WhichCaptures, reverse: bool) -> Option<Program> {
        let captures = if reverse { WhichCaptures::None } else { captures };
        let config = thompson::Config::new().utf8(utf8_empty).reverse(reverse).nfa_size_limit(Some(most)).shrink(false).which_captures(captures);
        let nfa = thompson::Compiler::new().configure(config).build_from_hir(hir).ok()?;
        let pushes = nfa.states().iter().map(|s| match s {
            State::Union { alternates } => alternates.len().saturating_sub(1) as u64,
            State::BinaryUnion { .. } | State::Capture { .. } => 1,
            _ => 0,
        });
        let (states, pushes) = (nfa.states().len() as u64, pushes.sum());
        // as the meta engine's wrapper builds it (meta/wrappers.rs, `HybridEngine::new`), for the
        // byte classes it makes of the program and whether it fits its cache
        let lazy = dfa::Config::new().starts_for_each_pattern(true).unicode_word_boundary(true).cache_capacity(CACHE).skip_cache_capacity_check(false);
        let stride = dfa::Builder::new().configure(lazy).build_from_nfa(nfa).ok().map(|d| 1 << d.byte_classes().stride2());
        Some(Program { states, pushes, stride })
    }
}

/// What tests terms with a query's expression, which decides the engines it may run on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum For {
    /// A search, and a host's recheck of its rows: every engine the `regex` crate uses, since no
    /// limit covers what they take and no search may get slower.
    Search,
    /// A highlight, whose limit counts what its search state takes (`heap_bound::regex_state`): all
    /// but the backtracker, whose stack has no useful bound for every expression.
    Highlight,
}

/// How a query's expression is read: over bytes, as terms are tested.
fn query_syntax() -> syntax::Config {
    syntax::Config::new().utf8(false)
}

/// `whole`, a query's expression between anchors, compiled to test whether a term matches it: the
/// `regex` crate's `bytes::Regex` (its syntax, flags and limits) without groups, and with the
/// engines `who` may run. Where the lazy DFA stops (a Unicode word boundary beside a byte past
/// ASCII), the one-pass DFA runs where the expression has one; otherwise the backtracker, for a
/// search over a term of up to 128 bytes, and the PikeVM. The error is the `regex` crate's text.
pub(crate) fn query(whole: &str, who: For) -> Result<meta::Regex, String> {
    #[cfg(test)]
    tests::COMPILED.set(tests::COMPILED.get() + 1);
    let config = meta::Config::new()
        .match_kind(MatchKind::LeftmostFirst)
        .utf8_empty(false)
        .nfa_size_limit(Some(QUERY_PROGRAM))
        .hybrid_cache_capacity(CACHE)
        .which_captures(WhichCaptures::None)
        .backtrack(who == For::Search);
    meta::Builder::new().configure(config).syntax(query_syntax()).build(whole).map_err(|e| match (e.size_limit(), e.syntax_error()) {
        (Some(most), _) => format!("Compiled regex exceeds size limit of {most} bytes."),
        (None, Some(e)) => e.to_string(),
        (None, None) => e.to_string(),
    })
}

/// `whole`'s programs, forward and in reverse, as `query` compiles them. None where one doesn't
/// compile, which `query` refuses.
pub(crate) fn query_programs(whole: &str) -> Option<(Program, Program)> {
    #[cfg(test)]
    tests::COMPILED.set(tests::COMPILED.get() + 1);
    let hir = syntax::parse_with(whole, &query_syntax()).ok()?;
    let of = |reverse| Program::of(&hir, QUERY_PROGRAM, false, WhichCaptures::None, reverse);
    Some((of(false)?, of(true)?))
}

/// A tokenizer's expression, compiled to find whole matches: no group but the match itself, and the
/// backtracker as long as its search state holds with it to `heap_bound::TOKENIZER_STATE`, the most
/// a tokenizer keeps whatever its expression (`heap_bound::backtracks`, which says what loses it);
/// the PikeVM finds the same matches where it is left out.
pub(crate) fn tokenizer(source: &str) -> Result<meta::Regex, meta::BuildError> {
    let program = syntax::parse(source).ok().and_then(|hir| Program::of(&hir, TOKENIZER_PROGRAM, true, WhichCaptures::Implicit, false));
    let config = meta::Config::new()
        .nfa_size_limit(Some(TOKENIZER_PROGRAM))
        .onepass_size_limit(Some(2 << 20))
        .dfa_size_limit(Some(2 << 20))
        .hybrid_cache_capacity(CACHE)
        .which_captures(WhichCaptures::Implicit)
        .backtrack(program.is_some_and(|p| crate::heap_bound::backtracks(&p)));
    meta::Regex::builder().configure(config).build(source)
}

#[cfg(test)]
mod tests {
    use crate::{Analyzer, BuildOptions, Builder, Highlighter, Part, PositionGaps, Query, Search, TextValue};
    use std::cell::Cell;

    thread_local! {
        /// The query expressions this thread has compiled, or compiled to count (`query_programs`).
        pub(super) static COMPILED: Cell<usize> = const { Cell::new(0) };
    }

    /// What `f` compiles.
    fn compiled(f: impl FnOnce()) -> usize {
        let before = COMPILED.get();
        f();
        COMPILED.get() - before
    }

    /// `n` words that share no first letters, as alternatives.
    fn words(n: usize) -> String {
        (0..n).map(|i| format!("{}{i}", ["able", "bore", "cold", "dune"][i % 4])).collect::<Vec<_>>().join("|")
    }

    /// fixes-fr10: a `regex` tokenizer keeps the backtracker, which runs where a Unicode word boundary
    /// meets a byte past ASCII, as long as its whole search state holds to the page's figure: a list
    /// of 200 words or 500 in any case does. What still loses it: well over a thousand alternatives,
    /// most of a single state, as in words of up to 64 letters with `ch` and `th` as one letter.
    #[test]
    fn a_list_of_words_keeps_the_backtracker() {
        let backtracks = |pattern: &str| super::tokenizer(pattern).unwrap().get_config().get_backtrack();
        for n in [20, 200, 500] {
            assert!(backtracks(&format!(r"(?i)\b(?:{})\b", words(n))), "{n} words");
        }
        let letters = ('a'..='z').map(String::from).collect::<Vec<_>>().join("|");
        assert!(!backtracks(&format!(r"(?i)\b(?:{letters}|é|ü|ñ|ø|ch|th){{1,64}}\b")));
    }

    /// fixes-fr9: a search compiles its regular expression once, whatever its segments and their
    /// terms; and once a highlighter is made, no row it highlights compiles one, in a pattern of its
    /// own or in a span's slot (each matching row did, before).
    #[test]
    fn an_expression_compiles_once_a_search_and_never_a_row() {
        let a = Analyzer::whitespace();
        let text = |i: usize| format!("foo{i}bar w{i}");
        let regex = || Query::parse_tin(&a, "MATCHES foo.*bar").unwrap();
        for segments in [1, 4] {
            let part = |s: usize| {
                let mut o = BuildOptions::default();
                o.analyzer = a.clone();
                let mut b = Builder::new(o).unwrap();
                (0..50).for_each(|i| b.add((s * 50 + i) as u64, &text(s * 50 + i)).unwrap());
                Part::new(b.finish().unwrap(), None)
            };
            let (parts, q, mut found) = ((0..segments).map(part).collect::<Vec<_>>(), regex(), 0);
            let n = compiled(|| {
                let search = Search::new(parts, q).unwrap();
                search.for_each(|_| {
                    found += 1;
                    std::ops::ControlFlow::Continue(())
                }).unwrap();
            });
            assert_eq!((n, found), (1, segments * 50), "{segments} segments");
        }
        let slot = crate::span::Span::Slot(Query::Regex("w[0-9]+".into()));
        let mut hl = None;
        assert!(compiled(|| hl = Some(Highlighter::new(&[regex(), Query::Span(Box::new(slot))]).unwrap())) > 0);
        let hl = hl.unwrap();
        let n = compiled(|| {
            for i in 0..50 {
                let h = hl.highlights(&a, PositionGaps::Collapse, TextValue::One(&text(i))).unwrap();
                assert_eq!(h.marks.len(), 2, "{}", text(i));
            }
        });
        assert_eq!(n, 0);
    }
}
