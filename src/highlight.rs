//! Highlights and snippets: the words of a text that make it match a query, found from the text
//! alone. The host passes a row's text and the analyzer its index was built with; no index is read.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Range;

use crate::analyzed::{copy_str, reserve, reserve_exact, reserve_map, Reserve};
use crate::heap_bound::{Budget, Downstream, Most};
use crate::query::{places, Pattern};
use crate::{Analyzer, Matcher, PositionGaps, Query, Span, TextValue};

/// The byte ranges in `text`, ascending, of the words that make it match `q`: one range per word,
/// none if the text doesn't match (`Query::matches`). In a text that matches:
/// - a term highlights every word that analyzes to it, and a pattern (prefix, wildcard, fuzzy or
///   regex) every word whose term it matches; of a word cut into several terms, any of them;
/// - a phrase highlights the words of each place it occurs, and its words nowhere else;
/// - an AND or an OR highlights what its parts do, whether or not each part matches by itself;
/// - a NOT highlights nothing.
pub fn highlight(analyzer: &Analyzer, q: &Query, text: &str) -> Vec<Range<usize>> {
    let (spans, lit) = words(analyzer, q, text);
    spans.into_iter().zip(lit).filter(|(_, lit)| *lit).map(|(span, _)| span).collect()
}

/// The stretch of `text`, at most `max_bytes` bytes long, that holds the most highlighted words,
/// with `before` and `after` put around each of them (the markers don't count toward `max_bytes`).
/// It runs from the start of a word the analyzer keeps to the end of one, so no word or character
/// is cut; of equally good stretches it is the earliest, made as long as fits. Text that fits is
/// returned whole. Empty when nothing is highlighted or no highlighted word fits. Nothing is
/// escaped: a host that shows the result as HTML has to escape the text itself.
pub fn snippet(analyzer: &Analyzer, q: &Query, text: &str, max_bytes: usize, before: &str, after: &str) -> String {
    let (spans, lit) = words(analyzer, q, text);
    // For each first word in turn, the longest run of words that fits. Its end (`end`, one past the
    // run) never moves back and `n` counts its highlighted words, so this is one pass over the words.
    let (mut best, mut most, mut end, mut n) = (0..0, 0, 0, 0);
    for first in 0..spans.len() {
        while end < spans.len() && spans[end].end - spans[first].start <= max_bytes {
            n += lit[end] as usize;
            end += 1;
        }
        if n > most {
            (best, most) = (first..end, n);
        }
        if end > first {
            n -= lit[first] as usize;
        } else {
            end += 1; // this word alone is too long: no run holds it
        }
    }
    if most == 0 {
        return String::new();
    }
    let (mut at, stop) = if text.len() <= max_bytes { (0, text.len()) } else { (spans[best.start].start, spans[best.end - 1].end) };
    let mut out = String::new();
    for span in best.filter(|&i| lit[i]).map(|i| &spans[i]) {
        out.extend([&text[at..span.start], before, &text[span.clone()], after]);
        at = span.end;
    }
    out.push_str(&text[at..stop]);
    out
}

/// The words of `text` the analyzer keeps, as byte ranges ascending without overlapping, and
/// whether `q` highlights each. Analyzers that stack tokens (n-grams, Jieba's search mode) give
/// ranges that overlap or nest: those are cut into the pieces between every range's ends, each
/// lit if a lit token covers it, and lit pieces that touch are merged, so `highlight` and
/// `snippet` see non-overlapping words and never light a gram the query didn't.
///
/// With a stacking analyzer only a prefix of `text` is read, short enough to yield at most
/// `STACKED_TOKENS` tokens (an n-gram field yields up to `max - min + 1` per character), so time
/// and memory are bounded whatever the text and the query; words past it are not highlighted.
fn words(analyzer: &Analyzer, q: &Query, text: &str) -> (Vec<Range<usize>>, Vec<bool>) {
    let text = if analyzer.stacks() { prefix(text, STACKED_TOKENS / analyzer.stack_width()) } else { text };
    // ponytail: a String per word, so a call holds about 100 bytes per word of the text; ids for the
    // row's distinct terms would hold less, if hosts pass texts of many megabytes.
    let (mut terms, mut spans, mut at) = (Vec::new(), Vec::new(), Vec::new());
    let (mut pos, mut stacked, mut overlap, mut cut, mut end) = (-1i64, false, false, false, 0);
    analyzer.for_each_token(text, |term, span, inc| {
        stacked |= inc == 0;
        // ranges can overlap without stacking: `ngram` with min = max, the characters of one
        // converted phrase (`convert=`), one grapheme NFKC makes two tokens of
        if span.is_empty() {
            cut = true;
        } else {
            overlap |= span.start < end;
        }
        end = end.max(span.end);
        pos += inc.min(1) as i64; // collapsed, as `matches` places a row's terms
        terms.push(term.to_string());
        spans.push(span);
        at.push(pos as u32); // read only where tokens stack: within the prefix's STACKED_TOKENS
    });
    // tokens stack only under a stacking analyzer, whose prefix holds at most STACKED_TOKENS
    // positions, far below the builder's limit: `matches` refuses it only under a test's lowered
    // limit (`oracle::set_position_limit`), and that is no match
    let matched = if stacked { q.matcher().and_then(|m| m.matches(analyzer, text)).unwrap_or(false) } else { q.matches(&terms) };
    let (mut single, mut phrases, mut patterns) = (HashSet::new(), Vec::new(), Vec::new());
    if matched {
        leaves(q, &mut single, &mut phrases, &mut patterns); // `matches` has checked the nesting, so this can't run deep
    }
    // `matches` has built every pattern, so building them again succeeds
    let mut matchers: Vec<Pattern> = patterns.iter().filter_map(|p| p.pattern().ok().flatten()).collect();
    let mut lit: Vec<bool> =
        terms.iter().map(|term| single.contains(term.as_str()) || matchers.iter_mut().any(|m| m.matches(term.as_bytes()))).collect();
    // which tokens stand at each (position, term), built once for every phrase
    let mut by_pos: std::collections::HashMap<(u32, &str), Vec<usize>> = std::collections::HashMap::new();
    if stacked && !phrases.is_empty() {
        for (i, t) in terms.iter().enumerate() {
            by_pos.entry((at[i], t.as_str())).or_default().push(i);
        }
    }
    for phrase in phrases {
        if !stacked {
            // places can overlap: each word is lit once, from where the last place's words end
            let mut from = 0;
            for p in places(&terms, phrase) {
                lit[from.max(p)..p + phrase.len()].fill(true);
                from = p + phrase.len();
            }
            continue;
        }
        // ponytail: with stacked tokens a phrase is checked at every position its first word
        // holds, the phrase's length times that in the worst case (bounded by STACKED_TOKENS)
        let Some(first) = phrase.first() else { continue };
        for i in (0..terms.len()).filter(|&i| terms[i] == *first) {
            let found = (0..phrase.len()).all(|k| by_pos.contains_key(&(at[i] + k as u32, phrase[k].as_str())));
            if found {
                for (k, word) in phrase.iter().enumerate() {
                    by_pos[&(at[i] + k as u32, word.as_str())].iter().for_each(|&j| lit[j] = true);
                }
            }
        }
    }
    if cut {
        // a later piece of a long word, an empty range at its end, is no word of its own
        let mut word = 0;
        for i in 0..spans.len() {
            if !spans[i].is_empty() {
                word = i;
            } else if lit[i] && spans[word].end == spans[i].start {
                lit[word] = true;
            }
        }
        if !stacked && !overlap {
            return spans.into_iter().zip(lit).filter(|(span, _)| !span.is_empty()).unzip();
        }
    }
    if !stacked && !overlap {
        return (spans, lit);
    }
    partition(&spans, &lit)
}

/// The most tokens `words` reads from a stacking analyzer's text (about 40 bytes each).
const STACKED_TOKENS: usize = 1 << 20;

/// The longest prefix of `text` of at most `bytes` bytes that ends on a character boundary.
fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Overlapping token ranges cut into ascending, non-overlapping pieces (empty ranges dropped),
/// each lit if a lit range covers it; touching lit pieces merged.
fn partition(spans: &[Range<usize>], lit: &[bool]) -> (Vec<Range<usize>>, Vec<bool>) {
    let mut cuts: Vec<usize> = spans.iter().flat_map(|s| [s.start, s.end]).collect();
    cuts.sort_unstable();
    cuts.dedup();
    // how many ranges, and lit ranges, cover each piece: +1 at a start, -1 at an end
    let mut delta = vec![(0i64, 0i64); cuts.len()];
    for (s, &l) in spans.iter().zip(lit).filter(|(s, _)| !s.is_empty()) {
        let (a, b) = (cuts.binary_search(&s.start).unwrap(), cuts.binary_search(&s.end).unwrap());
        delta[a].0 += 1;
        delta[b].0 -= 1;
        if l {
            delta[a].1 += 1;
            delta[b].1 -= 1;
        }
    }
    let (mut out, mut on, mut covered, mut lit_cover) = (Vec::<Range<usize>>::new(), Vec::new(), 0, 0);
    for (w, pair) in cuts.windows(2).enumerate() {
        covered += delta[w].0;
        lit_cover += delta[w].1;
        if covered == 0 {
            continue;
        }
        let piece = pair[0]..pair[1];
        let l = lit_cover > 0;
        match (out.last_mut(), on.last()) {
            (Some(last), Some(true)) if l && last.end == piece.start => last.end = piece.end,
            _ => {
                out.push(piece);
                on.push(l);
            }
        }
    }
    (out, on)
}

/// The terms, phrases and patterns of `q` that are not under a NOT.
fn leaves<'q>(q: &'q Query, terms: &mut HashSet<&'q str>, phrases: &mut Vec<&'q [String]>, patterns: &mut Vec<&'q Query>) {
    match q {
        Query::Term(t) => {
            terms.insert(t);
        }
        Query::Phrase(ts) => phrases.push(ts),
        // an AT LEAST marks as an OR: every kid (Lead's rule)
        Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| leaves(q, terms, phrases, patterns)),
        Query::Boost(q, _) => leaves(q, terms, phrases, patterns),
        Query::Not(_) | Query::All => {}
        // spans, unscored patterns and `*`: piece 4 highlights them
        Query::Span(_) | Query::Unscored { .. } | Query::AnyTerm => {}
        pattern => patterns.push(pattern),
    }
}

// ---- Lead's marks (piece 4): what the SQL highlight and snippet functions show ----

/// One stretch of a field's value that a query marks: in array element `element` (0 for a plain
/// text), the bytes `range` of that element's text; the query parts (`Highlights::parts`) that
/// mark it, ascending; and the row term of each token inside it that a part matched, in text
/// order (what a snippet scores it by); of a long word's pieces, but in a phrase or span, the first
/// matched alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub element: u32,
    pub range: Range<usize>,
    pub parts: Vec<u32>,
    pub terms: Vec<String>,
}

/// What `highlights` found in one value.
#[derive(Clone, Debug, PartialEq)]
pub struct Highlights {
    /// One per term occurrence or span interval of each part, ascending by element, start and
    /// end; marks of equal element and range are one, their parts and terms united. TIN's merge
    /// of touching marks is `merge_touching`'s.
    pub marks: Vec<Mark>,
    /// Each part's text (`$QUERY_PART`), in the order the query walk first reaches it.
    pub parts: Vec<String>,
    /// Whether only a prefix of the value was read: a stacking analyzer reads at most
    /// `STACKED_TOKENS` tokens, shared by the elements in order, and marks nothing past them.
    pub truncated: bool,
    /// The bytes read, over all elements (the whole value unless `truncated`).
    pub read_bytes: usize,
    /// Each token read: its element and byte range in that element, ascending by position
    /// (what `fragments` cuts at, so the value is analyzed once). Empty from
    /// `Highlighter::marks`.
    pub tokens: Vec<(u32, Range<usize>)>,
    /// The call's heap as its budget counts it: its bound (`Highlighter::bound`) and what was
    /// charged past it as it ran, its phrase and span marks and its marks' terms (fixes-fr2 F2).
    /// A caller that builds more from the result than its `Downstream` counted checks this
    /// against its budget first.
    pub heap: u64,
}

/// Marks in `value` for the OR of `qs` (each lowered with the field's search analyzer), the value
/// analyzed with the field's index analyzer `analyzer` and placed with `gaps`, as the index places
/// it. The row matches when some query's `Matcher` matches it (over the prefix read); then every
/// query marks, as an `Or`'s children do (Lead's `collect_highlight_matches`):
/// - a term marks its occurrences; a prefix, wildcard, fuzzy term, regex or range the occurrences
///   of every row term it matches (a fuzzy literal's `Or[Term(t), Unscored(Fuzzy)]` is one part); an
///   occurrence that is a piece of a longer word marks the word;
/// - `And` and `Or` mark what each child marks, whether or not it matches by itself; `Not`, `All`
///   and `*` mark nothing;
/// - a phrase or span marks, as Lead's `collect_span_marks`, every interval of the participating
///   span at a marking node, and a relation's other side under its witness span; an interval
///   marks, in each element it touches, from its first token there to its last, the bytes at its
///   ends taken from the tokens a slot matched.
///
/// Fails as `Query::matcher` fails, and with `row-positions-over-limit` where the value's
/// positions pass the builder's limit (I21).
pub fn highlights(analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, qs: &[Query]) -> io::Result<Highlights> {
    Highlighter::new(qs)?.highlights(analyzer, gaps, value)
}

/// A `Highlighter` with the analyzer and gaps of the field it reads values of, for a host that
/// highlights many values of one field: each value's bound (`heap_bound::bound`) is remembered
/// by every input it is a function of (the value's bytes, tokenized bytes and elements, whether
/// its tokens are kept, the budget and what the host builds), so values of few sizes compute few
/// bounds, and a run of short values pays a lookup each (fixes-fr2 F2: the budget check costs
/// under 0.1% of any highlight). Exact: a remembered bound is the bound of every value with its
/// inputs. One remembered per slot, a value's slot chosen by its sizes among `BOUNDS`. Once a
/// one-element value under `SHORT` bytes has displaced another's, each such value has its length's
/// own slot (`short`), so short values of varied lengths (titles) miss once a length (fixes-fr3
/// Minor 2); a field highlighter that never sees two collide never builds those.
///
/// The remembered bounds are the highlighter's own state, of a fixed size: no call's heap counts
/// them, so none is refused for them, and a value gets the same answer whatever values came before
/// it (fixes-fr8 item 2).
pub struct FieldHighlighter {
    hl: Highlighter,
    analyzer: Analyzer,
    gaps: PositionGaps,
    bounds: [Cell<Option<Bounded>>; BOUNDS],
    short: std::cell::OnceCell<Box<[Cell<Option<Bounded>>]>>,
}

/// `FieldHighlighter`'s shared remembered bounds.
const BOUNDS: usize = 64;

/// The byte lengths under which a one-element value has a remembered bound of its own length.
const SHORT: usize = 1 << 10;

/// The short values' slots' bytes (114,688: the error page lists them).
const SHORT_SLOTS: u64 = (SHORT * std::mem::size_of::<Cell<Option<Bounded>>>()) as u64;

/// A value's bound (`need`) and most, and the inputs they were computed from.
#[derive(Clone, Copy)]
struct Bounded {
    key: BoundKey,
    need: u64,
    most: Most,
}

/// Every input of `heap_bound::bound` that a field's values differ in.
#[derive(Clone, Copy, PartialEq)]
struct BoundKey {
    bytes: usize,
    text: u64,
    elements: usize,
    with_tokens: bool,
    budget: u64,
    then: Downstream,
}

impl FieldHighlighter {
    pub fn new(hl: Highlighter, analyzer: Analyzer, gaps: PositionGaps) -> FieldHighlighter {
        FieldHighlighter { hl, analyzer, gaps, bounds: std::array::from_fn(|_| Cell::new(None)), short: std::cell::OnceCell::new() }
    }

