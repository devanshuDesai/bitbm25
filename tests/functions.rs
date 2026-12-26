//! Piece 4, part A (`docs/superpowers/specs/2026-12-04-functions-design.md`): highlights by Lead's
//! rules, their tags, Tantivy's fragments and `explain`, through the public API.

use std::ops::Range;
use std::sync::Arc;

use bitbm25::{explain, ExplainNode, best_fragment, fragment_html, fragments, highlights, label, mark_scores, merge_touching, quote_term, render, render_tags, top_fragments, Analyzer, Fragment, Highlights, Mark, PositionGaps, Query, TextValue, TinqlOptions};

fn analyzer(form: &str) -> Analyzer {
    form.parse().unwrap_or_else(|e| panic!("{form}: {e}"))
}

fn parse(a: &Analyzer, q: &str) -> Query {
    Query::parse_tin_field(a, PositionGaps::Collapse, q, &TinqlOptions::default()).unwrap_or_else(|e| panic!("{q}: {e}"))
}

fn hl(a: &Analyzer, value: TextValue, q: &str) -> Highlights {
    highlights(a, PositionGaps::Collapse, value, &[parse(a, q)]).unwrap()
}

/// The marks' byte ranges, in order.
fn ranges(a: &Analyzer, text: &str, q: &str) -> Vec<Range<usize>> {
    hl(a, TextValue::One(text), q).marks.iter().map(|m| m.range.clone()).collect()
}

// ---- Task A1: terms, patterns, booleans, placement, truncation ----

#[test]
fn stemmed_word_marked_whole() {
    let a = analyzer("standard stem=english");
    assert_eq!(ranges(&a, "run runs running runner", "runs"), [0..3, 4..8, 9..16]);
}

#[test]
fn or_of_and_marks_both() {
    assert_eq!(ranges(&Analyzer::whitespace(), "t0 t1", "t0 OR (t1 AND t9)"), [0..2, 3..5]);
}

#[test]
fn not_marks_nothing() {
    assert_eq!(ranges(&Analyzer::whitespace(), "a b c", "a OR (b AND NOT c)"), [0..1, 2..3]);
}

#[test]
fn unmatched_row_has_no_marks() {
    let h = hl(&Analyzer::whitespace(), TextValue::One("a b"), "a AND z");
    assert!(h.marks.is_empty());
    assert!(!h.truncated);
}

#[test]
fn pattern_marks_expanded_words() {
    assert_eq!(ranges(&analyzer("standard"), "send email emailing now", "email*"), [5..10, 11..19]);
}

#[test]
fn array_marks_per_element() {
    let h = hl(&Analyzer::whitespace(), TextValue::Many(&["a b", "c a"]), "a");
    let got: Vec<(u32, Range<usize>)> = h.marks.iter().map(|m| (m.element, m.range.clone())).collect();
    assert_eq!(got, [(0, 0..1), (1, 2..3)]);
}

#[test]
fn merge_touching_unites_parts() {
    let m = |element, range: Range<usize>, parts: &[u32]| Mark { element, range, parts: parts.to_vec(), terms: Vec::new() };
    let got = merge_touching(&[m(0, 0..2, &[0]), m(0, 2..4, &[1]), m(0, 5..6, &[0]), m(1, 0..1, &[1])], &|| false).unwrap();
    assert_eq!(got, [m(0, 0..4, &[0, 1]), m(0, 5..6, &[0]), m(1, 0..1, &[1])]);
}

