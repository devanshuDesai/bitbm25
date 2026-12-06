//! Piece 4, part A (`docs/superpowers/specs/2026-12-04-functions-design.md`): highlights by Lead's
//! rules, their tags, Tantivy's fragments and `explain`, through the public API.

use std::ops::Range;

use bitbm25::{highlights, label, merge_touching, quote_term, render, render_tags, Analyzer, Highlights, Mark, PositionGaps, Query, TextValue, TinqlOptions};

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
    let got = merge_touching(&[m(0, 0..2, &[0]), m(0, 2..4, &[1]), m(0, 5..6, &[0]), m(1, 0..1, &[1])]);
    assert_eq!(got, [m(0, 0..4, &[0, 1]), m(0, 5..6, &[0]), m(1, 0..1, &[1])]);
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
    let merged: Vec<Range<usize>> = merge_touching(&h.marks).iter().map(|m| m.range.clone()).collect();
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
    render_tags(text, &merge_touching(&h.marks), &h.parts, begin, end)
}

#[test]
fn query_part_placeholder() {
    assert_eq!(tagged(&analyzer("standard"), "send email now", "email*", "<b title=\"$QUERY_PART\">", "</b>"), "send <b title=\"MATCHES email.*\">email</b> now");
}

#[test]
fn query_label_placeholder() {
    let got = tagged(&analyzer("standard"), "fuji apple", "apple OR \"fuji apple\"", "<mark class=\"hl-$QUERY_LABEL\">", "</mark>");
    assert_eq!(got, "<mark class=\"hl-apple -fuji-apple-\">fuji apple</mark>");
}

#[test]
fn query_part_is_escaped() {
    let got = tagged(&analyzer("standard"), "fuji apple", "apple OR \"fuji apple\"", "<b title=\"$QUERY_PART\">", "</b>");
    assert_eq!(got, "<b title=\"apple &quot;fuji apple&quot;\">fuji apple</b>");
}

#[test]
fn label_values() {
    assert_eq!(label("MATCHES email.*"), "matches-email-");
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

#[test]
fn quote_term_values() {
    for (t, q) in [("apple", "apple"), ("", ""), ("AND", "\"AND\""), ("a b", "\"a b\""), ("say \"hi\"", "\"say \\\"hi\\\"\""), ("email*", "\"email*\""), ("t~2", "\"t~2\""), ("x_y[1]", "\"x\\_y\\[1\\]\"")] {
        assert_eq!(quote_term(t), q, "{t:?}");
    }
}