    /// `Highlighter::highlights_within` with this field's analyzer and gaps.
    pub fn highlights_within(&self, value: TextValue, with_tokens: bool, budget: &Budget) -> io::Result<Highlights> {
        self.highlights_beside(value, with_tokens, budget, 0)
    }

    /// `highlights_within` for a host that keeps `beside` bytes through the call which it can let
    /// go: they and the call share the budget. `QuotaExceeded` where the two don't fit it; the host
    /// lets go of what it keeps and asks again, so a value is refused only where the whole budget
    /// refuses it (fixes-fr8 item 3).
    ///
    /// A value whose bound passes what `beside` leaves is held to that as it is read. One held to
    /// the whole budget has a bound that fills it, so it would never fit beside anything, whatever
    /// it needs (fixes-fr10). That second bound isn't remembered: what a host keeps grows, and it
    /// would displace the first, which a value this large takes far longer to read than to compute.
    pub fn highlights_beside(&self, value: TextValue, with_tokens: bool, budget: &Budget, beside: u64) -> io::Result<Highlights> {
        let size = read_size(&self.analyzer, &value);
        let bound = self.bound_of(size, with_tokens, &budget.then, budget.bytes);
        let left = Budget { bytes: budget.bytes.saturating_sub(beside), ..*budget };
        let (need, most) = if bound.need > left.bytes {
            let (bytes, text, elements) = size;
            crate::heap_bound::bound(&self.analyzer, &self.hl.shape, bytes, text, elements, with_tokens, &budget.then, left.bytes)
        } else {
            (bound.need, bound.most)
        };
        self.hl.within(&self.analyzer, self.gaps, value, with_tokens, &left, (need, most))
    }

    /// `Highlighter::bound` with this field's analyzer, not remembered: a refusal's DETAIL asks
    /// for it with no budget, which would displace the value's budgeted bound (fixes-fr6 phase 2).
    pub fn bound(&self, value: &TextValue, with_tokens: bool, then: &Downstream) -> u64 {
        self.hl.bound(&self.analyzer, value, with_tokens, then)
    }

    /// `Highlighter::parts_size`.
    pub fn parts_size(&self) -> (usize, usize, usize) {
        self.hl.parts_size()
    }

    /// `heap_bound::bound` of `value`, remembered.
    fn bound_of(&self, (bytes, text, elements): Size, with_tokens: bool, then: &Downstream, budget: u64) -> Bounded {
        let key = BoundKey { bytes, text, elements, with_tokens, budget, then: *then };
        let short = elements == 1 && bytes < SHORT;
        let slot = match self.short.get() {
            Some(own) if short => &own[bytes],
            _ => &self.bounds[bytes.wrapping_add(elements.wrapping_mul(7)) % BOUNDS],
        };
        let held = slot.get();
        if let Some(b) = held.filter(|b| b.key == key) {
            return b;
        }
        let (need, most) = crate::heap_bound::bound(&self.analyzer, &self.hl.shape, bytes, text, elements, with_tokens, then, budget);
        let b = Bounded { key, need, most };
        slot.set(Some(b));
        if short && held.is_some() && self.short.get().is_none() {
            self.build_short(b);
        }
        b
    }

    /// The short values' own slots, `b` in its own, built when a short value displaces another's:
    /// before its call allocates anything, and only where the budget could hold them by itself, so
    /// a small limit builds none. Fallibly: where the allocator refuses them, or they weren't
    /// built, short values go on sharing the others' slots.
    #[cold]
    #[inline(never)]
    fn build_short(&self, b: Bounded) {
        let mut own = Vec::new();
        if SHORT_SLOTS > b.key.budget || own.try_reserve_exact(SHORT).is_err() {
            return;
        }
        own.extend((0..SHORT).map(|_| Cell::new(None)));
        own[b.key.bytes].set(Some(b));
        let _ = self.short.set(own.into_boxed_slice());
    }
}

/// `highlights` for one set of queries, prepared once (their matchers built) for many rows.
#[derive(Clone)]
pub struct Highlighter {
    queries: Vec<Query>,
    matchers: Vec<Matcher>,
    /// Each regular expression of the queries by its text, compiled: a call compiles none
    /// (fixes-fr9).
    regexes: Vec<(String, Pattern)>,
    shape: crate::heap_bound::Shape,
}

impl Highlighter {
    /// One matcher per query, so several `==>` texts never add up past one query's limits. Fails
    /// as `Query::matcher` fails.
    pub fn new(qs: &[Query]) -> io::Result<Highlighter> {
        // a highlight's expressions run on the engines its limit can count
        let matchers: Vec<Matcher> = qs.iter().map(|q| q.matcher_for(crate::regexes::For::Highlight)).collect::<io::Result<_>>()?;
        let (mut regexes, mut shape) = (Vec::new(), crate::heap_bound::Shape::of(qs));
        matchers.iter().try_for_each(|m| m.regexes(&mut regexes))?;
        shape.regexes = regexes.iter().map(|(text, _)| crate::query::regex_programs(text)).collect::<io::Result<_>>()?;
        Ok(Highlighter { queries: qs.to_vec(), matchers, regexes, shape })
    }

    /// `highlights` of one value. The buffers that grow with the value's tokens and marks are
    /// reserved fallibly (`OutOfMemory` where the allocator refuses one); a few grow infallibly
    /// within the bound (a span's slot lists and intervals, the matcher's positions), where an
    /// allocator's refusal aborts (fixes-fr6 M6).
    pub fn highlights(&self, analyzer: &Analyzer, gaps: PositionGaps, value: TextValue) -> io::Result<Highlights> {
        self.highlights_within(analyzer, gaps, value, true, &Budget::NONE)
    }

    /// `highlights` without `tokens` (left empty) and without each mark's terms (left empty):
    /// for a caller that cuts no fragments and scores no marks.
    pub fn marks(&self, analyzer: &Analyzer, gaps: PositionGaps, value: TextValue) -> io::Result<Highlights> {
        self.highlights_within(analyzer, gaps, value, false, &Budget::NONE)
    }

    /// The most heap a highlight of `value` can use (`highlights` with tokens and marks' terms,
    /// or `marks` without), with what the caller builds from its result (`then`): the bound
    /// `heap_bound` derives from the value's bytes and elements, the analyzer's worst case and the
    /// queries. A phrase or span part's marks and a snippet's mark terms are charged past it as
    /// they come.
    pub fn bound(&self, analyzer: &Analyzer, value: &TextValue, with_tokens: bool, then: &Downstream) -> u64 {
        let (bytes, text, elements) = read_size(analyzer, value);
        crate::heap_bound::bound(analyzer, &self.shape, bytes, text, elements, with_tokens, then, u64::MAX).0
    }

    /// `highlights` (`with_tokens`) or `marks` within `budget`: `QuotaExceeded` before a phrase or
    /// span mark or a mark's term is added past what the bound leaves (fixes-fr2 F2). Where the
    /// bound (`bound`) passes the budget, the value is held to the budget as it is read instead:
    /// refused before anything is allocated if even none of its tokens fit, and as they come past
    /// what fits (fixes-fr3 I1).
    pub fn highlights_within(&self, analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, with_tokens: bool, budget: &Budget) -> io::Result<Highlights> {
        let (bytes, text, elements) = read_size(analyzer, &value);
        let bound = crate::heap_bound::bound(analyzer, &self.shape, bytes, text, elements, with_tokens, &budget.then, budget.bytes);
        self.within(analyzer, gaps, value, with_tokens, budget, bound)
    }

    /// `highlights_within` with the value's bound and most (`heap_bound::bound`) given.
    fn within(&self, analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, with_tokens: bool, budget: &Budget, (need, most): (u64, Most)) -> io::Result<Highlights> {
        if need > budget.bytes {
            return Err(crate::analyzed::over_budget());
        }
        self.highlights_of(analyzer, gaps, value, with_tokens, most, need, budget)
    }

    /// The query parts' number, their texts' bytes, and the longest's bytes (what a caller's
    /// `Downstream` counts per part: a `$QUERY_PART` filled, a part in JSON).
    pub fn parts_size(&self) -> (usize, usize, usize) {
        self.shape.parts_size()
    }

    /// The query parts' texts by number (`Highlights::parts`): the result's own copy of what
    /// `Shape::of` numbered once (fixes-fr6 M3).
    fn part_texts(&self) -> io::Result<Vec<String>> {
        let texts = &self.shape.numbered.texts;
        let mut parts = Vec::new();
        reserve_exact(&mut parts, texts.len(), Reserve::Marks)?;
        parts.extend(texts.iter().cloned());
        Ok(parts)
    }

    /// A value held to its budget is placed under `catch_unwind`: its refusal unwinds from the
    /// placement loop to here (`HeldStop`). `place` then has two callers and is compiled on its
    /// own, holding the loop, and the proved path enters no catch (fixes-fr5).
    #[allow(clippy::too_many_arguments)]
    fn highlights_of(&self, analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, with_tokens: bool, most: Most, bound: u64, budget: &Budget) -> io::Result<Highlights> {
        let _pass = pass();
        let then = &budget.then;
        let read = if most.held() {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| place(analyzer, gaps, value, most))) {
                Ok(read) => read?,
                Err(p) if p.is::<HeldStop>() => return Err(HELD_REFUSAL.take().expect("a held stop leaves its refusal")),
                Err(p) => std::panic::resume_unwind(p),
            }
        } else {
            place(analyzer, gaps, value, most)?
        };
        // held to the budget as it was read: the rest is held to the bound of what was placed;
        // sized again, which converts nothing (`read_size`), so the proved path carries no sizes
        // across the placement (fixes-fr6 phase 2g)
        let bound = if most.held() {
            let (bytes, text, elements) = read_size(analyzer, &value);
            crate::heap_bound::placed(analyzer, &self.shape, bytes, text, elements, with_tokens, then, &most, read.toks.len(), read.term_bytes)
        } else {
            bound
        };
        // at most the budget: `placed` is at most `most`'s bound, which fits it
        let left = budget.bytes - bound;
        let (marks, parts, charged) = {
            let names = read.names()?;
            // the matchers read the tokens just placed: `try_field_tokens` of the elements read
            let matched = {
                let terms = crate::query::Row::of_numbered(&names, read.toks.iter().map(|t| (t.term, t.pos)))?;
                self.matchers.iter().any(|m| m.matches_row(&terms))
            };
            // a row that doesn't match marks nothing: its parts are numbered, no token looked up
            let row = Row::of(&read.toks, &names, &read.terms, &self.regexes, matched)?;
            let mut w = Walk { row: &row, ids: &self.shape.numbered.ids, next: 0, raw: Vec::new(), held: Vec::new(), mark: matched, cut: None, terms: with_tokens, left, charged: 0, then };
            for q in &self.queries {
                w.query(q)?;
            }
            (w.finish()?, self.part_texts()?, w.charged)
        };
        let Read { toks, terms, truncated, read_bytes, .. } = read;
        drop(terms);
        // a buffer of its own, not the placed tokens' (whose elements are larger)
        let mut tokens = Vec::new();
        if with_tokens {
            reserve_exact(&mut tokens, toks.len(), Reserve::Tokens)?;
            tokens.extend(toks.iter().map(|t| (t.element, t.range.clone())));
        }
        Ok(Highlights { marks, parts, truncated, read_bytes, tokens, heap: bound + charged })
    }
}

/// A value's sizes for its bound: `read_size`'s.
type Size = (usize, u64, usize);

/// The bytes a highlight reads of `value`, at least the bytes the analyzer tokenizes of them
/// (`tokenized_bound`: under `convert=` each element's bytes times the mode's proven growth, so
/// sizing converts nothing and the placement's is a call's one conversion; without, the bytes
/// themselves), and its elements (fixes-fr6 M2). Every term of the bound grows with the
/// tokenized bytes, so charging more than the conversion makes keeps it a bound.
fn read_size(a: &Analyzer, value: &TextValue) -> Size {
    let all = crate::analyzer::elements(value);
    let bytes: usize = read_prefixes(a, all).map(str::len).sum();
    let text = match a.conversion() {
        None => bytes as u64,
        Some(_) => read_prefixes(a, all).fold(0u64, |t, p| t.saturating_add(a.tokenized_bound(p))),
    };
    (bytes, text, all.len())
}

/// The prefixes of `all` a highlight reads: the whole of each element, unless a stacking
/// analyzer's cap cuts them (as `read_elements` cuts them).
fn read_prefixes<'v>(a: &Analyzer, all: &'v [&'v str]) -> impl ExactSizeIterator<Item = &'v str> + 'v {
    let mut left = if a.stacks() { STACKED_TOKENS / a.stack_width() } else { usize::MAX };
    all.iter().map(move |&t| {
        let p = prefix(t, left);
        left -= p.len();
        p
    })
}

/// TIN's merge: within one element, marks that overlap or touch (`next.start <= last.end`)
/// become one, their parts united (ascending) and their terms too (each term as many times as
/// the mark holding it most often has it). `marks` ascending by element and start. Linear: a
/// merged mark's parts are kept as a set as it grows and ordered once when it closes, and its
/// count of each term is kept as it grows. `stop` runs every 4,096 marks (`Interrupted` when it
/// says so).
pub fn merge_touching(marks: &[Mark], stop: &dyn Fn() -> bool) -> io::Result<Vec<Mark>> {
    let _pass = pass();
    let mut out: Vec<Mark> = Vec::new();
    reserve_exact(&mut out, marks.len(), Reserve::Marks)?;
    // the merged mark's count of each term, from its first merge on (until then `first`, the
    // mark that opened it, holds its terms); the count of each term of the mark merged into it
    let (mut have, mut want): (HashMap<&str, usize>, HashMap<&str, usize>) = (HashMap::new(), HashMap::new());
    let mut first: Option<usize> = None;
    // whether the last mark out has merged another, and then the parts it holds (bit p of word
    // p / 64 for part p): those it gains are added once each, ordered when it closes
    let (mut merged, mut held): (bool, Vec<u64>) = (false, Vec::new());
    for (i, m) in marks.iter().enumerate() {
        if i % 4096 == 0 {
            crate::analyzed::polled(stop)?;
        }
        match out.last_mut() {
            Some(last) if last.element == m.element && m.range.start <= last.range.end => {
                last.range.end = last.range.end.max(m.range.end);
                if !merged {
                    for &p in &last.parts {
                        hold(&mut held, p)?;
                    }
                    merged = true;
                }
                for &p in &m.parts {
                    if hold(&mut held, p)? {
                        room(&mut last.parts, Reserve::Marks)?;
                        last.parts.push(p);
                    }
                }
                if let Some(f) = first.take() {
                    have.clear();
                    for t in &marks[f].terms {
                        *count(&mut have, t)? += 1;
                    }
                }
                want.clear();
                for t in &m.terms {
                    let n = count(&mut want, t)?;
                    *n += 1;
                    let n = *n;
                    let h = count(&mut have, t)?;
                    if n > *h {
                        *h = n;
                        room(&mut last.terms, Reserve::Marks)?;
                        last.terms.push(copy_str(t, Reserve::Marks)?);
                    }
                }
            }
            _ => {
                close_parts(&mut out, &mut merged, &mut held);
                first = Some(i);
                out.push(copy_mark(m)?);
            }
        }
    }
    close_parts(&mut out, &mut merged, &mut held);
    Ok(out)
}

/// Part `p` added to the set `held`; whether it is new (the set's room reserved fallibly).
fn hold(held: &mut Vec<u64>, p: u32) -> io::Result<bool> {
    let (word, bit) = (p as usize / 64, 1u64 << (p % 64));
    if word >= held.len() {
        reserve(held, word + 1 - held.len(), Reserve::Marks)?;
        held.resize(word + 1, 0);
    }
    let new = held[word] & bit == 0;
    held[word] |= bit;
    Ok(new)
}