/// I2: the merge is linear in the marks when touching marks hold distinct terms (each merge
/// recounted every term the merged mark held: highlight with tags, and highlight_info, ran
/// quadratic before their first interrupt check). Its terms rule is unchanged: each term as many
/// times as the mark holding it most often has it.
#[test]
fn merge_touching_is_linear() {
    let marks = |gap: usize| -> Vec<Mark> { (0..8_000).map(|i| Mark { element: 0, range: i * (5 + gap)..i * (5 + gap) + 5, parts: vec![0], terms: vec![format!("{}", 10_000 + i)] }).collect() };
    let (touching, apart) = (marks(0), marks(1));
    let time = |m: &[Mark]| (0..3).map(|_| {
        let t = std::time::Instant::now();
        let n = merge_touching(m, &|| false).unwrap().len();
        (t.elapsed(), n)
    }).min().unwrap();
    let ((t, n), (a, k)) = (time(&touching), time(&apart));
    assert_eq!((n, k), (1, 8_000));
    assert!(t < a * 3 + std::time::Duration::from_millis(50), "8,000 touching marks merged in {t:?}, apart in {a:?}");
    let m = |range: Range<usize>, terms: &[&str]| Mark { element: 0, range, parts: vec![0], terms: terms.iter().map(|t| t.to_string()).collect() };
    let got = merge_touching(&[m(0..2, &["a", "b", "a"]), m(2..4, &["b", "b", "c", "a"]), m(3..5, &["a", "a", "a", "c"])], &|| false).unwrap();
    assert_eq!(got, [m(0..5, &["a", "b", "a", "b", "c", "a"])]);
}

/// Finding 4 (fixes-fr2): touching marks with distinct parts merged quadratically, each merge
/// sorting and deduplicating every part the merged mark held so far. Parts are gathered once per
/// merged mark and ordered once when it closes, so the merge is linear in the marks either way.
#[test]
fn merge_touching_is_linear_in_distinct_parts() {
    let marks = |gap: usize| -> Vec<Mark> { (0..32_000).map(|i| Mark { element: 0, range: i * (5 + gap)..i * (5 + gap) + 5, parts: vec![i as u32], terms: Vec::new() }).collect() };
    let (touching, apart) = (marks(0), marks(1));
    let time = |m: &[Mark]| (0..3).map(|_| {
        let t = std::time::Instant::now();
        let got = merge_touching(m, &|| false).unwrap();
        (t.elapsed(), got.len(), got.iter().map(|g| g.parts.len()).sum::<usize>())
    }).min().unwrap();
    let ((t, n, p), (a, k, q)) = (time(&touching), time(&apart));
    assert_eq!((n, p, k, q), (1, 32_000, 32_000, 32_000));
    assert!(t < a * 3 + std::time::Duration::from_millis(50), "32,000 touching marks of distinct parts merged in {t:?}, apart in {a:?}");
    let m = |range: Range<usize>, parts: &[u32]| Mark { element: 0, range, parts: parts.to_vec(), terms: Vec::new() };
    let got = merge_touching(&[m(0..2, &[3, 1]), m(2..4, &[1, 2]), m(3..5, &[3, 0]), m(6..7, &[2, 2])], &|| false).unwrap();
    assert_eq!(got, [m(0..5, &[0, 1, 2, 3]), m(6..7, &[2, 2])], "parts united ascending once; a lone mark's kept as given");
}

