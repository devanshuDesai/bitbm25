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

/// How a query's expression is read: over bytes, as terms are tested.
fn query_syntax() -> syntax::Config {
    syntax::Config::new().utf8(false)
}

/// `whole`, a query's expression between anchors, compiled to test whether a term matches it: the
/// `regex` crate's `bytes::Regex` (its syntax, flags and limits) without groups, and without the
/// backtracker, whose stack has no useful bound for every expression. Where the lazy DFA stops (a
/// Unicode word boundary beside a byte past ASCII), the one-pass DFA runs where the expression has
/// one, and the PikeVM otherwise. The error is the `regex` crate's text.
pub(crate) fn query(whole: &str) -> Result<meta::Regex, String> {
    let config = meta::Config::new()
        .match_kind(MatchKind::LeftmostFirst)
        .utf8_empty(false)
        .nfa_size_limit(Some(QUERY_PROGRAM))
        .hybrid_cache_capacity(CACHE)
        .which_captures(WhichCaptures::None)
        .backtrack(false);
    meta::Builder::new().configure(config).syntax(query_syntax()).build(whole).map_err(|e| match (e.size_limit(), e.syntax_error()) {
        (Some(most), _) => format!("Compiled regex exceeds size limit of {most} bytes."),
        (None, Some(e)) => e.to_string(),
        (None, None) => e.to_string(),
    })
}

/// `whole`'s programs, forward and in reverse, as `query` compiles them. None where one doesn't
/// compile, which `query` refuses.
pub(crate) fn query_programs(whole: &str) -> Option<(Program, Program)> {
    let hir = syntax::parse_with(whole, &query_syntax()).ok()?;
    let of = |reverse| Program::of(&hir, QUERY_PROGRAM, false, WhichCaptures::None, reverse);
    Some((of(false)?, of(true)?))
}

/// A tokenizer's expression, compiled to find whole matches: no group but the match itself, and the
/// backtracker only where its stack over one window (`heap_bound::backtrack_stack`) is within
/// `heap_bound::BACKTRACK`, so what the tokenizer keeps has a bound whatever its expression
/// (`heap_bound::tokenizer_state`); the PikeVM finds the same matches where it is left out.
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