/// The last mark of `out` closed: if it merged others, its parts ascending, each once (the first
/// mark's own may repeat), and the set emptied of them.
fn close_parts(out: &mut [Mark], merged: &mut bool, held: &mut [u64]) {
    if let (true, Some(last)) = (*merged, out.last_mut()) {
        last.parts.sort_unstable();
        last.parts.dedup();
        for &p in &last.parts {
            held[p as usize / 64] &= !(1u64 << (p % 64));
        }
    }
    *merged = false;
}

/// `t`'s count in `m`, its entry made when new (the map's room reserved fallibly).
fn count<'t, 'm>(m: &'m mut HashMap<&'t str, usize>, t: &'t str) -> io::Result<&'m mut usize> {
    if m.len() == m.capacity() && !m.contains_key(t) {
        reserve_map(m, 1, Reserve::Marks)?;
    }
    Ok(m.entry(t).or_default())
}

/// A copy of `m`, fallibly.
fn copy_mark(m: &Mark) -> io::Result<Mark> {
    let mut parts = Vec::new();
    extend(&mut parts, &m.parts, Reserve::Marks)?;
    let mut terms = Vec::new();
    reserve_exact(&mut terms, m.terms.len(), Reserve::Marks)?;
    for t in &m.terms {
        terms.push(copy_str(t, Reserve::Marks)?);
    }
    Ok(Mark { element: m.element, range: m.range.clone(), parts, terms })
}

/// `text` (one element) with `begin` and `end` around each of `marks` (merged, ascending, as
/// `merge_touching` gives them). In `begin`, `$QUERY_PART` becomes the mark's parts' texts
/// (`parts`), each HTML-escaped (`&`, `<`, `>`, `"`, `'`, as `encode_minimal`), in part order with
/// `; ` between them, and `$QUERY_LABEL` their labels, with spaces. The text itself is not escaped
/// (TIN).
pub fn render_tags(text: &str, marks: &[Mark], parts: &[String], begin: &str, end: &str) -> io::Result<String> {
    let _pass = pass();
    let mut out = String::new();
    crate::analyzed::reservation(Reserve::Render)?;
    out.try_reserve_exact(text.len() + marks.len() * (begin.len() + end.len())).map_err(|_| crate::analyzed::out_of_memory(Reserve::Render))?;
    let mut at = 0;
    for m in marks {
        if m.range.start < at || m.range.end > text.len() {
            continue; // not one of `text`'s merged marks
        }
        put(&mut out, &text[at..m.range.start])?;
        fill(&mut out, begin, m, parts)?;
        put(&mut out, &text[m.range.clone()])?;
        put(&mut out, end)?;
        at = m.range.end;
    }
    put(&mut out, &text[at..])?;
    Ok(out)
}

/// `tag` with its placeholders filled for mark `m`, in one pass (a part's text can't add one).
fn fill(out: &mut String, tag: &str, m: &Mark, parts: &[String]) -> io::Result<()> {
    let mut rest = tag;
    while let Some(i) = rest.find('$') {
        put(out, &rest[..i])?;
        let after = &rest[i..];
        let texts = || m.parts.iter().filter_map(|&p| parts.get(p as usize));
        if let Some(r) = after.strip_prefix("$QUERY_PART") {
            for (k, t) in texts().enumerate() {
                if k > 0 {
                    put(out, "; ")?;
                }
                escape_into(out, t)?;
            }
            rest = r;
        } else if let Some(r) = after.strip_prefix("$QUERY_LABEL") {
            for (k, t) in texts().enumerate() {
                if k > 0 {
                    put(out, " ")?;
                }
                put(out, &crate::explain::label(t))?;
            }
            rest = r;
        } else {
            put(out, "$")?;
            rest = &after[1..];
        }
    }
    put(out, rest)
}

/// htmlescape 0.3.1's `encode_minimal` of `t`, which Tantivy's snippets use (the five
/// entities), appended to `out`.
fn escape_into(out: &mut String, mut t: &str) -> io::Result<()> {
    while let Some(i) = t.find(['&', '<', '>', '"', '\'']) {
        put(out, &t[..i])?;
        put(out, match t.as_bytes()[i] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => "&#x27;",
        })?;
        t = &t[i + 1..];
    }
    put(out, t)
}

/// The reservation hook's highlight pass, for the length of a call (tests).
#[cfg(feature = "fail_reservation")]
fn pass() -> crate::oracle::Pass {
    crate::oracle::Pass::enter(crate::oracle::PASS_HIGHLIGHT)
}

/// Without the hook: nothing to enter.
#[cfg(not(feature = "fail_reservation"))]
struct NoPass;

#[cfg(not(feature = "fail_reservation"))]
fn pass() -> NoPass {
    NoPass
}

/// Room for one more item in `v`, reserved fallibly when it is full (amortized growth).
#[inline]
fn room<T>(v: &mut Vec<T>, site: Reserve) -> io::Result<()> {
    if v.len() == v.capacity() {
        reserve(v, 1, site)?;
    }
    Ok(())
}

/// `xs` appended to `v`, the room reserved fallibly when it lacks it.
#[inline]
fn extend<T: Copy>(v: &mut Vec<T>, xs: &[T], site: Reserve) -> io::Result<()> {
    if v.capacity() - v.len() < xs.len() {
        reserve(v, xs.len(), site)?;
    }
    v.extend_from_slice(xs);
    Ok(())
}

/// `s` appended to `out`, the room reserved fallibly when it lacks it.
#[inline]
fn put(out: &mut String, s: &str) -> io::Result<()> {
    if out.capacity() - out.len() < s.len() {
        crate::analyzed::reservation(Reserve::Render)?;
        out.try_reserve(s.len()).map_err(|_| crate::analyzed::out_of_memory(Reserve::Render))?;
    }
    out.push_str(s);
    Ok(())
}

// ---- Tantivy's fragments (pg_search's snippets) over the marks ----

/// One candidate snippet: the bytes `range` of the text, its score (the sum of its marks'), and
/// its marks (document byte ranges, overlapping ones merged, scores summed).
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    pub range: Range<usize>,
    pub score: f32,
    pub marks: Vec<(Range<usize>, f32)>,
}

/// Each mark's range and score (ruling R7): `Σ 1/(1+df(t))` over its terms, in `f32` as
/// Tantivy's `terms_text` weights; `df` None (a standalone call) counts each term as `df = 1`.
pub fn mark_scores(h: &Highlights, df: Option<&dyn Fn(&str) -> u64>) -> io::Result<Vec<(Range<usize>, f32)>> {
    let _pass = pass();
    let weight = |t: &str| 1.0 / (1.0 + df.map_or(1, |df| df(t)) as f32);
    let mut out = Vec::new();
    reserve_exact(&mut out, h.marks.len(), Reserve::Tokens)?;
    out.extend(h.marks.iter().map(|m| (m.range.clone(), m.terms.iter().map(|t| weight(t)).sum())));
    Ok(out)
}

/// Tantivy's `FragmentAccumulator` in bytes over one event per mark (its score) and one per
/// token of the text (`tokens`, their byte ranges: `Highlights::tokens` of a one-element value)
/// that overlaps no mark (no score), in `(start, end)` order (ruling R7): the
/// first fragment opens at byte 0, each later one at the event that overflowed the one before
/// (`end − start > max_bytes`), a fragment ends at the largest end it took, and one is kept when
/// its score is above 0, its marks merged where they overlap (`last.end > start`), scores
/// summed.
pub fn fragments(tokens: impl IntoIterator<Item = Range<usize>>, marks: &[(Range<usize>, f32)], max_bytes: usize) -> io::Result<Vec<Fragment>> {
    let _pass = pass();
    let mut sorted: Vec<&(Range<usize>, f32)> = Vec::new();
    reserve_exact(&mut sorted, marks.len(), Reserve::Tokens)?;
    sorted.extend(marks);
    // in place, equal ones in their order (a stable sort's order, without its buffer)
    sorted.sort_unstable_by_key(|m| (m.0.start, m.0.end, std::ptr::from_ref(*m) as usize));
    // a token is an event of its own unless it overlaps a mark: some mark starting before the
    // token ends ends after it starts (the largest end among the marks starting before it)
    let mut reach = Vec::new();
    reserve_exact(&mut reach, sorted.len(), Reserve::Tokens)?;
    reach.extend(sorted.iter().scan(0, |m, (r, _)| {
        *m = r.end.max(*m);
        Some(*m)
    }));
    let mut lone: Vec<Range<usize>> = Vec::new();
    for t in tokens {
        let k = sorted.partition_point(|(r, _)| r.start < t.end);
        if !t.is_empty() && (k == 0 || reach[k - 1] <= t.start) {
            room(&mut lone, Reserve::Tokens)?;
            lone.push(t);
        }
    }
    drop(reach);
    // equal ones are equal: in place
    lone.sort_unstable_by_key(|t| (t.start, t.end));
    // the events in `(start, end)` order, a mark before a token at equal ones (a stable sort of
    // the marks, then the tokens, would give that order)
    let (mut at_mark, mut at_token) = (sorted.iter().peekable(), lone.iter().peekable());
    let events = std::iter::from_fn(|| match (at_mark.peek(), at_token.peek()) {
        (Some(m), Some(t)) if (t.start, t.end) < (m.0.start, m.0.end) => at_token.next().map(|t| (t.start, t.end, None)),
        (Some(_), _) => at_mark.next().map(|m| (m.0.start, m.0.end, Some(m.1))),
        (None, _) => at_token.next().map(|t| (t.start, t.end, None)),
    });
    let (mut start, mut stop, mut marked) = (0usize, 0usize, Vec::<(Range<usize>, f32)>::new());
    let mut out = Vec::new();
    for (from, to, score) in events {
        if to - start > max_bytes {
            keep(start, stop, std::mem::take(&mut marked), &mut out)?;
            (start, stop) = (from, from);
        }
        stop = stop.max(to);
        if let Some(s) = score {
            room(&mut marked, Reserve::Tokens)?;
            marked.push((from..to, s));
        }
    }
    keep(start, stop, marked, &mut out)?;
    Ok(out)
}

/// The fragment `start..stop` of the marks `marked` (in event order: ascending by start and
/// end), kept when its score is above 0, its marks merged where they overlap
/// (`last.end > start`), scores summed.
fn keep(start: usize, stop: usize, marked: Vec<(Range<usize>, f32)>, out: &mut Vec<Fragment>) -> io::Result<()> {
    if marked.iter().map(|(_, s)| s).sum::<f32>() > 0.0 {
        let mut merged: Vec<(Range<usize>, f32)> = Vec::new();
        reserve_exact(&mut merged, marked.len(), Reserve::Tokens)?;
        for (r, s) in marked {
            match merged.last_mut() {
                Some((last, ls)) if last.end > r.start => {
                    last.end = last.end.max(r.end);
                    *ls += s;
                }
                _ => merged.push((r, s)),
            }
        }
        room(out, Reserve::Tokens)?;
        out.push(Fragment { range: start..stop, score: merged.iter().map(|(_, s)| s).sum(), marks: merged });
    }
    Ok(())
}

/// The highest score; of equal ones the smaller `(start, end)` (Tantivy's
/// `select_best_fragment_combination`).
pub fn best_fragment(f: &[Fragment]) -> Option<&Fragment> {
    f.iter().max_by(|l, r| match l.score.partial_cmp(&r.score).unwrap_or(std::cmp::Ordering::Equal) {
        std::cmp::Ordering::Equal => (r.range.start, r.range.end).cmp(&(l.range.start, l.range.end)),
        c => c,
    })
}

/// Best first (`by_score`, ties to the earlier start) or in text order, then `offset` skipped,
/// then at most `limit` kept, all when `limit` is 0 (Tantivy's `select_top_fragments`).
pub fn top_fragments(f: &[Fragment], limit: usize, offset: usize, by_score: bool) -> io::Result<Vec<&Fragment>> {
    let _pass = pass();
    let mut all: Vec<&Fragment> = Vec::new();
    reserve_exact(&mut all, f.len(), Reserve::Tokens)?;
    all.extend(f);
    // in place, equal ones in their order (a stable sort's order, without its buffer)
    let order = |a: &&Fragment| std::ptr::from_ref(*a) as usize;
    if by_score {
        all.sort_unstable_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then(a.range.start.cmp(&b.range.start)).then(order(a).cmp(&order(b))));
    } else {
        all.sort_unstable_by_key(|f| (f.range.start, order(f)));
    }
    all.drain(..offset.min(all.len()));
    if limit > 0 {
        all.truncate(limit);
    }
    Ok(all)
}

/// Tantivy's `Snippet::to_html`: the fragment's text HTML-escaped (`encode_minimal`'s five
/// entities, R8), `start` and `end` around each mark; marks that only touch stay two.
pub fn fragment_html(text: &str, f: &Fragment, start: &str, end: &str) -> io::Result<String> {
    let _pass = pass();
    let mut out = String::new();
    let mut at = f.range.start;
    for (r, _) in &f.marks {
        escape_into(&mut out, &text[at..r.start])?;
        put(&mut out, start)?;
        escape_into(&mut out, &text[r.clone()])?;
        put(&mut out, end)?;
        at = r.end;
    }
    escape_into(&mut out, &text[at..f.range.end])?;
    Ok(out)
}

/// A token as the index places it, and where its bytes are: `range` in element `element`; its
/// term by number (`Read::terms`).
#[derive(Clone, Debug)]
pub(crate) struct Placed {
    term: u32,
    pos: u32,
    element: u32,
    range: Range<usize>,
}

/// The prefix of a value read for highlights, and its tokens.
struct Read {
    /// Ascending by position (the index's order).
    toks: Vec<Placed>,
    /// Each distinct term, and its number; their bytes.
    terms: HashMap<Box<str>, u32>,
    term_bytes: usize,
    truncated: bool,
    read_bytes: usize,
}

impl Read {
    /// The terms by number.
    fn names(&self) -> io::Result<Vec<&str>> {
        let mut names = Vec::new();
        reserve_exact(&mut names, self.terms.len(), Reserve::Terms)?;
        names.resize(self.terms.len(), "");
        for (t, &k) in &self.terms {
            names[k as usize] = t;
        }
        Ok(names)
    }
}

/// `analyzer::try_place` with byte ranges (ruling R5: `placement_equals_field_tokens` pins it to
/// `try_field_tokens`). A stacking analyzer reads at most `STACKED_TOKENS / stack_width()` bytes,
/// as `words` does, shared by the elements in order (R19).
/// The tokens are held to `most` (the bound's premise): the placed tokens' vector never grows
/// past `most.tokens`, nor the distinct terms' bytes past `most.term_bytes`; an analyzer passing
/// either is refused, as a bug where it was proved and as past the budget where the budget set it
/// (fixes-fr2 F2). The first refusal lets go of what was placed; it is the error returned,
/// whatever the analysis would have met later. A value held to its budget (`Most::held`), where a
/// refusal is the budget's, stops its analysis there: the refusal unwinds to its caller,
/// `Highlighter::highlights_of` (`HeldStop`), so no token is tested for a stop (fixes-fr4 I1).
/// Built with `panic = "abort"`, where that unwind would abort the process, it reads on as a
/// proved value does and returns the same refusal (fixes-fr5). Where the most was proved, a
/// refusal is an allocation failure or a bug: the analysis runs on, every later token refused at
/// once with nothing stored (fixes-fr3 I2).
fn place(a: &Analyzer, gaps: PositionGaps, value: TextValue, most: Most) -> io::Result<Read> {
    let (elements, truncated, read_bytes) = read_elements(a, value)?;
    let (mut toks, mut terms, mut term_bytes) = (Vec::new(), HashMap::new(), 0);
    let (mut held, mut refused) = (most, Ok(()));
    let f = |term: &str, pos: u32, element: u32, range: Range<usize>| {
        #[cfg(feature = "oracle")]
        crate::oracle::placing();
        if let Err(why) = add(&mut toks, &mut terms, &mut term_bytes, held, term, pos, element, range) {
            if refused.is_ok() {
                refused = Err(why.error(most));
                // no term fits: `add` refuses each later token before it stores anything
                (toks, terms, term_bytes, held) = (Vec::new(), HashMap::new(), 1, Most { tokens: 0, term_bytes: 0, ..most });
                if most.held() && cfg!(panic = "unwind") {
                    held_stop(&mut refused);
                }
            }
        }
    };
    let placed = place_each(a, gaps, &elements, f);
    refused?;
    placed?;
    Ok(Read { toks, terms, term_bytes, truncated, read_bytes })
}