/// Finding 4 (fixes-fr2): the merge polls its stop every 4,096 marks, from the first, and ends
/// with `Interrupted` at the poll that says so.
#[test]
fn merge_touching_polls_its_stop() {
    let marks: Vec<Mark> = (0..20_000).map(|i| Mark { element: 0, range: i * 5..i * 5 + 5, parts: vec![0], terms: Vec::new() }).collect();
    let polls = std::cell::Cell::new(0);
    let counted = || {
        polls.set(polls.get() + 1);
        false
    };
    assert_eq!(merge_touching(&marks, &counted).unwrap().len(), 1);
    assert_eq!(polls.get(), 5, "20,000 marks: polls at 0, 4,096, 8,192, 12,288 and 16,384");
    polls.set(0);
    let second = || {
        polls.set(polls.get() + 1);
        polls.get() == 2
    };
    assert_eq!(merge_touching(&marks, &second).unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(polls.get(), 2, "no poll after the one that stopped it");
}

#[test]
fn truncated_past_cap() {
    let a = analyzer("ngram ngram=1,3");
    let text = format!("nee {} needle", "x".repeat(400_000));
    let h = hl(&a, TextValue::One(&text), "n");
    assert!(h.truncated);
    assert_eq!(h.read_bytes, 349_525);
    let got: Vec<(u32, Range<usize>)> = h.marks.iter().map(|m| (m.element, m.range.clone())).collect();
    assert_eq!(got, [(0, 0..1)]);
}

#[test]
fn untruncated_reads_everything() {
    let text = format!("nee {} needle", "x".repeat(400_000));
    let h = hl(&analyzer("standard"), TextValue::One(&text), "n");
    assert!(!h.truncated);
    assert_eq!(h.read_bytes, text.len());
}

// ---- Task A2: span marks (Lead's `collect_span_marks`) ----

fn ws() -> Analyzer {
    Analyzer::whitespace()
}

#[test]
fn gap_phrase_marks_whole_interval() {
    assert_eq!(ranges(&ws(), "a x b", "\"a _ b\""), [0..5]);
}

#[test]
fn phrase_marks_one_interval() {
    assert_eq!(ranges(&ws(), "fuji apple pie", "\"fuji apple\""), [0..10]);
}

#[test]
fn phrase_marks_only_adjacent() {
    assert_eq!(ranges(&ws(), "fuji x apple", "apple OR \"fuji apple\""), [7..12]);
}

#[test]
fn before_marks_satisfying_side() {
    assert_eq!(ranges(&ws(), "b a b", "a BEFORE b"), [2..3, 4..5]);
}

#[test]
fn after_marks_witnesses() {
    assert_eq!(ranges(&ws(), "a b a", "a AFTER b"), [2..3, 4..5]);
}

#[test]
fn encloses_marks_contained() {
    let h = hl(&ws(), TextValue::One("x a y z"), "\"x _ _ z\" ENCLOSES a");
    let raw: Vec<Range<usize>> = h.marks.iter().map(|m| m.range.clone()).collect();
    assert_eq!(raw, [0..7, 2..3]);
    let merged: Vec<Range<usize>> = merge_touching(&h.marks, &|| false).unwrap().iter().map(|m| m.range.clone()).collect();
    assert_eq!(merged, [0..7]);
}

#[test]
fn negated_relation_marks_kept_side() {
    assert_eq!(ranges(&ws(), "b a", "a NOT OVERLAPPING b"), [2..3]);
}

#[test]
fn stacked_marks_matched_grams() {
    assert_eq!(ranges(&analyzer("ngram ngram=1,3"), "xabcx", "\"abc\""), [1..4]);
}

#[test]
fn star_marks_nothing() {
    assert_eq!(ranges(&ws(), "a b", "a OR *"), [0..1]);
}

// ---- Task A4: labels, placeholders, rendering, quoting ----

/// One text highlighted with these tags: TIN's merge, then the tags.
fn tagged(a: &Analyzer, text: &str, q: &str, begin: &str, end: &str) -> String {
    let h = hl(a, TextValue::One(text), q);
    render_tags(text, &merge_touching(&h.marks, &|| false).unwrap(), &h.parts, begin, end).unwrap()
}

#[test]
fn query_part_placeholder() {
    assert_eq!(tagged(&analyzer("standard"), "send email now", "email*", "<b title=\"$QUERY_PART\">", "</b>"), "send <b title=\"MATCHES email.*\">email</b> now");
}

#[test]
fn query_label_placeholder() {
    let got = tagged(&analyzer("standard"), "fuji apple", "apple OR \"fuji apple\"", "<mark class=\"hl-$QUERY_LABEL\">", "</mark>");
    assert_eq!(got, "<mark class=\"hl-apple fuji-apple\">fuji apple</mark>");
}

#[test]
fn query_part_is_escaped() {
    let got = tagged(&analyzer("standard"), "fuji apple", "apple OR \"fuji apple\"", "<b title=\"$QUERY_PART\">", "</b>");
    assert_eq!(got, "<b title=\"apple; &quot;fuji apple&quot;\">fuji apple</b>");
}

/// Both placeholders in one tag, of three parts and of one that has no letter or digit for a label.
#[test]
fn joined_parts() {
    let got = tagged(&analyzer("standard"), "fuji apple", "\"fuji apple\" OR app* OR apple~1", "<b class=\"$QUERY_LABEL\" title=\"$QUERY_PART\">", "</b>");
    assert_eq!(got, "<b class=\"fuji-apple matches-app apple-1\" title=\"&quot;fuji apple&quot;; MATCHES app.*; apple~1\">fuji apple</b>");
    assert_eq!(tagged(&analyzer("standard"), "東", "東", "<b class=\"$QUERY_LABEL\" title=\"$QUERY_PART\">", "</b>"), "<b class=\"\" title=\"東\">東</b>");
}

#[test]
fn label_values() {
    assert_eq!(label("MATCHES email.*"), "matches-email");
    assert_eq!(label("\"t1 t2\""), "t1-t2");
    assert_eq!(label("(a) -- [b]"), "a-b");
    assert_eq!([label(""), label("--"), label("東京")], [""; 3]);
    assert_eq!(label("t~2"), "t-2");
    assert_eq!(label("Apple"), "apple");
}

#[test]
fn render_values() {
    let a = ws();
    assert_eq!(render(&parse(&a, "\"a _ b\"")), "\"a _ b\"");
    assert_eq!(render(&parse(&a, "t~2")), "t~2");
    assert_eq!(render(&parse(&a, "*tion")), "MATCHES .*tion");
    assert_eq!(render(&parse(&a, "a NEAR/3 b")), "a NEAR/3 b");
    assert_eq!(render(&parse(&a, "[a TO c]")), "a TO c");
}

// ---- wave-3 merge with Query shape: `AT LEAST` (merge notes, A16 step 3) ----

/// `AT LEAST` renders with its lowered count, and the text reads back to the same node.
#[test]
fn at_least_renders_and_reads_back() {
    let a = ws();
    for (q, want) in [("AT LEAST 2 OF [a b c]", "AT LEAST 2 OF [a b c]"), ("AT LEAST 50% OF [a b c d]", "AT LEAST 2 OF [a b c d]"), ("AT LEAST 0 OF [a b]", "AT LEAST 0 OF [a b]"), ("AT LEAST 2 OF [a (b OR c) d]", "AT LEAST 2 OF [a b OR c d]"), ("x AND AT LEAST 2 OF [a b c]^2", "x AND AT LEAST 2 OF [a b c]^2")] {
        let parsed = parse(&a, q);
        assert_eq!(render(&parsed), want, "{q}");
        assert_eq!(parse(&a, want), parsed, "{q}");
    }
}

/// Every kid of an `AT LEAST` marks, as an `OR`'s do (Lead's rule), in a row that matches.
#[test]
fn at_least_marks_every_kid() {
    let a = Analyzer::whitespace();
    assert_eq!(ranges(&a, "a b c d", "AT LEAST 2 OF [a c z]"), [0..1, 4..5]);
    assert!(ranges(&a, "a b d", "AT LEAST 2 OF [a c z]").is_empty());
}

#[test]
fn explain_at_least_node() {
    let e = explained("AT LEAST 2 OF [t1 t2* t3]");
    assert_eq!(e.tree.kind, "at_least");
    assert_eq!(e.tree.tinql, "AT LEAST 2 OF [t1 MATCHES t2.* t3]");
    assert_eq!(e.tree.kids.iter().map(|k| k.kind).collect::<Vec<_>>(), ["term", "unscored", "term"]);
    assert_eq!(e.expansions.iter().map(|x| x.node.as_str()).collect::<Vec<_>>(), ["MATCHES t2.*"]);
    assert_eq!(e.terms.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(), ["t1", "t3"]);
}

#[test]
fn quote_term_values() {
    for (t, q) in [("apple", "apple"), ("", ""), ("AND", "\"AND\""), ("a b", "\"a b\""), ("say \"hi\"", "\"say \\\"hi\\\"\""), ("email*", "\"email*\""), ("t~2", "\"t~2\""), ("x_y[1]", "\"x\\_y\\[1\\]\"")] {
        assert_eq!(quote_term(t), q, "{t:?}");
    }
}

// ---- Task A5: fragments (Tantivy's rule) ----

/// Tantivy's `snippet/mod.rs`, transcribed over events `(start, end, score)` in order:
/// `FragmentAccumulator::{observe, keep, finish}`, `merge_highlighted`, and
/// `select_best_fragment_combination`'s choice.
mod tantivy_ref {
    use std::ops::Range;

    pub struct Candidate {
        pub start: usize,
        pub stop: usize,
        pub highlighted: Vec<(Range<usize>, f32)>,
    }

    impl Candidate {
        fn new(start: usize) -> Candidate {
            Candidate { start, stop: start, highlighted: vec![] }
        }
        pub fn score(&self) -> f32 {
            self.highlighted.iter().map(|(_, s)| s).sum()
        }
        fn merge_highlighted(&mut self) {
            self.highlighted.sort_by_key(|(r, _)| (r.start, r.end));
            let mut merged: Vec<(Range<usize>, f32)> = Vec::new();
            for (range, score) in self.highlighted.drain(..) {
                match merged.last_mut() {
                    Some((last, last_score)) if last.end > range.start => {
                        last.end = last.end.max(range.end);
                        *last_score += score;
                    }
                    _ => merged.push((range, score)),
                }
            }
            self.highlighted = merged;
        }
    }

    pub fn fragments(events: &[(usize, usize, Option<f32>)], max: usize) -> Vec<Candidate> {
        let (mut frag, mut out) = (Candidate::new(0), Vec::new());
        let keep = |mut f: Candidate, out: &mut Vec<Candidate>| {
            if f.score() > 0.0 {
                f.merge_highlighted();
                out.push(f);
            }
        };
        for &(from, to, score) in events {
            if to - frag.start > max {
                let full = std::mem::replace(&mut frag, Candidate::new(from));
                keep(full, &mut out);
            }
            frag.stop = frag.stop.max(to);
            if let Some(s) = score {
                frag.highlighted.push((from..to, s));
            }
        }
        keep(frag, &mut out);
        out
    }

    pub fn best(f: &[Candidate]) -> Option<&Candidate> {
        f.iter().max_by(|l, r| match l.score().partial_cmp(&r.score()).unwrap_or(std::cmp::Ordering::Equal) {
            std::cmp::Ordering::Equal => (r.start, r.stop).cmp(&(l.start, l.stop)),
            c => c,
        })
    }
}

#[test]
fn fragments_equal_tantivy_rule() {
    let mut s = 0x9E3779B97F4A7C15u64;
    let mut next = |n: u64| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s % n
    };
    let a = analyzer("standard");
    let words = ["apple", "é", "日本", "pie", "x", "fuji", "señor"];
    let (mut checked, mut kept) = (0, 0);
    for i in 0..3_000 {
        let text: String = (0..1 + next(40)).map(|_| words[next(words.len() as u64) as usize]).collect::<Vec<_>>().join([" ", ", ", "  "][next(3) as usize]);
        let mut toks = Vec::new();
        a.for_each_token(&text, |_, r, _| toks.push(r));
        // marks over random tokens, some two-token intervals, never overlapping each other
        let mut marks: Vec<(Range<usize>, f32)> = Vec::new();
        let mut k = 0;
        while k < toks.len() {
            if next(3) == 0 {
                let two = k + 1 < toks.len() && next(4) == 0;
                let r = toks[k].start..toks[k + two as usize].end;
                marks.push((r, [0.5, 0.25, 1.0 / 3.0, 0.1][next(4) as usize]));
                k += 1 + two as usize;
            } else {
                k += 1;
            }
        }
        let max = [1, 5, 20, 150][i % 4];
        let got = fragments(toks.iter().cloned(), &marks, max).unwrap();
        // the events of R7: each mark, and each token outside every mark, in (start, end) order
        let mut events: Vec<(usize, usize, Option<f32>)> = marks.iter().map(|(r, s)| (r.start, r.end, Some(*s))).collect();
        events.extend(toks.iter().filter(|t| !t.is_empty() && !marks.iter().any(|(m, _)| t.start < m.end && m.start < t.end)).map(|t| (t.start, t.end, None)));
        events.sort_by_key(|e| (e.0, e.1));
        let want = tantivy_ref::fragments(&events, max);
        let want_f: Vec<Fragment> = want.iter().map(|c| Fragment { range: c.start..c.stop, score: c.score(), marks: c.highlighted.clone() }).collect();
        assert_eq!(got, want_f, "{text:?} max {max}");
        let best = tantivy_ref::best(&want).map(|c| c.start..c.stop);
        assert_eq!(best_fragment(&got).map(|f| f.range.clone()), best);
        checked += 1;
        kept += got.len();
    }
    assert!(checked == 3_000 && kept > 3_000, "{kept} fragments kept");
}

/// `fragments` over `text`'s tokens (the ranges `Highlights::tokens` holds for a highlighted value).
fn frags(a: &Analyzer, text: &str, marks: &[(Range<usize>, f32)], max: usize) -> Vec<Fragment> {
    let mut toks = Vec::new();
    a.for_each_token(text, |_, r, _| toks.push(r));
    fragments(toks, marks, max).unwrap()
}

#[test]
fn window_is_bytes() {
    let a = analyzer("standard");
    let f = frags(&a, "éé apple", &[(5..10, 1.0)], 8);
    assert_eq!(fragment_html("éé apple", best_fragment(&f).unwrap(), "<b>", "</b>").unwrap(), "<b>apple</b>");
}

#[test]
fn html_escapes_five() {
    let text = "a<b &x \"c\" 'd' apple";
    let f = frags(&ws(), text, &[(text.len() - 5..text.len(), 1.0)], 150);
    assert_eq!(fragment_html(text, best_fragment(&f).unwrap(), "<b>", "</b>").unwrap(), "a&lt;b &amp;x &quot;c&quot; &#x27;d&#x27; <b>apple</b>");
}

#[test]
fn touching_marks_stay_two() {
    let f = frags(&ws(), "ab", &[(0..1, 1.0), (1..2, 1.0)], 150);
    assert_eq!(fragment_html("ab", best_fragment(&f).unwrap(), "<b>", "</b>").unwrap(), "<b>a</b><b>b</b>");
}