/// The unwind of a value held to its budget from the token its budget refused to
/// `Highlighter::highlights_of`, which returns the refusal (`HELD_REFUSAL`; `resume_unwind` skips
/// the panic hook, and a zero-sized payload allocates nothing). Any other panic passes through as
/// it came.
struct HeldStop;

/// The unwind from a held value's refusal (`HeldStop`), its error moved from `refused` to
/// `HELD_REFUSAL`. Out of line and cold, so the placement closure carries one call for it and its
/// code is otherwise the proved path's (fixes-fr5: the thread-local's access inline there cost
/// the short values' snippets).
#[cold]
#[inline(never)]
fn held_stop(refused: &mut io::Result<()>) -> ! {
    HELD_REFUSAL.set(std::mem::replace(refused, Ok(())).err());
    std::panic::resume_unwind(Box::new(HeldStop))
}

thread_local! {
    /// The refusal a `HeldStop` unwinds from, set before it unwinds and taken where it is caught:
    /// unwinding out of `place` drops its locals.
    static HELD_REFUSAL: Cell<Option<io::Error>> = const { Cell::new(None) };
}

/// A placed token added, its term numbered (a new one copied); every buffer grown fallibly, and
/// held to `most`. The token past `most.tokens` is refused after its term is numbered: a value
/// held to its budget is bounded as a token more (`heap_bound::bound`, fixes-fr4).
#[allow(clippy::too_many_arguments)]
fn add(toks: &mut Vec<Placed>, terms: &mut HashMap<Box<str>, u32>, term_bytes: &mut usize, most: Most, term: &str, pos: u32, element: u32, range: Range<usize>) -> Result<(), Refused> {
    let term = match terms.get(term) {
        Some(&k) => k,
        None => {
            *term_bytes += term.len();
            if *term_bytes > most.term_bytes {
                return Err(Refused::Terms);
            }
            if terms.len() == terms.capacity() {
                reserve_map(terms, 1, Reserve::Terms).map_err(Refused::Alloc)?;
            }
            let k = terms.len() as u32;
            terms.insert(copy_str(term, Reserve::Terms).map_err(Refused::Alloc)?.into_boxed_str(), k);
            k
        }
    };
    if toks.len() == toks.capacity() {
        if toks.len() >= most.tokens {
            return Err(Refused::Tokens);
        }
        let to = (2 * toks.capacity()).max(4).min(most.tokens);
        reserve_exact(toks, to - toks.len(), Reserve::Placed).map_err(Refused::Alloc)?;
    }
    toks.push(Placed { term, pos, element, range });
    Ok(())
}

/// Why `add` refused a token, allocating nothing (`place` makes the error of the first): past the
/// most's tokens or its distinct terms' bytes, or a reservation the allocator refused.
#[derive(Debug)]
enum Refused {
    Tokens,
    Terms,
    Alloc(io::Error),
}

impl Refused {
    fn error(self, most: Most) -> io::Error {
        match self {
            Refused::Tokens => past_bound("its tokens", most.tokens_proven, most),
            Refused::Terms => past_bound("its distinct terms' bytes", most.terms_proven, most),
            Refused::Alloc(e) => e,
        }
    }
}

/// An analyzer that yielded more than its most (`Most`) of `what`, refused before anything past
/// the bound is stored: a bitbm25 bug where `Analyzer::most` proved it (`proven`), past the budget
/// where the budget set it.
fn past_bound(what: &str, proven: bool, most: Most) -> io::Error {
    if !proven {
        return crate::analyzed::over_budget();
    }
    crate::refused(io::ErrorKind::Other, "highlight-analysis-past-bound", format!("the analyzer yielded more than the highlight's heap bound allows for {what}, {} tokens and {} bytes of distinct terms (a bitbm25 bug)", most.tokens, most.term_bytes), None)
}

/// Each element of `value` as highlights read it: whole, unless the analyzer stacks tokens, when
/// the elements share `STACKED_TOKENS / stack_width()` bytes in order (each cut on a character
/// boundary; empty once they are spent). Also whether that cut anything, and the bytes read.
fn read_elements<'v>(a: &Analyzer, value: TextValue<'v>) -> io::Result<(Vec<&'v str>, bool, usize)> {
    let one;
    let all: &[&'v str] = match value {
        TextValue::One(t) => {
            one = [t];
            &one
        }
        TextValue::Many(ts) => ts,
    };
    let mut budget = if a.stacks() { STACKED_TOKENS / a.stack_width() } else { usize::MAX };
    let (mut elements, mut read_bytes, mut total) = (Vec::new(), 0, 0);
    reserve_exact(&mut elements, all.len(), Reserve::Placed)?;
    for &t in all {
        let p = prefix(t, budget);
        budget -= p.len();
        (read_bytes, total) = (read_bytes + p.len(), total + t.len());
        elements.push(p);
    }
    Ok((elements, read_bytes < total, read_bytes))
}

/// Calls `f` with each token of `value` as the index places it (`try_field_tokens`: positions
/// with increment-0 stacking and, under `Preserve`, kept gaps), its array element and its byte
/// range in that element, over the prefix highlights read (a stacking analyzer's input is capped,
/// so the tokens are bounded whatever the text). Returns whether the cap cut the value, and the
/// bytes read; `row-positions-over-limit` where the positions pass the builder's limit (I21).
pub fn placed_tokens(a: &Analyzer, gaps: PositionGaps, value: TextValue, f: impl FnMut(&str, u32, u32, Range<usize>)) -> io::Result<(bool, usize)> {
    let (elements, truncated, read_bytes) = read_elements(a, value)?;
    place_each(a, gaps, &elements, f)?;
    Ok((truncated, read_bytes))
}

/// `analyzer::try_place`, with each token's element and byte range.
fn place_each(a: &Analyzer, gaps: PositionGaps, elements: &[&str], f: impl FnMut(&str, u32, u32, Range<usize>)) -> io::Result<()> {
    crate::analyzer::try_place_each(a, gaps, elements, f).map_err(|_| crate::analyzer::positions_over_limit(crate::analyzer::position_overflow_text()))
}

/// A row's tokens indexed for marking.
struct Row<'a> {
    toks: &'a [Placed],
    /// The terms by number, and their numbers.
    names: &'a [&'a str],
    terms: &'a HashMap<Box<str>, u32>,
    /// `Highlighter::regexes`.
    regexes: &'a [(String, Pattern)],
    /// The tokens of each term, by its number, ascending; none in a row that marks nothing.
    at: Vec<Vec<u32>>,
    /// Terms (tokens) in the row, and the position extent (past the last position, or the
    /// length if that is more), as the index and `Matcher` count them.
    len: u32,
    extent: u32,
}

impl<'a> Row<'a> {
    /// `toks` indexed by term, each term's list sized exactly, when the row marks (`mark`).
    fn of(toks: &'a [Placed], names: &'a [&'a str], terms: &'a HashMap<Box<str>, u32>, regexes: &'a [(String, Pattern)], mark: bool) -> io::Result<Row<'a>> {
        let mut at = Vec::new();
        if mark {
            let mut count: Vec<u32> = Vec::new();
            reserve_exact(&mut count, names.len(), Reserve::Rows)?;
            count.resize(names.len(), 0);
            for t in toks {
                count[t.term as usize] += 1;
            }
            reserve_exact(&mut at, names.len(), Reserve::Rows)?;
            for &n in &count {
                let mut v = Vec::new();
                reserve_exact(&mut v, n as usize, Reserve::Rows)?;
                at.push(v);
            }
            for (i, t) in toks.iter().enumerate() {
                at[t.term as usize].push(i as u32);
            }
        }
        let len = toks.len() as u32;
        Ok(Row { toks, names, terms, regexes, at, len, extent: toks.last().map_or(0, |t| t.pos + 1).max(len) })
    }

    /// The tokens of term `t`, ascending.
    fn term_tokens(&self, t: &str) -> &[u32] {
        self.terms.get(t).and_then(|&k| self.at.get(k as usize)).map_or(&[], Vec::as_slice)
    }

    /// The tokens a span slot's query matches (a term, a pattern, an OR of them, unscored or
    /// boosted), appended to `out` unsorted.
    fn slot_tokens(&self, q: &Query, out: &mut Vec<u32>) -> io::Result<()> {
        match q {
            Query::Term(t) => extend(out, self.term_tokens(t), Reserve::Slots)?,
            Query::Or(qs) => {
                for q in qs {
                    self.slot_tokens(q, out)?;
                }
            }
            Query::Unscored { inner, .. } | Query::Boost(inner, _) => self.slot_tokens(inner, out)?,
            Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => self.pattern_tokens(q, out)?,
            // not slot queries (QL never puts them in a slot; a span lowers AT LEAST to an OR of spans)
            Query::And(_) | Query::Not(_) | Query::Phrase(_) | Query::Span(_) | Query::All | Query::AnyTerm | Query::AtLeast { .. } => {}
        }
        Ok(())
    }

    /// The tokens whose term pattern node `q` matches, appended to `out`.
    fn pattern_tokens(&self, q: &Query, out: &mut Vec<u32>) -> io::Result<()> {
        // the matcher built every pattern of the query, so this one builds; a regular expression
        // is the one it compiled, with a search state of its own
        let compiled = match q {
            Query::Regex(text) => self.regexes.iter().find(|(t, _)| t == text).map(|(_, m)| m.clone()),
            _ => None,
        };
        if let Some(mut m) = compiled.or_else(|| q.pattern().ok().flatten()) {
            for (t, ts) in self.names.iter().zip(&self.at) {
                if m.matches(t.as_bytes()) {
                    extend(out, ts, Reserve::Slots)?;
                }
            }
        }
        Ok(())
    }
}

/// The positions in `row` of a slot query's tokens, ascending without repeats (for the property
/// test against `Query::matches`).
#[cfg(test)]
fn slot_positions(q: &Query, row: &Row, out: &mut Vec<u32>) {
    let mut ts = Vec::new();
    row.slot_tokens(q, &mut ts).unwrap();
    out.extend(ts.iter().map(|&i| row.toks[i as usize].pos));
    out.sort_unstable();
    out.dedup();
}

/// A mark before parts are joined: one part, and the tokens it holds that a part matched (a
/// stretch of `Walk::held`).
pub(crate) struct RawMark {
    element: u32,
    range: Range<usize>,
    part: u32,
    toks: Range<usize>,
}

/// The query walk: in a matching row (`mark`), collects the parts' marks, each part numbered as
/// `Shape::of` numbered its node (`ids`, read in the order the walk visits the nodes).
struct Walk<'r> {
    row: &'r Row<'r>,
    ids: &'r [u32],
    next: usize,
    raw: Vec<RawMark>,
    /// The tokens of each raw mark, one mark's after another's (kept only for marks' `terms`).
    held: Vec<u32>,
    mark: bool,
    /// The tokens that have later pieces of their word after them, ascending: none until a mark needs one
    /// (`find_cut`).
    cut: Option<Vec<u32>>,
    /// Whether marks get their terms (a snippet scores them): else no token is held.
    terms: bool,
    /// What the budget leaves past the bound, what has been charged against it, and the
    /// caller's cost per mark and term (fixes-fr2 F2).
    left: u64,
    charged: u64,
    then: &'r Downstream,
}

impl Walk<'_> {
    /// The next part node's number: the walk visits the nodes as `Shape::of` did.
    #[inline]
    fn part(&mut self) -> u32 {
        let id = self.ids[self.next];
        self.next += 1;
        id
    }