#[test]
fn overlapping_marks_merge_scores() {
    let f = frags(&ws(), "abc", &[(0..2, 0.5), (1..3, 0.25)], 150);
    assert_eq!(f, [Fragment { range: 0..3, score: 0.75, marks: vec![(0..3, 0.75)] }]);
}

#[test]
fn standalone_scores_count_terms() {
    let h = hl(&ws(), TextValue::One("a b a"), "a OR b");
    assert_eq!(mark_scores(&h, None).unwrap(), [(0..1, 0.5), (2..3, 0.5), (4..5, 0.5)]);
    let df = |t: &str| if t == "a" { 3 } else { 1 };
    assert_eq!(mark_scores(&h, Some(&df)).unwrap(), [(0..1, 0.25), (2..3, 0.5), (4..5, 0.25)]);
}

#[test]
fn top_fragments_order() {
    let f = |start: usize, score: f32| Fragment { range: start..start + 1, score, marks: vec![(start..start + 1, score)] };
    let all = [f(0, 1.0), f(10, 3.0), f(20, 2.0)];
    let scores = |v: Vec<&Fragment>| v.iter().map(|f| f.score).collect::<Vec<_>>();
    assert_eq!(scores(top_fragments(&all, 5, 0, true).unwrap()), [3.0, 2.0, 1.0]);
    assert_eq!(scores(top_fragments(&all, 1, 1, true).unwrap()), [2.0]);
    assert_eq!(scores(top_fragments(&all, 5, 0, false).unwrap()), [1.0, 3.0, 2.0]);
    assert_eq!(scores(top_fragments(&all, 0, 0, true).unwrap()), [3.0, 2.0, 1.0]);
}

// ---- Task A6: explain (the engine half of explain_query) ----

/// An index of one positional whitespace field: `oracle::corpus` rows, and one row holding every
/// term `t0..t299`.
fn explain_index() -> (Arc<bitbm25::Schema>, Vec<bitbm25::Part>) {
    let mut f = bitbm25::FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    let schema = bitbm25::Schema::new(bitbm25::SchemaId::default(), vec![f], vec![]);
    let mut o = bitbm25::BuildOptions::default();
    o.schema = Some(schema.clone());
    let mut b = bitbm25::Builder::new(o).unwrap();
    let mut rows = bitbm25::oracle::corpus(1_000, 7, 20);
    rows.push((0..300).map(|i| format!("t{i}")).collect::<Vec<_>>().join(" "));
    for (i, r) in rows.iter().enumerate() {
        b.add_row(i as u64, &[Some(TextValue::One(r))], &[]).unwrap();
    }
    (Arc::new(schema), vec![bitbm25::Part::new(b.finish().unwrap(), None)])
}

fn explained(q: &str) -> bitbm25::Explained {
    let (schema, parts) = explain_index();
    let mut opts = TinqlOptions::default();
    opts.positions = true;
    let q = Query::parse_tin_field(&ws(), PositionGaps::Collapse, q, &opts).unwrap();
    explain(schema, parts, 0, &q).unwrap()
}