    /// `bytes` charged against what the budget leaves, before what they stand for is added.
    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        self.left = self.left.checked_sub(bytes).ok_or_else(crate::analyzed::over_budget)?;
        self.charged += bytes;
        Ok(())
    }

    /// Lists the tokens that later pieces of a long word (empty ranges at its end) come after, once a call.
    /// Few texts have any, so nothing is kept for it as the tokens are read; the list is charged past the
    /// bound.
    #[cold]
    #[inline(never)]
    fn find_cut(&mut self) -> io::Result<()> {
        if self.cut.is_none() {
            let toks = self.row.toks;
            let cut = || (1..toks.len()).filter(|&i| toks[i].range.is_empty() && !toks[i - 1].range.is_empty()).map(|i| i as u32 - 1);
            let (n, mut found) = (cut().count(), Vec::new());
            self.charge((n * std::mem::size_of::<u32>()) as u64)?;
            reserve_exact(&mut found, n, Reserve::Marks)?;
            found.extend(cut());
            self.cut = Some(found);
        }
        Ok(())
    }

    /// The bytes of the word that token `i` is of: its own, or for a later piece (after `find_cut`) those of
    /// the last token before it that has any. (Its own too where that one ends elsewhere: a character can be
    /// rewritten to a stopword, which is dropped, and more.)
    fn word(&self, i: usize) -> Range<usize> {
        let (t, cut) = (&self.row.toks[i], self.cut.as_deref().unwrap_or(&[]));
        let word = match cut.partition_point(|&w| (w as usize) < i) {
            k if k > 0 && t.range.is_empty() => &self.row.toks[cut[k - 1] as usize],
            _ => t,
        };
        if (word.element, word.range.end) == (t.element, t.range.end) { word.range.clone() } else { t.range.clone() }
    }

    /// One mark per token, for a term or pattern part (in the bound: no charge).
    fn tokens(&mut self, part: u32, toks: &[u32]) -> io::Result<()> {
        for &i in toks {
            let t = &self.row.toks[i as usize];
            let mut range = t.range.clone();
            if range.is_empty() {
                self.find_cut()?;
                range = self.word(i as usize);
                if range.is_empty() {
                    continue;
                }
            }
            let from = self.held.len();
            if self.terms {
                room(&mut self.held, Reserve::Marks)?;
                self.held.push(i);
            }
            room(&mut self.raw, Reserve::Marks)?;
            self.raw.push(RawMark { element: t.element, range, part, toks: from..self.held.len() });
        }
        Ok(())
    }

    fn query(&mut self, q: &Query) -> io::Result<()> {
        let row = self.row;
        match q {
            Query::Term(t) => {
                let p = self.part();
                if self.mark {
                    self.tokens(p, row.term_tokens(t))?;
                }
            }
            Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => {
                let p = self.part();
                if self.mark {
                    let mut toks = Vec::new();
                    row.pattern_tokens(q, &mut toks)?;
                    self.tokens(p, &toks)?;
                }
            }
            Query::Unscored { inner, .. } | Query::Boost(inner, _) => self.query(inner)?,
            Query::Or(qs) if crate::explain::fuzzy_literal(qs).is_some() => {
                // QL's `t~N`: one part, marking `t` and its expansions
                let p = self.part();
                if self.mark {
                    let mut toks = Vec::new();
                    row.slot_tokens(q, &mut toks)?;
                    self.tokens(p, &toks)?;
                }
            }
            // an AT LEAST marks as an OR: every kid (Lead's rule)
            Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => {
                for q in qs {
                    self.query(q)?;
                }
            }
            Query::Not(_) | Query::All | Query::AnyTerm => {}
            Query::Phrase(ws) => {
                let p = self.part();
                if self.mark && !ws.is_empty() {
                    let s = phrase_span(ws);
                    self.span(&s, &s, p)?;
                }
            }
            Query::Span(s) => {
                let p = self.part();
                if self.mark {
                    self.span(s, s, p)?;
                }
            }
        }
        Ok(())
    }

    /// Lead's `collect_span_marks`: the marks of span `node` under the participating span `part`.
    fn span(&mut self, node: &Span, part: &Span, label: u32) -> io::Result<()> {
        for_each_witness(node, part, &mut |p| self.intervals(p, label))
    }

    /// One mark per interval of `part` (per element it touches).
    fn intervals(&mut self, part: &Span, label: u32) -> io::Result<()> {
        let mut n = 0;
        // a witness span can pass the compile limits its query was checked against: Lead marks
        // nothing there either
        let Ok(prog) = part.compile(&mut |_| {
            n += 1;
            n - 1
        }) else {
            return Ok(());
        };
        let (lists, matched) = slot_lists(self.row, part)?;
        let mut ivs = Vec::new();
        prog.intervals(&mut crate::span::Scratch::default(), &|k| lists[k].as_slice(), self.row.len, self.row.extent, &mut ivs);
        for (s, e) in ivs {
            self.interval_marks(&matched, s, e, label)?;
        }
        Ok(())
    }

    /// The marks of interval `[s, e]` (inclusive positions), of part `part`: one per element it
    /// touches, from the element's first token in it to its last (ruling R1). At the interval's
    /// own ends the bytes are those of the tokens there that a slot matched (`matched`,
    /// ascending; R28: the smallest start, the largest end); at an element boundary inside it,
    /// of every token at that position. Its tokens are the matched ones inside.
    fn interval_marks(&mut self, matched: &[u32], s: u32, e: u32, part: u32) -> io::Result<()> {
        let toks = self.row.toks;
        let (lo, hi) = (toks.partition_point(|t| t.pos < s), toks.partition_point(|t| t.pos <= e));
        let hit = |i: usize| matched.binary_search(&(i as u32)).is_ok();
        let mut g = lo;
        while g < hi {
            let element = toks[g].element;
            let end = g + toks[g..hi].partition_point(|t| t.element == element);
            let (p0, p1) = (toks[g].pos, toks[end - 1].pos);
            // the run's tokens at its first position and at its last (it is ascending by
            // position); at an interval's end only the matched ones, when there are some
            let first = || (g..end).take_while(|&i| toks[i].pos == p0);
            let last = || (g..end).rev().take_while(|&i| toks[i].pos == p1);
            if first().any(|i| toks[i].range.is_empty()) {
                self.find_cut()?;
            }
            let start = if p0 == s { first().filter(|&i| hit(i)).map(|i| self.word(i).start).min() } else { None };
            let start = start.or_else(|| first().map(|i| self.word(i).start).min()).unwrap_or(0);
            let stop = if p1 == e { last().filter(|&i| hit(i)).map(|i| toks[i].range.end).max() } else { None };
            let stop = stop.or_else(|| last().map(|i| toks[i].range.end).max()).unwrap_or(0);
            if start < stop {
                // past the bound: how many intervals overlap is the document's
                self.charge(crate::heap_bound::mark_charge(self.then))?;
                let from = self.held.len();
                if self.terms {
                    let inside = &matched[matched.partition_point(|&i| (i as usize) < g)..matched.partition_point(|&i| (i as usize) < end)];
                    self.charge(inside.len() as u64 * crate::heap_bound::HELD_CHARGE)?;
                    extend(&mut self.held, inside, Reserve::Marks)?;
                }
                room(&mut self.raw, Reserve::Marks)?;
                self.raw.push(RawMark { element, range: start..stop, part, toks: from..self.held.len() });
            }
            g = end;
        }
        Ok(())
    }

    /// Has the marks `g` of one long word hold one piece of it, the first that terms and patterns matched.
    /// (With a phrase's among them, which holds several, each keeps its own. A span's can hold none.)
    #[cold]
    fn one_piece(&self, g: &mut [RawMark]) {
        if g.iter().any(|r| r.toks.len() > 1) {
            return;
        }
        let token = |r: &RawMark| self.held[r.toks.clone()].first().copied();
        let Some(first) = g.iter().filter(|r| !r.toks.is_empty()).min_by_key(|r| token(r)).map(|r| r.toks.clone()) else { return };
        for r in g {
            if token(r).is_some_and(|i| self.row.toks[i as usize].range.is_empty()) {
                r.toks = first.clone();
            }
        }
    }

    /// The raw marks, those of one element and range joined, ascending.
    fn finish(&mut self) -> io::Result<Vec<Mark>> {
        let mut raw = std::mem::take(&mut self.raw);
        // in place: the marks of equal element and range are joined, their parts and tokens sorted
        raw.sort_unstable_by_key(|r| (r.element, r.range.start, r.range.end));
        let same = |a: &RawMark, b: &RawMark| a.element == b.element && a.range == b.range;
        if self.cut.is_some() && self.terms {
            raw.chunk_by_mut(same).for_each(|g| self.one_piece(g));
        }
        let mut out = Vec::new();
        reserve_exact(&mut out, raw.chunk_by(same).count(), Reserve::Marks)?;
        let mut toks: Vec<u32> = Vec::new();
        // past the bound: the terms' lengths are the document's. Each term copied is a held
        // token's, once a mark; when every held token at the longest term's charge fits what the
        // budget leaves, the copies are charged at once after, at their exact charge, else each
        // before it is made (fixes-fr3: a charge a term was most of what finding 2 cost a dense
        // highlight)
        let each = self.terms && !self.all_terms_fit();
        let (mut copied, mut copied_bytes) = (0, 0);
        for g in raw.chunk_by(same) {
            let mut parts = Vec::new();
            reserve_exact(&mut parts, g.len(), Reserve::Marks)?;
            parts.extend(g.iter().map(|r| r.part));
            parts.sort_unstable();
            parts.dedup();
            let mut terms = Vec::new();
            if self.terms {
                toks.clear();
                for r in g {
                    extend(&mut toks, &self.held[r.toks.clone()], Reserve::Marks)?;
                }
                toks.sort_unstable();
                toks.dedup();
                if each {
                    self.charge(toks.len() as u64 * std::mem::size_of::<String>() as u64)?;
                }
                reserve_exact(&mut terms, toks.len(), Reserve::Marks)?;
                for &i in &toks {
                    let t = self.row.names[self.row.toks[i as usize].term as usize];
                    if each {
                        self.charge(crate::heap_bound::terms_charge(1, t.len(), self.then) - std::mem::size_of::<String>() as u64)?;
                    }
                    copied_bytes += t.len();
                    terms.push(copy_str(t, Reserve::Marks)?);
                }
                copied += toks.len();
            }
            out.push(Mark { element: g[0].element, range: g[0].range.clone(), parts, terms });
        }
        if self.terms && !each {
            self.charge(crate::heap_bound::terms_charge(copied, copied_bytes, self.then))?;
        }
        Ok(out)
    }

    /// Whether every held token's term, at the charge of the row's longest term, fits what the
    /// budget leaves: then no copy of a mark's terms can pass it.
    fn all_terms_fit(&self) -> bool {
        let longest = self.row.names.iter().map(|t| t.len()).max().unwrap_or(0);
        crate::heap_bound::terms_charge(self.held.len(), self.held.len().saturating_mul(longest), self.then) <= self.left
    }
}

/// Lead's `collect_span_marks` walk: `f` over each participating span whose intervals mark,
/// for span `node` under the participating span `part` (a relation's other side under its
/// witness). The marking walk and the heap bound's shape both follow it.
pub(crate) fn for_each_witness(node: &Span, part: &Span, f: &mut dyn FnMut(&Span) -> io::Result<()>) -> io::Result<()> {
    let witness = |w: fn(Box<Span>, Box<Span>) -> Span, other: &Span| w(Box::new(other.clone()), Box::new(part.clone()));
    match node {
        Span::Before(a, b) => {
            for_each_witness(a, part, f)?;
            for_each_witness(b, &witness(Span::After, b), f)
        }
        Span::After(a, b) => {
            for_each_witness(a, part, f)?;
            for_each_witness(b, &witness(Span::Before, b), f)
        }
        Span::Containing(big, little) => {
            for_each_witness(big, part, f)?;
            for_each_witness(little, &witness(Span::ContainedBy, little), f)
        }
        Span::ContainedBy(little, big) => {
            for_each_witness(little, part, f)?;
            for_each_witness(big, &witness(Span::Containing, big), f)
        }
        Span::Overlapping(a, b) => {
            for_each_witness(a, part, f)?;
            for_each_witness(b, &witness(Span::Overlapping, b), f)
        }
        // the excluded side counts by its absence: nothing of it is marked
        Span::NotContaining(a, _) | Span::NotContainedBy(a, _) | Span::NonOverlapping(a, _) => for_each_witness(a, part, f),
        // filters: `part` already carries them
        Span::Gaps { inner, .. } | Span::MaxWidth(_, inner) | Span::Window(_, inner) => for_each_witness(inner, part, f),
        Span::Slot(_) | Span::AllAt(_) | Span::Ordered(_) | Span::Unordered(_) | Span::Or(_) => f(part),
        Span::Whole | Span::Empty => Ok(()),
    }
}

/// A phrase as the span QL collapses into it: its words at consecutive positions.
pub(crate) fn phrase_span(ws: &[String]) -> Span {
    Span::Gaps { lo: 0, hi: 0, inner: Box::new(Span::Ordered(ws.iter().map(|w| Span::Slot(Query::Term(w.clone()))).collect())) }
}