#[test]
fn explain_expands_with_counts() {
    let e = explained("t1*");
    assert_eq!(e.expansions.len(), 1);
    let x = &e.expansions[0];
    assert_eq!(x.count, 111);
    assert_eq!(x.first.len(), 100);
    assert!(x.first.windows(2).all(|w| w[0] < w[1]), "{:?}", x.first);
    assert_eq!(x.node, "MATCHES t1.*");
}

#[test]
fn explain_stats_equal_search() {
    let (schema, parts) = explain_index();
    let q = Query::parse_tin_field(&ws(), PositionGaps::Collapse, "t3 OR t7", &TinqlOptions::default()).unwrap();
    let e = explain(schema.clone(), parts.clone(), 0, &q).unwrap();
    let st = bitbm25::Search::in_schema(schema, parts, bitbm25::Pred::Leaf { field: 0, query: q, weight: bitbm25::Weighting::Bm25 }).unwrap().stats().unwrap();
    let f = &st.fields[&0];
    let got: Vec<(String, u64, f64)> = e.terms.iter().map(|t| (t.term.clone(), t.df, t.weight)).collect();
    assert_eq!(got, [("t3".to_string(), f.df["t3"], 1.0), ("t7".to_string(), f.df["t7"], 1.0)]);
    assert_eq!(e.rows, f.rows);
    assert_eq!(e.avglen, f.total_len as f64 / f.rows as f64);
}

#[test]
fn explain_weights_additive() {
    let e = explained("t3 OR (t3 AND t7)");
    let got: Vec<(String, f64)> = e.terms.iter().map(|t| (t.term.clone(), t.weight)).collect();
    assert_eq!(got, [("t3".to_string(), 2.0), ("t7".to_string(), 1.0)]);
}

#[test]
fn explain_tree_kinds() {
    let e = explained("\"t1 _ t2\" OR t3~1");
    assert_eq!(e.tree.kind, "or");
    let kinds: Vec<&str> = e.tree.kids.iter().map(|k| k.kind).collect();
    assert_eq!(kinds, ["span", "fuzzy"]);
    assert_eq!(e.tree.kids[1].tinql, "t3~1");
    assert!(e.tree.kids[1].kids.is_empty());
    // every node's tinql is render of it: the root's is the whole query
    fn walk(n: &ExplainNode, out: &mut usize) {
        assert!(!n.tinql.is_empty() || n.kind == "empty", "{n:?}");
        *out += 1;
        n.kids.iter().for_each(|k| walk(k, out));
    }
    let mut n = 0;
    walk(&e.tree, &mut n);
    assert!(n >= 6, "{n} nodes");
    assert_eq!(e.tree.tinql, "\"t1 _ t2\" OR t3~1");
    assert_eq!(e.expansions.iter().map(|x| x.node.as_str()).collect::<Vec<_>>(), ["t3~1"]);
}

// ---- Part B, Task B1: `Search::without_scoring` ----

mod without_scoring {
    use std::ops::ControlFlow;

    use bitbm25::oracle::{self, Row};
    use bitbm25::{AllVisible, Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, Part, PositionGaps, Pred, Query, Schema, SchemaId, Search, Weighting};

    fn schema() -> Schema {
        let mut f = FieldSpec::new(Analyzer::whitespace());
        (f.positions, f.gaps) = (true, PositionGaps::Collapse);
        Schema::new(SchemaId { base: 7, paths: 0 }, vec![f; 2], vec![ColumnSpec::new(ColumnKind::Int, false)])
    }

    /// A segment of `rows` under `s`, its excluded rows left out.
    pub(crate) fn build_rows(s: &Schema, rows: &[Row]) -> Part {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        let mut b = Builder::new(o).unwrap();
        for r in rows {
            let els: Vec<Vec<&str>> = r.texts.iter().take(s.fields.len()).map(|t| t.as_ref().map_or_else(Vec::new, |t| t.iter().map(String::as_str).collect())).collect();
            let texts: Vec<Option<bitbm25::TextValue>> = r.texts.iter().take(s.fields.len()).zip(&els).map(|(t, e)| t.as_ref().map(|_| bitbm25::TextValue::Many(e))).collect();
            b.add_row(r.id, &texts, &r.values).unwrap();
        }
        let seg = b.finish().unwrap();
        let ex = seg.exclude(None, |id| rows.iter().any(|r| r.id == id && r.excluded)).unwrap();
        Part::new(seg, Some(ex))
    }

    fn bits(h: &[(u64, f32)]) -> Vec<(u64, u32)> {
        h.iter().map(|&(i, s)| (i, s.to_bits())).collect()
    }

    /// Terms dropped in the random tests: every third term of field 0, every term ending in 1 of field 1.
    fn drop(field: u16, t: &str) -> bool {
        let n: u32 = t.trim_start_matches('t').parse().unwrap_or(0);
        if field == 0 { n % 3 == 0 } else { n % 10 == 1 }
    }

    fn ids(s: &Search) -> Vec<u64> {
        let mut v = Vec::new();
        s.for_each(|id| {
            v.push(id);
            ControlFlow::Continue(())
        })
        .unwrap();
        v
    }

    #[test]
    fn without_scoring_same_matches() {
        let s = schema();
        let rows = oracle::random_rows(11, &s, 600);
        let parts = vec![build_rows(&s, &rows)];
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let mut changed = 0;
        for seed in 0..300 {
            let p = oracle::random_pred(seed, &s, &vocab);
            let Ok(a) = Search::new(parts.clone(), p.clone()) else { continue };
            let b = a.clone().without_scoring(drop);
            assert_eq!(a.count(&mut AllVisible).unwrap(), b.count(&mut AllVisible).unwrap(), "{p:?}");
            assert_eq!(ids(&a), ids(&b), "{p:?}");
            changed += (bits(&a.top_k(10).unwrap()) != bits(&b.top_k(10).unwrap())) as usize;
        }
        assert!(changed > 50, "only {changed} of 300 predicates scored differently: a weak test");
    }

    #[test]
    fn without_scoring_pruned_equals_exhaustive() {
        let s = schema();
        let rows = oracle::random_rows(12, &s, 600);
        let parts = vec![build_rows(&s, &rows)];
        let vocab: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        for seed in 0..300 {
            let p = oracle::random_pred(1000 + seed, &s, &vocab);
            let Ok(a) = Search::new(parts.clone(), p.clone()) else { continue };
            let b = a.without_scoring(drop);
            for k in [1, 10] {
                assert_eq!(bits(&b.top_k(k).unwrap()), bits(&oracle::top_k_exhaustive(&b, k).unwrap()), "{p:?} k {k}");
            }
            let mut c = b.clone().cursor();
            let best: Vec<(u64, f32)> = (&mut c).take(10).map(Result::unwrap).collect();
            assert_eq!(bits(&best), bits(&b.top_k(10).unwrap()), "{p:?}: the cursor");
        }
    }

    #[test]
    fn without_scoring_drops_terms() {
        let s = schema();
        let rows = oracle::random_rows(13, &s, 600);
        let parts = vec![build_rows(&s, &rows)];
        let leaf = |q: Query| Pred::Leaf { field: 0, query: q, weight: Weighting::Bm25 };
        let both = Search::new(parts.clone(), leaf(Query::Or(vec![Query::Term("t1".into()), Query::Term("t2".into())]))).unwrap().without_scoring(|f, t| f == 0 && t == "t1");
        let t2 = Search::new(parts.clone(), leaf(Query::Term("t2".into()))).unwrap();
        let t2_scores: std::collections::HashMap<u64, f32> = t2.top_k(usize::MAX >> 1).unwrap().into_iter().collect();
        let got = both.top_k(usize::MAX >> 1).unwrap();
        assert!(got.len() > t2_scores.len(), "rows holding t1 alone match too");
        for (id, score) in got {
            match t2_scores.get(&id) {
                Some(&want) => assert!((score - want).abs() <= 1e-5 * want.abs().max(1.0), "{id}: {score} vs t2's {want}"),
                None => assert_eq!(score, 0.0, "{id} holds t1 only"),
            }
        }
        // nothing dropped: the search itself, bit for bit
        let a = Search::new(parts.clone(), leaf(Query::Term("t2".into()))).unwrap();
        assert_eq!(bits(&a.clone().without_scoring(|_, _| false).top_k(10).unwrap()), bits(&a.top_k(10).unwrap()));
    }
}