/// Each slot's positions in the row (ascending, no repeats), in the order `compile` numbers the
/// slots, and every token some slot matched (ascending).
fn slot_lists(row: &Row, s: &Span) -> io::Result<(Vec<Vec<u32>>, Vec<u32>)> {
    let (mut lists, mut matched, mut toks) = (Vec::new(), Vec::new(), Vec::new());
    for q in s.slot_queries() {
        toks.clear();
        row.slot_tokens(q, &mut toks)?;
        let mut at = Vec::new();
        reserve_exact(&mut at, toks.len(), Reserve::Slots)?;
        at.extend(toks.iter().map(|&i| row.toks[i as usize].pos));
        at.sort_unstable();
        at.dedup();
        room(&mut lists, Reserve::Slots)?;
        lists.push(at);
        extend(&mut matched, &toks, Reserve::Slots)?;
    }
    matched.sort_unstable();
    matched.dedup();
    Ok((lists, matched))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{corpus, random_query};
    use crate::{for_each_match, Index};
    use std::cmp::Reverse;

    /// The most `a` yields for `value`, as a highlight holds it to.
    fn most_of(a: &Analyzer, value: TextValue) -> Most {
        let (_, text, elements) = read_size(a, &value);
        a.most(text, elements as u64).expect("a proved bound")
    }

    /// A small deterministic generator (xorshift).
    pub(super) struct Rng(pub(super) u64);
    impl Rng {
        pub(super) fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }
    }

    /// A random value of 1-3 elements over `t0..t9`, `the`, punctuation and a multibyte word.
    fn random_value(r: &mut Rng) -> Vec<String> {
        const WORDS: [&str; 15] = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8", "t9", "the", ",", "é", "Tée", "t1.t2"];
        (0..1 + r.next(3)).map(|_| (0..r.next(8)).map(|_| WORDS[r.next(WORDS.len() as u64) as usize]).collect::<Vec<_>>().join(["", " ", "  ", " - "][r.next(4) as usize])).collect()
    }

    /// A field highlighter's remembered bounds are its highlighter's, and so are its highlights
    /// and refusals, their heap included (fixes-fr2 F2; its short values' slots are no call's,
    /// fixes-fr8): 300 values of 1-3 elements twice over (most share a slot with others, their
    /// sizes apart by a multiple of the slots), with and without tokens, under three budgets and
    /// three downstreams, through three analyzers.
    #[test]
    fn field_highlighter_remembers_exact_bounds() {
        let mut r = Rng(0x9E3779B97F4A7C15);
        let mut refused = 0;
        for form in ["whitespace", "standard stem=english", "ngram ngram=2,3"] {
            let a: Analyzer = form.parse().unwrap();
            let q = Query::parse_tin_leaf(&a, PositionGaps::default(), "t1 OR \"t2 t3\"", &Default::default()).unwrap().0;
            let hl = Highlighter::new(std::slice::from_ref(&q)).unwrap();
            let fh = FieldHighlighter::new(hl.clone(), a.clone(), PositionGaps::default());
            let values: Vec<Vec<String>> = (0..300).map(|_| random_value(&mut r)).collect();
            for _ in 0..2 {
                for (i, v) in values.iter().enumerate() {
                    let els: Vec<&str> = v.iter().map(String::as_str).collect();
                    let value = TextValue::Many(&els);
                    let then = Downstream { fixed: (i % 3) as u64 * 100, per_mark: 64, ..Downstream::default() };
                    for with_tokens in [false, true] {
                        assert_eq!(fh.bound(&value, with_tokens, &then), hl.bound(&a, &value, with_tokens, &then), "{form}: {v:?}");
                        for bytes in [u64::MAX, 1 << 16, 1 << 13] {
                            let budget = Budget { bytes, then };
                            match (fh.highlights_within(value, with_tokens, &budget), hl.highlights_within(&a, PositionGaps::default(), value, with_tokens, &budget)) {
                                (Ok(got), Ok(want)) => assert_eq!(got, want, "{form}: {v:?}"),
                                (Err(got), Err(want)) => {
                                    assert_eq!((got.kind(), got.to_string()), (want.kind(), want.to_string()), "{form}: {v:?}");
                                    refused += 1;
                                }
                                (got, want) => panic!("{form}: {v:?}: {got:?} against {want:?}"),
                            }
                        }
                    }
                }
            }
            assert!(fh.short.get().is_some(), "{form}: two short values collided, so the slots are built");
        }
        assert!(refused > 0, "no value refused: the budgets test nothing");
    }

    /// fixes-fr10: a value whose worst case passes the budget is held to it as it is read, so its
    /// bound fills the budget; beside anything its host keeps, it was refused whatever it needed.
    /// 40 kB of words, a third of what the budget holds: highlighted the same beside 100,000 bytes,
    /// within what they leave, and refused only beside more than leaves it room.
    #[test]
    fn a_held_value_fits_beside_what_its_host_keeps() {
        let fh = FieldHighlighter::new(Highlighter::new(&[Query::Term("wall".into())]).unwrap(), Analyzer::default(), PositionGaps::Collapse);
        let text = "wall ".to_string() + &"lorem ipsum dolor sit amet ".repeat(1500);
        let (value, budget) = (TextValue::One(&text), Budget { bytes: 6 << 20, ..Budget::NONE });
        assert!(fh.bound(&value, true, &budget.then) > budget.bytes, "its worst case fits, so it isn't held");
        let whole = fh.highlights_within(value, true, &budget).unwrap();
        let beside = fh.highlights_beside(value, true, &budget, 100_000).unwrap();
        assert_eq!((&beside.marks, &beside.tokens), (&whole.marks, &whole.tokens));
        assert!(beside.marks.len() == 1 && beside.heap + 100_000 <= budget.bytes, "a heap of {} beside 100,000", beside.heap);
        let e = fh.highlights_beside(value, true, &budget, budget.bytes - whole.heap / 2).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::QuotaExceeded);
    }

    #[test]
    fn placement_equals_field_tokens() {
        let mut r = Rng(0x2545F4914F6CDD1D);
        let forms = ["whitespace", "standard", "standard stop=english", "ngram ngram=2,3"];
        for i in 0..2_000 {
            let v = random_value(&mut r);
            let els: Vec<&str> = v.iter().map(String::as_str).collect();
            let a: Analyzer = forms[i % forms.len()].parse().unwrap();
            for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
                let mut want = Vec::new();
                crate::analyzer::try_field_tokens(&a, gaps, TextValue::Many(&els), |t, p| want.push((t.to_string(), p))).unwrap();
                // held to the analyzer's proved most: a value past it would be refused here
                let read = place(&a, gaps, TextValue::Many(&els), most_of(&a, TextValue::Many(&els))).unwrap();
                let names = read.names().unwrap();
                let got: Vec<(String, u32)> = read.toks.iter().map(|t| (names[t.term as usize].to_string(), t.pos)).collect();
                assert_eq!(got, want, "{v:?} {gaps:?} {}", forms[i % forms.len()]);
            }
        }
    }

    #[test]
    fn tokens_equal_the_analyzers_over_the_bytes_read() {
        // `fragments` cuts at `Highlights::tokens`: they must be the analyzer's own tokens of the
        // prefix read, as a second analysis of it would give (a capped n-gram text included)
        let mut r = Rng(0x9E3779B97F4A7C15);
        let forms = ["whitespace", "standard", "standard stop=english", "ngram ngram=2,3", "ngram ngram=1,255"];
        let hl = Highlighter::new(&[Query::Term("t1".into())]).unwrap();
        for i in 0..2_000 {
            let mut text = random_value(&mut r).join(" ");
            if i % 100 == 0 {
                text = text.repeat(5_000);
            }
            let a: Analyzer = forms[i % forms.len()].parse().unwrap();
            let h = hl.highlights(&a, PositionGaps::Collapse, TextValue::One(&text)).unwrap();
            let mut want = Vec::new();
            a.for_each_token(&text[..h.read_bytes], |_, range, _| want.push((0, range)));
            assert_eq!(h.tokens, want, "{text:?} {}", forms[i % forms.len()]);
        }
    }

    /// The words `highlight` should return for a row with these terms, as their numbers: its rules
    /// applied one word at a time.
    fn brute(q: &Query, terms: &[String]) -> Vec<usize> {
        fn lit(q: &Query, terms: &[String], i: usize) -> bool {
            match q {
                Query::Term(t) => terms[i] == *t,
                // an occurrence holding word i starts k words before it, for a k below the phrase's length
                Query::Phrase(p) => (0..p.len().min(i + 1)).any(|k| terms[i - k..].starts_with(p)),
                Query::And(qs) | Query::Or(qs) => qs.iter().any(|q| lit(q, terms, i)),
                Query::Not(_) => false,
                pattern => pattern.pattern().unwrap().is_some_and(|mut m| m.matches(terms[i].as_bytes())),
            }
        }
        if !q.matches(terms) {
            return Vec::new();
        }
        (0..terms.len()).filter(|&i| lit(q, terms, i)).collect()
    }

    /// What `snippet` should return, given where the words are and which are highlighted: every
    /// stretch from the start of a word to the end of a word is tried.
    fn brute_snippet(text: &str, words: &[Range<usize>], lit: &[Range<usize>], max: usize) -> String {
        let count = |s: &Range<usize>| lit.iter().filter(|l| s.start <= l.start && l.end <= s.end).count();
        let stretches = words.iter().flat_map(|a| words.iter().map(move |b| a.start..b.end));
        let fitting = stretches.filter(|s| s.start < s.end && s.len() <= max);
        // the most highlighted words, then the earliest start, then the longest
        let best = if text.len() <= max { Some(0..text.len()) } else { fitting.max_by_key(|s| (count(s), Reverse(s.start), s.end)) };
        let Some(best) = best.filter(|s| count(s) > 0) else { return String::new() };
        let mut out = String::new();
        for (i, c) in text[best.clone()].char_indices() {
            let at = best.start + i;
            out.extend(lit.iter().any(|l| l.start == at).then_some("<b>"));
            out.push(c);
            out.extend(lit.iter().any(|l| l.end == at + c.len_utf8()).then_some("</b>"));
        }
        out
    }

    /// A row's terms (t0..t299, as `corpus` makes them) written so that the standard analyzer reads
    /// the same terms back: in capitals, with accents, in fullwidth forms, each followed by one of
    /// `between`. Also where each word went.
    fn dress(terms: &[String], seed: u64, between: &[&str]) -> (String, Vec<Range<usize>>) {
        let mut s = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (mut text, mut spans) = (String::from("¡"), Vec::new());
        for term in terms {
            let start = text.len();
            match next() % 5 {
                0 => text.push_str(term),
                1 => text.push_str(&term.to_uppercase()),
                2 => text.extend(["t\u{301}", &term[1..]]), // an accent to fold away
                3 => text.extend(["Ť", &term[1..]]),        // lowercased, then folded
                _ => text.extend(["T\u{30c}", &term[1..]]), // decomposed, uppercase: lowercased, then folded
            }
            spans.push(start..text.len());
            text.push_str(between[(next() % between.len() as u64) as usize]);
        }
        (text, spans)
    }

    #[test]
    fn highlights_and_snippets_match_brute_force() {
        let (ws, std) = (Analyzer::whitespace(), Analyzer::default());
        let en = "standard stem=english stop=english".parse::<Analyzer>().unwrap();
        let punct = [" ", ", ", " — ", "\n", "。", " (", ") ", " ℃ ", "\u{3000}", "-", "/", "!? "];
        // and stopwords, which `en` drops: phrases run across them, and snippets are cut around them
        let stops: Vec<&str> = punct.iter().copied().chain([" the ", " of THE ", ", and "]).collect();
        let maxes = [0, 1, 2, 3, 4, 6, 9, 13, 20, 31, 50, 80, 130, 210, 500];
        // rows that match, rows that don't though they hold a term of the query, rows with a
        // phrase's word outside the phrase; snippets shorter than their text, and with no room
        let (mut matched, mut silent, mut stray, mut cut, mut unfit) = (0, 0, 0, 0, 0);
        let docs = corpus(60, 77, 40);
        let index = Index::build(&docs);
        for (d, doc) in docs.iter().enumerate() {
            let terms: Vec<String> = doc.split(' ').map(String::from).collect();
            // where the words are: a space apart as `corpus` wrote them, and as `dress` put them
            let mut spaced: Vec<Range<usize>> = Vec::new();
            for t in &terms {
                let at = spaced.last().map_or(0, |last| last.end + 1);
                spaced.push(at..at + t.len());
            }
            let (dressed, dressed_at) = dress(&terms, d as u64, &punct);
            let (stopped, stopped_at) = dress(&terms, d as u64, &stops);
            assert_eq!(std.terms(&dressed), terms, "{dressed:?}");
            assert_eq!(en.terms(&stopped), terms, "{stopped:?}");
            let texts = [(&ws, &doc[..], &spaced), (&std, &dressed[..], &dressed_at), (&en, &stopped[..], &stopped_at)];
            // a run of the row's own words, so that phrases occur; now and then of one word
            let own = Query::Phrase(terms[d % (terms.len() - 1)..].iter().take(1 + d % 4).cloned().collect());
            let queries = (0..40).flat_map(|seed| {
                let random = random_query(d as u64 * 100 + seed, (seed % 5) as u32);
                let either = Query::Or(vec![random.clone(), own.clone()]);
                [random.clone(), either, Query::And(vec![own.clone(), Query::Not(Box::new(random))])]
            });
            // true of every row, but `check` refuses a NOT among ORed parts, so nothing is highlighted
            let refused = Query::Or(vec![own.clone(), Query::Not(Box::new(own.clone()))]);
            for (n, q) in queries.chain([own.clone(), refused]).enumerate() {
                let want = brute(&q, &terms);
                let positive = q.positive_terms();
                let present = terms.iter().filter(|t| positive.contains(&t.as_str())).count();
                matched += !want.is_empty() as u32;
                silent += (want.is_empty() && present > 0) as u32;
                stray += (!want.is_empty() && want.len() < present) as u32;
                // a search finds the row exactly when there is something to highlight in it
                let mut found = false;
                let searched = for_each_match(&[(&index, &[])], &q, |id| found |= id == d as u64);
                assert_eq!((found, searched.is_ok()), (!want.is_empty(), q.check().is_ok()), "{q:?} in {doc:?}");
                for (analyzer, text, words) in texts {
                    let lit: Vec<Range<usize>> = want.iter().map(|&i| words[i].clone()).collect();
                    assert_eq!(highlight(analyzer, &q, text), lit, "{q:?} in {text:?}");
                    let edge = [text.len(), text.len() - 1]; // the text just fits; it is a byte too long
                    for &max in maxes.iter().skip(n % 3).step_by(3).chain(&edge) {
                        let got = snippet(analyzer, &q, text, max, "<b>", "</b>");
                        assert_eq!(got, brute_snippet(text, words, &lit, max), "{max} bytes of {text:?} for {q:?}");
                        let bare = got.replace("<b>", "").replace("</b>", "");
                        assert!(bare.len() <= max && text.contains(&bare), "{max} bytes of {text:?} for {q:?}: {got:?}");
                        cut += (!bare.is_empty() && bare.len() < text.len()) as u32;
                        unfit += (bare.is_empty() && !lit.is_empty()) as u32;
                    }
                }
            }
        }
        let enough = matched > 2_000 && silent > 500 && stray > 1_000 && cut > 10_000 && unfit > 3_000;
        assert!(enough, "the generator exercises every case: {matched} {silent} {stray} {cut} {unfit}");
    }

    /// A word over `maxtoken` is highlighted by a match on any of its pieces, once and whole, and snippets
    /// are cut around it as around any word.
    #[test]
    fn any_piece_highlights_its_word() {
        let a: Analyzer = "whitespace maxtoken=4".parse().unwrap();
        let mut r = Rng(0x2545F4914F6CDD1D);
        let mut later = 0; // rows where only later pieces match some word
        for _ in 0..3_000 {
            let letters = |r: &mut Rng, n: u64| (0..n).map(|_| ["a", "b"][r.next(2) as usize]).collect::<String>();
            let (mut text, mut words, mut terms, mut word_of) = (String::new(), Vec::new(), Vec::new(), Vec::new());
            for w in 0..1 + r.next(6) as usize {
                let n = 1 + r.next(14);
                let word = letters(&mut r, n);
                text += [" ", "", "  "][if w == 0 { 1 } else { 2 * r.next(2) as usize }];
                words.push(text.len()..text.len() + word.len());
                for piece in word.as_bytes().chunks(4) {
                    terms.push(String::from_utf8(piece.to_vec()).unwrap());
                    word_of.push(w);
                }
                text += &word;
            }
            assert_eq!(a.terms(&text), terms);
            let from = r.next(terms.len() as u64) as usize;
            let own = Query::Phrase(terms[from..].iter().take(1 + r.next(4) as usize).cloned().collect());
            let n = 1 + r.next(4);
            let term = letters(&mut r, n);
            let one = match r.next(4) {
                0 => Query::Prefix(term),
                1 => Query::Fuzzy { term, distance: 1, prefix: 0, transpositions: false },
                2 => Query::Wildcard(format!("{term}*")),
                _ => Query::Term(term),
            };
            for q in [own.clone(), one.clone(), Query::Or(vec![own.clone(), one.clone()]), Query::And(vec![one, Query::Not(Box::new(own))])] {
                let hit = brute(&q, &terms);
                let mut lit: Vec<usize> = hit.iter().map(|&i| word_of[i]).collect();
                lit.dedup();
                later += lit.iter().any(|&w| !hit.contains(&word_of.iter().position(|&x| x == w).unwrap())) as u32;
                let lit: Vec<Range<usize>> = lit.into_iter().map(|w| words[w].clone()).collect();
                assert_eq!(highlight(&a, &q, &text), lit, "{q:?} in {text:?}");
                for max in [0, 3, 7, 12, 20, 40, text.len()] {
                    assert_eq!(snippet(&a, &q, &text, max, "<b>", "</b>"), brute_snippet(&text, &words, &lit, max), "{max} bytes of {text:?} for {q:?}");
                }
            }
        }
        assert!(later > 1_000, "only {later} rows matched later pieces alone");
    }

    /// Every token without bytes of its own, a word's later piece or another token of one character or phrase
    /// that was rewritten, ends where the last one with bytes does, whose word it is: also where dictionary
    /// words come before the word that holds them, and where several tokens share one range.
    #[test]
    fn empty_ranges_follow_their_word() {
        let (jieba, convert) = (cfg!(feature = "jieba"), cfg!(feature = "chinese-convert"));
        let forms = [
            (true, "standard maxtoken=4"),
            (true, "source_code maxtoken=4"),
            (true, "standard stem=english stop=english maxtoken=4"),
            (jieba, "jieba maxtoken=6"),
            (jieba, "jieba maxtoken=4"),
            (jieba, "jieba search_mode=off maxtoken=6"),
            (convert, "chinese_compatible convert=s2twp maxtoken=4"),
            (jieba && convert, "jieba convert=s2twp maxtoken=6"),
            (jieba && convert, "jieba convert=t2s maxtoken=4"),
            (cfg!(feature = "lindera-ja"), "lindera_ja nfkc=on maxtoken=4"),
            (cfg!(feature = "lindera-ja"), "lindera_ja nfkc=on maxtoken=6"),
        ];
        let texts = ["中华人民共和国的软件和互联网程序员", "鼠標裏面的矽二極管 abcdefghij 軟體", "㍿ﾊﾝﾊﾞｰｸﾞ㌔㍍ ㍻時代 abcdefghij ㋿", "getHTTPServerNames the running_internationalization", "ＦＵＬＬＷＩＤＴＨ㍿㍿ ﷺ x"];
        for form in forms.into_iter().filter(|f| f.0).map(|f| f.1) {
            let (a, mut empty): (Analyzer, _) = (form.parse().unwrap(), 0);
            for text in texts {
                let value = TextValue::One(text);
                let toks = place(&a, PositionGaps::Collapse, value, Most::UNBOUNDED).unwrap().toks;
                for (i, t) in toks.iter().enumerate().filter(|(_, t)| t.range.is_empty()) {
                    let word = toks[..i].iter().rev().find(|t| !t.range.is_empty()).unwrap_or_else(|| panic!("{form}: {text}: token {i} is of no word"));
                    assert_eq!(word.range.end, t.range.end, "{form}: {text}: token {i}");
                    empty += 1;
                }
            }
            assert!(empty > 0, "{form}: no token without bytes");
        }
        if jieba {
            let (a, text) = ("jieba maxtoken=6".parse::<Analyzer>().unwrap(), "中华人民共和国");
            for q in [Query::Term("人民".into()), Query::Term("国".into()), Query::Prefix("共和".into())] {
                let h = highlights(&a, PositionGaps::Collapse, TextValue::One(text), std::slice::from_ref(&q)).unwrap();
                let merged = merge_touching(&h.marks, &|| false).unwrap();
                assert_eq!((merged.iter().map(|m| m.range.clone()).collect::<Vec<_>>(), highlight(&a, &q, text)), (vec![0..21], vec![0..21]), "{q:?}");
            }
        }
    }

    /// The same through the marks of the SQL functions. Of what each mark scores by, a word's pieces count
    /// as one term, the first that a part matched, but for a phrase's, which it has all of.
    #[test]
    fn any_piece_marks_its_word() {
        let long = "x".repeat(257);
        let text = format!("{long} y x {long} {long}y");
        let word = |at: usize| at..at + 257;
        let (one, two, three) = (word(0), word(262), 520..778);
        let marks = |form: &str, q: &str| {
            let a: Analyzer = form.parse().unwrap();
            let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, q, &Default::default()).unwrap().0;
            let h = highlights(&a, PositionGaps::Collapse, TextValue::One(&text), &[q]).unwrap();
            h.marks.into_iter().map(|m| (m.range, m.terms.iter().map(|t| if t.len() == 256 { "x256" } else { &t[..] }).collect::<Vec<_>>().join(" "))).collect::<Vec<_>>()
        };
        let m = |r: &Range<usize>, terms: &str| (r.clone(), terms.to_string());
        for form in ["standard", "whitespace maxtoken=256"] {
            assert_eq!(marks(form, "x"), [m(&one, "x"), m(&(260..261), "x"), m(&two, "x")]);
            assert_eq!(marks(form, "xy"), [m(&three, "xy")]);
            assert_eq!(marks(form, "x*"), [m(&one, "x256"), m(&(260..261), "x"), m(&two, "x256"), m(&three, "x256")]);
            assert_eq!(marks(form, "xz~1"), [m(&one, "x"), m(&(260..261), "x"), m(&two, "x"), m(&three, "xy")]);
            assert_eq!(marks(form, "\"x y\""), [m(&(0..259), "x y")]);
            assert_eq!(marks(form, &format!("\"y x {long}\"")), [m(&(258..519), "y x x256 x")]);
            assert_eq!(marks(form, &format!("\"{long}\"")), [m(&one, "x256 x"), m(&two, "x256 x")]);
            assert_eq!(marks(form, &format!("x* OR \"{long}\"")), [m(&one, "x256 x"), m(&(260..261), "x"), m(&two, "x256 x"), m(&three, "x256")]);
            assert_eq!(marks(form, "x OR xy OR xxx*"), [m(&one, "x256"), m(&(260..261), "x"), m(&two, "x256"), m(&three, "x256")]);
            // (from the second word's last piece to the third's first)
            assert_eq!(marks(form, "x THEN/0 xxx*"), [m(&(260..519), "x x256"), m(&(262..778), "x x256")]);
        }
        // a word that isn't cut in pieces is marked by what it was cut to, or has no term
        assert_eq!(marks("standard long=truncate", "x"), [m(&(260..261), "x")]);
        assert_eq!(marks("standard long=truncate", "x*").len(), 4);
        assert_eq!(marks("standard long=discard", "x*"), [m(&(260..261), "x")]);
    }

    /// A span can mark a word that none of its slots matched: here the whole row, for a `*` that encloses
    /// no zz. Such a mark holds no token, and beside marks that a term or a pattern made by the word's
    /// pieces, in either order, the word still scores as the first of those.
    #[test]
    fn a_mark_without_tokens_beside_a_piece() {
        let a: Analyzer = "whitespace maxtoken=256".parse().unwrap();
        let long = "x".repeat(257);
        let row = "([(* NOT ENCLOSES zz) qq] IN FIRST 9 WORDS)";
        for (q, terms) in [
            (row.to_string(), &[][..]),
            (format!("x OR {row}"), &["x"]),
            (format!("{row} OR x"), &["x"]),
            (format!("x* OR {row}"), &[&long[..256]]),
            (format!("{row} OR x*"), &[&long[..256]]),
            (format!("x OR {row} OR xx*"), &[&long[..256]]),
            (format!("x OR {row} OR \"{long}\""), &[&long[..256], "x"]),
        ] {
            let parsed = Query::parse_tin_leaf(&a, PositionGaps::Collapse, &q, &Default::default()).unwrap().0;
            let h = highlights(&a, PositionGaps::Collapse, TextValue::One(&long), &[parsed]).unwrap();
            let [mark] = &h.marks[..] else { panic!("{q}: {:?}", h.marks) };
            assert_eq!((mark.range.clone(), &mark.terms[..]), (0..257, &terms.iter().map(|t| t.to_string()).collect::<Vec<_>>()[..]), "{q}");
        }
    }

    #[test]
    fn highlight_examples() {
        let ws = Analyzer::whitespace();
        let hl = |q: &str, text: &str| highlight(&ws, &Query::parse(&ws, q).unwrap(), text);
        // a phrase highlights each place it occurs, overlapping ones too, and its words nowhere else
        assert_eq!(hl("\"t0 t0\"", "t0 t0 t0 t1 t0"), [0..2, 3..5, 6..8]);
        assert_eq!(hl("\"t0 t1\"", "t1 t0 t1 t0"), [3..5, 6..8]);
        // ... unless the query also has the word as a term
        assert_eq!(hl("\"t0 t1\" OR t0", "t1 t0 t1 t0"), [3..5, 6..8, 9..11]);
        // a row that doesn't match highlights nothing, though it holds t0
        assert!(hl("t0 AND t9", "t0 t1").is_empty());
        assert!(hl("\"t1 t0\"", "t0 t1").is_empty());
        assert!(hl("t0 AND -t1", "t0 t1").is_empty());
        // nothing under a NOT is highlighted: here t1
        assert_eq!(hl("t0 AND -(t1 AND t2)", "t0 t1 t0"), [0..2, 6..8]);
        // every part of an OR is highlighted, also one that doesn't match by itself
        assert_eq!(hl("t0 OR (t1 AND t9)", "t0 t1"), [0..2, 3..5]);
        assert!(hl("t0", "").is_empty());
        // queries only code can build: a phrase of one word is that word, a phrase of none is nothing
        let (t0, none) = (Query::Term("t0".into()), Query::Phrase(vec![]));
        assert_eq!(highlight(&ws, &Query::Phrase(vec!["t0".into()]), "t0 t1 t0"), [0..2, 6..8]);
        assert_eq!(highlight(&ws, &Query::Or(vec![none.clone(), t0.clone()]), "t0 t1 t0"), [0..2, 6..8]);
        for q in [none, Query::Or(vec![]), Query::Not(Box::new(t0))] {
            assert!(highlight(&ws, &q, "t0 t1").is_empty(), "{q:?}");
        }
        // a pattern highlights every word whose term it matches, but not under a NOT
        let lit = |q: &str, text: &'static str| hl(q, text).into_iter().map(|span| &text[span]).collect::<Vec<_>>();
        let text = "inter internal intern extern interest";
        assert_eq!(lit("inter*", text), ["inter", "internal", "intern", "interest"]);
        assert_eq!(lit("i?ter?", text), ["intern"]);
        assert_eq!(lit("extern~", text), ["extern"]);
        assert_eq!(lit("extern~2", text), ["intern", "extern"]);
        assert_eq!(lit("/int.r.*l/", text), ["internal"]);
        assert_eq!(lit("extern OR /x+/", text), ["extern"]);
        assert!(lit("extern AND -inter*", text).is_empty());
        assert_eq!(lit("intern AND -/x.*/", "intern internal"), ["intern"]);
        assert!(lit("intern AND -/x.*/", "intern xylophone internal").is_empty());

        // the standard analyzer: the words as they are written, whatever their case, accents or endings
        let words = |config: &str, q: &str, text: &'static str| {
            let a = config.parse::<Analyzer>().unwrap();
            highlight(&a, &Query::parse(&a, q).unwrap(), text).into_iter().map(|span| &text[span]).collect::<Vec<_>>()
        };
        assert_eq!(words("standard", "cafe", "Café, CAFÉ and cafe\u{301}!"), ["Café", "CAFÉ", "cafe\u{301}"]);
        let en = "standard stem=english stop=english";
        assert_eq!(words(en, "run", "The dog RUNS; dogs were running, he ran."), ["RUNS", "running"]);
        // a stopword between a phrase's words is not in the way, and is not highlighted
        assert_eq!(words(en, "\"dogs running\"", "Run, dog! The dogs were running."), ["dogs", "running"]);
    }

    /// A snippet's mark terms are charged exactly whichever way they are counted (fixes-fr3): with
    /// room for every held token at the longest term's charge, at once after they are copied,
    /// else each before it is copied. A budget of exactly the heap counted without a limit admits
    /// the highlight with that heap (its terms counted each), and a byte less refuses it.
    #[test]
    fn mark_terms_charged_exactly() {
        for form in ["whitespace", "whitespace maxtoken=4"] {
            let a: Analyzer = form.parse().unwrap();
            let text = "a abcdefghijklmnop a b a abcdefghijklmnop ".repeat(50);
            let q = Query::parse_tin_leaf(&a, PositionGaps::default(), "a OR abcdefghijklmnop OR \"a b\" OR ijkl", &Default::default()).unwrap().0;
            let hl = Highlighter::new(&[q]).unwrap();
            let then = Downstream { per_mark: 64, per_term: 40, per_term_byte: 2, ..Downstream::default() };
            let within = |bytes: u64| hl.highlights_within(&a, PositionGaps::default(), TextValue::One(&text), true, &Budget { bytes, then });
            let all = within(u64::MAX).unwrap();
            assert!(all.marks.iter().any(|m| m.terms.len() > 1), "a phrase mark holds two terms");
            let exact = within(all.heap).map(|h| (h.heap, h.marks == all.marks));
            assert_eq!(exact.map_err(|e| e.kind()), Ok((all.heap, true)), "admitted at the heap counted without a limit");
            assert_eq!(within(all.heap - 1).map(|h| h.heap).map_err(|e| e.kind()), Err(io::ErrorKind::QuotaExceeded), "refused a byte under it");
        }
    }

    /// Two words of 100,000 pieces, each of which a pattern matches, take what the pieces do as words of
    /// their own: a piece's word is looked up, not walked back to.
    #[test]
    fn words_of_many_pieces_take_linear_time() {
        let a: Analyzer = "whitespace maxtoken=4".parse().unwrap();
        let pieces: Vec<String> = (0..100_000u32).map(|i| format!("{:04x}", i % 65_536)).collect();
        let hl = Highlighter::new(&[Query::Wildcard("*".into())]).unwrap();
        let time = |text: &str, marks: usize| {
            let run = || {
                let t = std::time::Instant::now();
                assert_eq!(hl.highlights(&a, PositionGaps::Collapse, TextValue::One(text)).unwrap().marks.len(), marks);
                t.elapsed()
            };
            (0..3).map(|_| run()).min().unwrap()
        };
        let (long, apart) = (time(&[pieces.concat(), pieces.concat()].join(" "), 2), time(&[pieces.join(" "), pieces.join(" ")].join(" "), 200_000));
        assert!(long < apart * 3 + std::time::Duration::from_millis(50), "two words of 100,000 pieces in {long:?}, the pieces apart in {apart:?}");
    }

    #[test]
    fn highlight_overlapping_ranges() {
        // queries are parsed with the search analyzer an autocomplete field has: standard
        let search = Analyzer::default();
        let hl = |form: &str, q: &str, text: &'static str| {
            let a: Analyzer = form.parse().unwrap();
            highlight(&a, &Query::parse(&search, q).unwrap(), text).into_iter().map(|s| &text[s]).collect::<Vec<_>>()
        };
        // only the matching gram is lit, not the grams overlapping it
        assert_eq!(hl("ngram ngram=3,3", "bcd", "abcdef"), ["bcd"]);
        let edge = "edge_ngram ngram=2,10";
        assert_eq!(hl(edge, "\"hello world\"", "say hello world"), ["hello", "world"]);
        assert!(hl(edge, "\"world hello\"", "say hello world").is_empty());
        assert_eq!(hl(edge, "he*", "hello there"), ["hello"]);
        assert_eq!(hl(edge, "hel", "hello there"), ["hel"]);
        // overlapping ranges at increment 1 (ngram with min = max): two lit grams that overlap
        // merge, and snippets don't cut backwards
        assert_eq!(hl("ngram ngram=2,2", "bc OR cd", "abcdef"), ["bcd"]);
        // snippets over overlapping ranges never panic nor cut a character
        for form in ["ngram ngram=1,3", "ngram ngram=2,2", "ngram ngram=3,3", edge] {
            let a: Analyzer = form.parse().unwrap();
            for (q, text) in [("bcd", "abcdef"), ("bc OR cd", "abcdef"), ("βγ", "αβγδεζ"), ("he*", "hello there"), ("\"hello world\"", "say hello world")] {
                let q = Query::parse(&search, q).unwrap();
                for max in 0..=16 {
                    let got = snippet(&a, &q, text, max, "[", "]");
                    let bare = got.replace(['[', ']'], "");
                    assert!(bare.len() <= max && text.contains(&bare), "{form} {max} {text}: {got}");
                }
            }
        }
    }

    #[test]
    fn stacked_highlights_are_bounded() {
        // a long text, the widest n-grams, and a query of many phrases: bounded time, and nothing
        // lit past the prefix read
        let a: Analyzer = "ngram ngram=1,255".parse().unwrap();
        let text = "abcdefghij ".repeat(100_000);
        let phrases: Vec<String> = (0..50).map(|i| format!("\"{}\"", &"abcdefghij"[i % 5..i % 5 + 3])).collect();
        let q = Query::parse(&Analyzer::default(), &phrases.join(" OR ")).unwrap();
        let start = std::time::Instant::now();
        let lit = highlight(&a, &q, &text);
        assert!(start.elapsed() < std::time::Duration::from_secs(5), "{:?}", start.elapsed());
        assert!(!lit.is_empty() && lit.iter().all(|r| r.end <= STACKED_TOKENS / 255));
        // a text inside the budget is read whole: the same answer as before the bound
        let small = "abcdefghij ".repeat(10);
        let q = Query::parse(&Analyzer::default(), "def").unwrap();
        assert_eq!(highlight(&a, &q, &small).len(), 10);
    }

    #[test]
    fn repetitive_rows_take_linear_time() {
        // A row of one word repeated: every place in it starts a near miss of `near`, which a search
        // never checks as the row has no `b`, and an occurrence of the last phrase. Finding a phrase's
        // places, to light them or to see that a NOT holds, must not cost the row's length times the
        // phrase's.
        let ws = Analyzer::whitespace();
        let row = "a ".repeat(40_000);
        let near = format!("\"{}b\"", "a ".repeat(19_999));
        for q in [format!("a OR {near}"), format!("a AND -{near}"), format!("\"{}\"", "a ".repeat(20_000))] {
            let q = Query::parse(&ws, &q).unwrap();
            let start = std::time::Instant::now();
            assert_eq!(highlight(&ws, &q, &row).len(), 40_000);
            assert!(start.elapsed() < std::time::Duration::from_millis(250), "{:?}", start.elapsed());
        }
    }

    #[test]
    fn snippet_examples() {
        let sn = |config: &str, q: &str, text: &str, max: usize| {
            let a = config.parse::<Analyzer>().unwrap();
            snippet(&a, &Query::parse(&a, q).unwrap(), text, max, "[", "]")
        };
        let ws = |q: &str, text: &str, max: usize| sn("whitespace", q, text, max);
        // the stretch with the most highlighted words, not the first that has one
        assert_eq!(ws("a", "a x x x x a a a", 5), "[a] [a] [a]");
        assert_eq!(ws("a", "x x a x x a x x", 7), "[a] x x [a]");
        // of equally good stretches the earliest, as long as fits
        assert_eq!(ws("a", "x x a x x a x x", 6), "x x [a]");
        assert_eq!(ws("a", "x x a x x a x x", 5), "x x [a]");
        // text that fits comes back whole; a byte more and it is cut to its words
        assert_eq!(ws("a", " x a  ", 6), " x [a]  ");
        assert_eq!(ws("a", " x a  ", 5), "x [a]");
        // nothing for a row that doesn't match, or when no highlighted word fits
        assert_eq!(ws("b", "a x", 100), "");
        assert_eq!(ws("abcdefghij", "abcdefghij x abc", 10), "[abcdefghij]");
        assert_eq!(ws("abcdefghij", "abcdefghij x abc", 9), "");
        assert_eq!(ws("abcdefghij abc", "abcdefghij x abc", 0), "");
        // the first highlighted word is too long, a later one fits
        assert_eq!(ws("abcdefghij abc", "abcdefghij x abc", 5), "x [abc]");
        // characters of several bytes are never cut: these words are 6 bytes each
        let greek = "αβγ δεζ ηθι";
        assert_eq!(ws("δεζ", greek, 20), "αβγ [δεζ] ηθι");
        assert_eq!(ws("δεζ", greek, 19), "αβγ [δεζ]");
        assert_eq!(ws("δεζ", greek, 12), "[δεζ]");
        assert_eq!(ws("δεζ", greek, 6), "[δεζ]");
        assert_eq!(ws("δεζ", greek, 5), "");
        // the standard analyzer: punctuation stays where it is, and goes at the cut ends
        let spanish = "¿Dónde está el café?"; // 24 bytes
        assert_eq!(sn("standard", "cafe", spanish, 24), "¿Dónde está el [café]?");
        assert_eq!(sn("standard", "cafe", spanish, 23), "Dónde está el [café]");
        assert_eq!(sn("standard", "cafe", spanish, 9), "el [café]");
        // a stretch starts and ends at words the analyzer keeps, so not at a stopword
        let en = "standard stem=english stop=english";
        assert_eq!(sn(en, "mats", "The cat sat on the mat.", 14), "sat on the [mat]");
        assert_eq!(sn(en, "mats", "The cat sat on the mat.", 13), "[mat]");
    }

    /// A span slot's positions are non-empty exactly when the row matches the slot query.
    #[test]
    fn slot_positions_agree_with_matches() {
        let mut r = Rng(0xDA942042E4DD58B5);
        fn slot(r: &mut Rng, depth: u32) -> Query {
            let t = |r: &mut Rng| format!("t{}", r.next(10));
            let q = match r.next(if depth == 0 { 6 } else { 8 }) {
                0 => Query::Term(t(r)),
                1 => Query::Prefix(format!("t{}", r.next(3))),
                2 => Query::Wildcard(format!("t?{}", ["", "*"][r.next(2) as usize])),
                3 => Query::Fuzzy { term: t(r), distance: r.next(2) as u32, prefix: 1, transpositions: false },
                4 => Query::Range { lower: Some(t(r)), upper: [None, Some(t(r))][r.next(2) as usize].clone() },
                5 => Query::Regex(format!("t[0-{}]", r.next(10))),
                _ => Query::Or((0..1 + r.next(3)).map(|_| slot(r, depth - 1)).collect()),
            };
            match r.next(4) {
                0 => Query::Unscored { inner: Box::new(q), src: None },
                _ => q,
            }
        }
        for _ in 0..5_000 {
            let q = slot(&mut r, 2);
            let terms: Vec<String> = (0..r.next(8)).map(|_| format!("t{}", r.next(10))).collect();
            let (mut toks, mut ids, mut bytes) = (Vec::new(), HashMap::new(), 0);
            for (i, t) in terms.iter().enumerate() {
                add(&mut toks, &mut ids, &mut bytes, Most::UNBOUNDED, t, i as u32, 0, 0..1).unwrap();
            }
            let read = Read { toks, terms: ids, term_bytes: bytes, truncated: false, read_bytes: 0 };
            let names = read.names().unwrap();
            let row = Row::of(&read.toks, &names, &read.terms, &[], true).unwrap();
            let mut at = Vec::new();
            slot_positions(&q, &row, &mut at);
            assert_eq!(!at.is_empty(), q.matches(&terms), "{q:?} on {terms:?}");
        }
    }

    // ---- Task A3: the brute reference and the property test ----

    /// A placed token with its term's text: what the brute reference reads.
    struct Tok {
        term: String,
        pos: u32,
        element: u32,
        range: Range<usize>,
    }

    /// The marks `highlights` should give, by enumeration: every token a term or pattern node
    /// matches (its own loop over the placed tokens), and for spans the witness intervals of
    /// QL's `span::brute` (never `Prog::intervals`) over the same participating and witness
    /// spans, turned into bytes by its own loop (R28). Whether the row matches is the
    /// `Matcher`'s (`Query::matches` ignores `Preserve` gaps).
    pub(crate) fn brute_marks(analyzer: &Analyzer, gaps: PositionGaps, value: TextValue, q: &Query) -> Vec<(u32, Range<usize>)> {
        let read = place(analyzer, gaps, value, most_of(analyzer, value)).unwrap();
        let names = read.names().unwrap();
        // (a later piece of a long word is placed with an empty range at its end: here with the word's, the
        // last range before it that isn't empty)
        let mut word = (0, 0..0);
        let mut whole = |t: &Placed| {
            if !t.range.is_empty() {
                word = (t.element, t.range.clone());
            }
            if (word.0, word.1.end) == (t.element, t.range.end) { word.1.clone() } else { t.range.clone() }
        };
        let toks: &[Tok] = &read.toks.iter().map(|t| Tok { term: names[t.term as usize].to_string(), pos: t.pos, element: t.element, range: whole(t) }).collect::<Vec<_>>();
        // the matcher analyzes the elements read itself, apart from `place`
        let (elements, _, _) = read_elements(analyzer, value).unwrap();
        if !q.matcher().unwrap().matches_value(analyzer, gaps, TextValue::Many(&elements)).unwrap() {
            return Vec::new();
        }
        let mut out = std::collections::BTreeSet::new();
        // tokens a slot or leaf query matches, by a loop over every token
        fn hits(q: &Query, toks: &[Tok]) -> Vec<usize> {
            let one = |q: &Query, t: &Tok| match q {
                Query::Term(w) => *w == t.term,
                p => p.pattern().unwrap().is_some_and(|mut m| m.matches(t.term.as_bytes())),
            };
            fn leaves<'q>(q: &'q Query, out: &mut Vec<&'q Query>) {
                match q {
                    Query::Or(qs) => qs.iter().for_each(|q| leaves(q, out)),
                    Query::Unscored { inner, .. } | Query::Boost(inner, _) => leaves(inner, out),
                    q => out.push(q),
                }
            }
            let mut ls = Vec::new();
            leaves(q, &mut ls);
            (0..toks.len()).filter(|&i| ls.iter().any(|l| one(l, &toks[i]))).collect()
        }
        fn spans(node: &Span, part: &Span, toks: &[Tok], out: &mut std::collections::BTreeSet<(u32, usize, usize)>) {
            let w = |f: fn(Box<Span>, Box<Span>) -> Span, other: &Span| f(Box::new(other.clone()), Box::new(part.clone()));
            match node {
                Span::Before(a, b) => {
                    spans(a, part, toks, out);
                    spans(b, &w(Span::After, b), toks, out);
                }
                Span::After(a, b) => {
                    spans(a, part, toks, out);
                    spans(b, &w(Span::Before, b), toks, out);
                }
                Span::Containing(a, b) => {
                    spans(a, part, toks, out);
                    spans(b, &w(Span::ContainedBy, b), toks, out);
                }
                Span::ContainedBy(a, b) => {
                    spans(a, part, toks, out);
                    spans(b, &w(Span::Containing, b), toks, out);
                }
                Span::Overlapping(a, b) => {
                    spans(a, part, toks, out);
                    spans(b, &w(Span::Overlapping, b), toks, out);
                }
                Span::NotContaining(a, _) | Span::NotContainedBy(a, _) | Span::NonOverlapping(a, _) => spans(a, part, toks, out),
                Span::Gaps { inner, .. } | Span::MaxWidth(_, inner) | Span::Window(_, inner) => spans(inner, part, toks, out),
                Span::Whole | Span::Empty => {}
                Span::Slot(_) | Span::AllAt(_) | Span::Ordered(_) | Span::Unordered(_) | Span::Or(_) => {
                    let mut n = 0;
                    let Ok(prog) = part.compile(&mut |_| {
                        n += 1;
                        n - 1
                    }) else {
                        return;
                    };
                    let slot_hits: Vec<Vec<usize>> = part.slot_queries().iter().map(|q| hits(q, toks)).collect();
                    let lists: Vec<Vec<u32>> = slot_hits.iter().map(|h| {
                        let mut p: Vec<u32> = h.iter().map(|&i| toks[i].pos).collect();
                        p.dedup();
                        p
                    }).collect();
                    let matched: HashSet<usize> = slot_hits.into_iter().flatten().collect();
                    let len = toks.len() as u32;
                    let extent = toks.last().map_or(0, |t| t.pos + 1).max(len);
                    for (s, e) in crate::span::brute(&prog, &|k| lists[k].as_slice(), len, extent) {
                        // per element: its tokens in [s, e]; the ends' bytes from matched tokens there
                        let mut by_el: std::collections::BTreeMap<u32, Vec<usize>> = Default::default();
                        for (i, t) in toks.iter().enumerate() {
                            if s <= t.pos && t.pos <= e {
                                by_el.entry(t.element).or_default().push(i);
                            }
                        }
                        for (el, idx) in by_el {
                            let first = idx.iter().map(|&i| toks[i].pos).min().unwrap();
                            let last = idx.iter().map(|&i| toks[i].pos).max().unwrap();
                            let pick = |p: u32, edge: bool| {
                                let all: Vec<usize> = idx.iter().copied().filter(|&i| toks[i].pos == p).collect();
                                let hit: Vec<usize> = all.iter().copied().filter(|i| matched.contains(i)).collect();
                                if edge && !hit.is_empty() { hit } else { all }
                            };
                            let a = pick(first, first == s).iter().map(|&i| toks[i].range.start).min().unwrap();
                            let b = pick(last, last == e).iter().map(|&i| toks[i].range.end).max().unwrap();
                            if a < b {
                                out.insert((el, a, b));
                            }
                        }
                    }
                }
            }
        }
        fn walk(q: &Query, toks: &[Tok], out: &mut std::collections::BTreeSet<(u32, usize, usize)>) {
            match q {
                Query::Term(_) | Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => {
                    for i in hits(q, toks) {
                        if !toks[i].range.is_empty() {
                            out.insert((toks[i].element, toks[i].range.start, toks[i].range.end));
                        }
                    }
                }
                Query::Unscored { inner, .. } | Query::Boost(inner, _) => walk(inner, toks, out),
                Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| walk(q, toks, out)),
                Query::Not(_) | Query::All | Query::AnyTerm => {}
                Query::Phrase(ws) if ws.is_empty() => {}
                Query::Phrase(ws) => {
                    let s = phrase_span(ws);
                    spans(&s, &s, toks, out);
                }
                Query::Span(s) => spans(s, s, toks, out),
            }
        }
        walk(q, toks, &mut out);
        out.into_iter().map(|(e, a, b)| (e, a..b)).collect()
    }

    /// Random TINQL over `t0..t9`: terms, phrases with `_` and slop, wildcards, fuzzy terms,
    /// ranges, `MATCHES`, `NEAR/n`, `THEN/n`, `WITHIN`, the five relations and the three `NOT`
    /// forms TINQL has, `IN FIRST/LAST n WORDS`, lists, `ALL OF`, `AT LEAST n OF`, `AND`/`OR`/`AND NOT`, `*`.
    fn random_tinql(seed: u64, depth: u32) -> String {
        fn gen(r: &mut Rng, depth: u32, span: bool) -> String {
            // few words, so relations and phrases often hold in random rows
            let t = |r: &mut Rng| format!("t{}", r.next(5));
            if depth == 0 || r.next(3) == 0 {
                return match r.next(12) {
                    0 => format!("\"{} {}\"", t(r), t(r)),
                    1 => format!("\"{} _ {}\"", t(r), t(r)),
                    2 => format!("\"{} {}\"~{}", t(r), t(r), r.next(3)),
                    3 => format!("t{}*", r.next(5)),
                    4 => format!("*{}", r.next(5)),
                    5 => format!("t?{}", ["", "1"][r.next(2) as usize]),
                    6 => format!("{}~1", t(r)),
                    7 => format!("[t{} TO t{}]", r.next(3), 2 + r.next(3)),
                    8 => format!("MATCHES t[0-{}]", r.next(5)),
                    9 if !span => "*".to_string(),
                    _ => t(r),
                };
            }
            let a = gen(r, depth - 1, true);
            let b = gen(r, depth - 1, true);
            let n = r.next(4);
            match r.next(18) {
                0 => format!("({a} NEAR/{n} {b})"),
                1 => format!("({a} THEN/{n} {b})"),
                2 => format!("({a} WITHIN {})", 1 + n),
                3 => format!("({a} BEFORE {b})"),
                4 => format!("({a} AFTER {b})"),
                5 => format!("({a} ENCLOSES {b})"),
                6 => format!("({a} ENCLOSED BY {b})"),
                7 => format!("({a} OVERLAPPING {b})"),
                8 => format!("({a} NOT ENCLOSES {b})"),
                9 => format!("({a} NOT ENCLOSED BY {b})"),
                10 => format!("({a} NOT OVERLAPPING {b})"),
                11 => format!("({a} IN FIRST {} WORDS)", 1 + n),
                12 => format!("({a} IN LAST {} WORDS)", 1 + n),
                13 => format!("[{a} {b}]"),
                14 => format!("ALL OF [{a} {b}]"),
                15 => format!("({a} AND NOT {b})"),
                // n of 0..3: every row with a term, OR, AND, and nothing (a span lowers it to combinations)
                16 => format!("AT LEAST {n} OF [{a} {b}]"),
                _ => format!("({a} {} {b})", ["AND", "OR"][r.next(2) as usize]),
            }
        }
        let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        gen(&mut r, depth, false)
    }

    /// `highlights`' marks equal `brute`'s on random TINQL over random rows (both gap modes,
    /// arrays, stacked n-gram tokens, and words cut into pieces), and so do TIN's merges of them.
    #[test]
    fn marks_equal_brute() {
        let opts = crate::TinqlOptions { positions: true, ..Default::default() };
        let mut r = Rng(0x853C49E6748FEA9B);
        let (mut checked, mut skipped, mut marked) = (0, 0, 0);
        let ngram: Analyzer = "ngram ngram=2,3".parse().unwrap();
        let cut: Analyzer = "whitespace maxtoken=4".parse().unwrap();
        let touching: Analyzer = "regex regex=%5Ba-z%5D%2B%5B0-9%5D maxtoken=4".parse().unwrap(); // [a-z]+[0-9]
        let of = |words: &[&str]| words.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for i in 0..if cfg!(feature = "jieba") { 10_300 } else { 8_300u64 } {
            let (a, words): (Analyzer, Vec<String>) = match i {
                0..4_000 => (Analyzer::whitespace(), (0..6).map(|k| format!("t{k}")).collect()),
                4_000..4_300 => (ngram.clone(), of(&["t1", "t12", "t2t", "1t", "t"])),
                // long words, in pieces, then such words that touch
                4_300..6_300 => (cut.clone(), of(&["t1", "t2", "longt1", "longt2", "longwordt3", "t1  t4", "longlong", "t1t1t2t2t3"])),
                6_300..8_300 => (touching.clone(), of(&["t1", "t2t3", "longt1", "longt1longt2", "longwordt3t1longt4", "longlong2longt2"])),
                // words in pieces, whose dictionary words come before them, in pieces too
                _ => ("jieba maxtoken=6".parse().unwrap(), of(&["中华人民共和国", "人民", "共和国", "中华", "国", "中华人民共和国中华人民共和国", "北京大学生"])),
            };
            let gaps = if i % 2 == 0 { PositionGaps::Collapse } else { PositionGaps::Preserve };
            let mut text = random_tinql(i, 1 + (i % 4) as u32);
            if i >= 8_300 {
                for (t, word) in [("t0", "国"), ("t1", "人民"), ("t2", "中华"), ("t3", "共和"), ("t4", "大学")] {
                    text = text.replace(t, word);
                }
            }
            let q = match Query::parse_tin_field(&a, gaps, &text, &opts) {
                Ok(q) if q.check().is_ok() => q,
                _ => {
                    skipped += 1;
                    continue;
                }
            };
            let v: Vec<String> = (0..1 + r.next(3)).map(|_| (0..1 + r.next(12)).map(|_| words[r.next(words.len() as u64) as usize].as_str()).collect::<Vec<_>>().join(" ")).collect();
            let els: Vec<&str> = v.iter().map(String::as_str).collect();
            let got = highlights(&a, gaps, TextValue::Many(&els), std::slice::from_ref(&q)).unwrap();
            let got_set: Vec<(u32, Range<usize>)> = got.marks.iter().map(|m| (m.element, m.range.clone())).collect();
            let want = brute_marks(&a, gaps, TextValue::Many(&els), &q);
            assert_eq!(got_set, want, "{text:?} -> {q:?} on {v:?} ({gaps:?})");
            let as_marks = |s: &[(u32, Range<usize>)]| s.iter().map(|(e, r)| Mark { element: *e, range: r.clone(), parts: vec![], terms: vec![] }).collect::<Vec<_>>();
            let strip = |m: Vec<Mark>| m.into_iter().map(|m| (m.element, m.range)).collect::<Vec<_>>();
            assert_eq!(strip(merge_touching(&got.marks, &|| false).unwrap()), strip(merge_touching(&as_marks(&want), &|| false).unwrap()), "{text:?} merged");
            checked += 1;
            marked += !want.is_empty() as usize;
        }
        assert!(checked >= 3_500, "only {checked} checked ({skipped} skipped)");
        assert!(marked >= 1_000, "only {marked} rows marked: a weak test");
    }

}
