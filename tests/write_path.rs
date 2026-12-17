//! The write path's engine half (plan 2026-12-14, Task 1): a row analyzed once into a compact
//! section (`RowAnalyzer::analyze_row`), decoded streaming and strictly (`decode_analyzed`), and
//! built (`Builder::add_analyzed`) into the segment `add_row` builds from the same text; and the
//! builder's position and span limits, checked the same way on every path that places terms.

use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use bitbm25::{
    decode_analyzed, field_terms, highlights, oracle, placed_tokens, row_limits, try_field_tokens, AnalyzedSink, Analyzer, BoundedBuf, BuildOptions, Builder, CheckOnly, ColumnKind,
    ColumnSpec, Diagnostic, FieldSpec, PositionGaps, Query, RowAnalyzer, RowScratch, Schema, SchemaId, TextValue, TinqlOptions, Value,
};

// ---- the bytes each thread allocates (tests run on threads of their own, in parallel)

thread_local! {
    static ALLOCATED: Cell<u64> = const { Cell::new(0) };
    /// A test's allocation budget for its thread (0: none): past it an allocation fails, and the
    /// process aborts as an out-of-memory host would, without first taking the machine's memory.
    static BUDGET: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: forwards to System; only counts, and refuses past a thread's budget (null is an
// allocation failure, which the caller reports).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let total = ALLOCATED.try_with(|c| {
            c.set(c.get() + l.size() as u64);
            c.get()
        });
        if BUDGET.try_with(|b| b.get() != 0 && total.is_ok_and(|t| t > b.get())).unwrap_or(false) {
            return std::ptr::null_mut();
        }
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn allocated() -> u64 {
    ALLOCATED.with(Cell::get)
}

// ---- helpers

/// `tests/query_shape.rs`'s xorshift, seeded away from its fixed point 0.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

fn id_of(e: &io::Error) -> &'static str {
    match bitbm25::diagnostic(e) {
        Some(Diagnostic::Refused { id, .. }) => id,
        _ => "",
    }
}

fn refused(r: io::Result<impl std::fmt::Debug>) -> (io::ErrorKind, &'static str) {
    let e = r.expect_err("refused");
    (e.kind(), id_of(&e))
}

const INVALID: (io::ErrorKind, &str) = (io::ErrorKind::InvalidData, "analyzed-row-invalid");

fn an(form: &str) -> Analyzer {
    form.parse().unwrap_or_else(|e| panic!("{form}: {e}"))
}

/// `tests/analysis.rs::every_tokenizer`: every tokenizer this build has, as a bare text form.
fn every_tokenizer() -> Vec<&'static str> {
    let mut all = vec!["standard", "whitespace", "simple", "literal", "regex regex=%5Cw%2B", "source_code", "chinese_compatible", "ngram ngram=1,3", "edge_ngram ngram=2,4"];
    all.extend(cfg!(feature = "icu").then_some("icu"));
    all.extend(if cfg!(feature = "jieba") { vec!["jieba", "jieba search_mode=off"] } else { vec![] });
    all.extend(cfg!(feature = "chinese-convert").then_some("chinese_compatible convert=t2s"));
    all.extend(if cfg!(all(feature = "jieba", feature = "chinese-convert")) { vec!["jieba convert=s2twp"] } else { vec![] });
    all.extend(cfg!(feature = "lindera-zh").then_some("lindera_zh"));
    all.extend(if cfg!(feature = "lindera-ja") { vec!["lindera_ja", "lindera_ja nfkc=on reading_form=on"] } else { vec![] });
    all.extend(cfg!(feature = "lindera-ko").then_some("lindera_ko"));
    all
}

/// The forms the parser refuses, by name: a stemmer under `whitespace` (which preserves case by
/// default) or under `ngram`; a token-dropping filter or long-token policy under either n-gram.
fn refused_form(tok: &str, variant: &str) -> bool {
    let stem = variant.contains("stem=");
    tok == "whitespace" && stem || tok.starts_with("ngram") && stem || tok.contains("ngram") && (variant.contains("stop=") || variant.contains("long="))
}

/// Every analyzer of the property test: each tokenizer bare and with each variant it takes.
fn analyzers() -> Vec<String> {
    let mut out = Vec::new();
    for tok in every_tokenizer() {
        for v in ["", " stop=english stem=english", " stem=english", " case=preserve", " maxtoken=none", " long=discard"] {
            let form = format!("{tok}{v}");
            assert_eq!(form.parse::<Analyzer>().is_err(), refused_form(tok, v), "{form}");
            if !refused_form(tok, v) {
                out.push(form);
            }
        }
    }
    out
}

fn schema(a: &Analyzer, many: &[bool], gaps: PositionGaps, positions: bool, columns: Vec<ColumnSpec>) -> Schema {
    let fields = many
        .iter()
        .map(|_| {
            let mut f = FieldSpec::new(a.clone());
            (f.positions, f.gaps) = (positions, gaps);
            f
        })
        .collect();
    Schema::new(SchemaId::default(), fields, columns)
}

fn builder(s: &Schema) -> Builder {
    let mut o = BuildOptions::default();
    o.schema = Some(s.clone());
    Builder::new(o).unwrap()
}

fn bytes(b: Builder) -> Vec<u8> {
    let mut out = Vec::new();
    b.write_to(&mut out).unwrap();
    out
}

fn analyze(ra: &RowAnalyzer, scratch: &mut RowScratch, texts: &[Option<TextValue>]) -> io::Result<Vec<u8>> {
    let mut out = BoundedBuf::new(usize::MAX);
    ra.analyze_row(scratch, texts, &mut out, &|| false)?;
    Ok(out.into_inner())
}

fn words(n: usize) -> String {
    (0..n).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ")
}

/// One row's value of a text field.
#[derive(Clone, Debug)]
enum Val {
    Null,
    One(String),
    Many(Vec<String>),
}

#[derive(Clone, Debug)]
struct Row {
    texts: Vec<Val>,
    values: Vec<Value<'static>>,
}

impl Row {
    /// `f` of the row's texts as the builder takes them.
    fn with<R>(&self, f: impl FnOnce(&[Option<TextValue>]) -> R) -> R {
        let elems: Vec<Vec<&str>> = self.texts.iter().map(|v| if let Val::Many(es) = v { es.iter().map(String::as_str).collect() } else { Vec::new() }).collect();
        let texts: Vec<Option<TextValue>> = self
            .texts
            .iter()
            .zip(&elems)
            .map(|(v, e)| match v {
                Val::Null => None,
                Val::One(s) => Some(TextValue::One(s)),
                Val::Many(_) => Some(TextValue::Many(e)),
            })
            .collect();
        f(&texts)
    }
}

/// ASCII, accents (composed and not), ligatures that fold longer, CJK, Hangul, emoji, Devanagari
/// (whose vowel signs accent folding drops, so two prefixes of a word can fold alike), stopwords
/// and words a stemmer folds together.
const VOCAB: &[&str] = &[
    "alpha", "beta", "Gamma", "the", "of", "and", "running", "runs", "run", "café", "naïve", "e\u{301}te\u{301}", "Straße", "ﬃx", "東京", "中文字", "한국어", "🚀", "👩\u{200d}💻", "किताब",
    "x", "aaaa", "Ünï", "İstanbul",
    // terms holding NUL bytes, and terms of 8 bytes or fewer beside longer ones sharing their
    // first 8 bytes zero-padded (the sort key `Term` orders by, then by bytes)
    "a\u{0}b", "\u{0}", "abcdefg", "abcdefg\u{0}", "abcdefgh", "abcdefgh\u{0}", "abcdefghi", "abcdefghij",
];

fn text(r: &mut Rng, max: u64) -> String {
    (0..r.next(max)).map(|_| VOCAB[r.next(VOCAB.len() as u64) as usize]).collect::<Vec<_>>().join(" ")
}

/// A value with no term under some analyzer: empty, blank, stopwords only, a token over
/// maxtoken=256 (none under long=discard); or a 5,000-byte token (one term under maxtoken=none).
fn special(r: &mut Rng) -> String {
    match r.next(5) {
        0 => String::new(),
        1 => " ".into(),
        2 => "the of and".into(),
        3 => "x".repeat(300),
        _ => "y".repeat(5000),
    }
}

fn value(r: &mut Rng, many: bool) -> Val {
    match (r.next(20), many) {
        (0 | 1, _) => Val::Null,
        (2..=4, false) => Val::One(special(r)),
        // ARRAY[], ARRAY[''], ARRAY[NULL] (its NULL left out: no element), an element with no term
        (2..=4, true) => match r.next(4) {
            0 | 1 => Val::Many(Vec::new()),
            2 => Val::Many(vec![String::new()]),
            _ => Val::Many(vec![special(r)]),
        },
        (_, false) => Val::One(text(r, 30)),
        (_, true) => Val::Many((0..1 + r.next(4)).map(|_| if r.next(6) == 0 { special(r) } else { text(r, 12) }).collect()),
    }
}

fn rows(seed: u64, many: &[bool], columns: bool) -> Vec<Row> {
    let mut r = Rng::new(seed);
    (0..300)
        .map(|_| {
            let all_null = r.next(25) == 0;
            let texts = many.iter().map(|&m| if all_null { Val::Null } else { value(&mut r, m) }).collect();
            let values = match columns {
                false => Vec::new(),
                true => vec![
                    if r.next(5) == 0 { Value::Null } else { Value::Int(r.next(1000) as i64 - 500) },
                    if r.next(5) == 0 { Value::Null } else { Value::Keyword(Cow::Owned(VOCAB[r.next(VOCAB.len() as u64) as usize].as_bytes().to_vec())) },
                ],
            };
            Row { texts, values }
        })
        .collect()
}

/// Each field's tokens as the index places them: (term, position).
fn placed(s: &Schema, texts: &[Option<TextValue>]) -> Vec<Option<Vec<(String, u32)>>> {
    s.fields
        .iter()
        .enumerate()
        .map(|(f, spec)| {
            let v = (*texts.get(f)?)?;
            let mut out = Vec::new();
            try_field_tokens(&spec.analyzer, spec.gaps, v, |t, p| out.push((t.to_string(), p))).unwrap();
            Some(out)
        })
        .collect()
}

/// What the stacking analyzers must show the property test at least once.
#[derive(Default, Clone, Copy, Debug)]
struct Seen {
    /// a field whose positions' extent is below its length
    extent_below_dl: bool,
    /// two tokens at one position (an increment of 0)
    stacked: bool,
    /// one term twice at one position (a zero gap between a term's positions)
    repeated: bool,
    /// a term holding a NUL byte
    nul: bool,
    /// in one field, a term of at most 8 bytes and a longer one whose first 8 bytes are its
    /// bytes zero-padded: one sort key, told apart by length
    same_key: bool,
}

impl Seen {
    fn or(self, o: Seen) -> Seen {
        Seen {
            extent_below_dl: self.extent_below_dl | o.extent_below_dl,
            stacked: self.stacked | o.stacked,
            repeated: self.repeated | o.repeated,
            nul: self.nul | o.nul,
            same_key: self.same_key | o.same_key,
        }
    }
}

/// A term's first 8 bytes, zero-padded.
fn key8(t: &str) -> [u8; 8] {
    let mut k = [0u8; 8];
    let n = t.len().min(8);
    k[..n].copy_from_slice(&t.as_bytes()[..n]);
    k
}

fn observe(s: &Schema, texts: &[Option<TextValue>], seen: &mut Seen) {
    for (f, toks) in placed(s, texts).into_iter().enumerate() {
        let Some(toks) = toks else { continue };
        let max = s.fields[f].analyzer.max_term_bytes();
        for (t, _) in &toks {
            assert!(max.is_none_or(|m| t.len() <= m), "{}: a term of {} bytes past max_term_bytes {max:?}", s.fields[f].analyzer, t.len());
        }
        let extent = toks.iter().map(|t| t.1 + 1).max().unwrap_or(0);
        seen.extent_below_dl |= (extent as usize) < toks.len();
        seen.stacked |= toks.windows(2).any(|w| w[0].1 == w[1].1);
        let mut at: BTreeMap<(&str, u32), u32> = BTreeMap::new();
        for (t, p) in &toks {
            *at.entry((t.as_str(), *p)).or_default() += 1;
        }
        seen.repeated |= at.values().any(|&n| n > 1);
        seen.nul |= toks.iter().any(|(t, _)| t.contains('\0'));
        let short: BTreeSet<[u8; 8]> = toks.iter().filter(|(t, _)| t.len() <= 8).map(|(t, _)| key8(t)).collect();
        seen.same_key |= toks.iter().any(|(t, _)| t.len() > 8 && short.contains(&key8(t)));
    }
}

/// Builds `rows` under `s` both ways and compares the segments' bytes; each row's section must be
/// `reference_section`'s bytes too (G4: a cheaper `analyze_row` changes no output byte).
fn same_segment(s: &Schema, rows: &[Row], impure: Option<u16>, what: &str, seen: &mut Seen) {
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let mut scratch = RowScratch::new();
    let (mut a, mut b) = (builder(s), builder(s));
    for (id, row) in rows.iter().enumerate() {
        row.with(|texts| {
            a.add_row(id as u64, texts, &row.values).unwrap_or_else(|e| panic!("{what}: add_row {row:?}: {e}"));
            let section = analyze(&ra, &mut scratch, texts).unwrap_or_else(|e| panic!("{what}: analyze_row {row:?}: {e}"));
            assert!(section == reference_section(s, texts), "{what}: the section of {row:?} is not the layout's bytes");
            decode_analyzed(s, s.fields.len(), &section, &mut CheckOnly, &|| false).unwrap_or_else(|e| panic!("{what}: decode {row:?}: {e}"));
            b.add_analyzed(id as u64, s.fields.len(), &section, &row.values).unwrap_or_else(|e| panic!("{what}: add_analyzed {row:?}: {e}"));
            observe(s, texts, seen);
        });
    }
    if let Some(c) = impure {
        a.mark_impure(c);
        b.mark_impure(c);
    }
    assert!(bytes(a) == bytes(b), "{what}: the segments differ");
}

/// §4.1's property test: for every analyzer, schema, positions setting and seed, `add_analyzed`
/// of `analyze_row`'s section builds the segment `add_row` builds, byte for byte.
#[test]
fn analyzed_rows_build_identical_segments() {
    let forms = analyzers();
    let seen = std::thread::scope(|sc| {
        let runs: Vec<_> = (0..8u64)
            .map(|seed| {
                let forms = &forms;
                sc.spawn(move || {
                    let mut seen = Seen::default();
                    let shapes: [(&[bool], bool); 3] = [(&[false], false), (&[false, true, false], false), (&[false, true], true)];
                    let data: Vec<Vec<Row>> = shapes.iter().enumerate().map(|(k, (many, cols))| rows(seed * 3 + k as u64, many, *cols)).collect();
                    for form in forms {
                        let a = an(form);
                        for positions in [true, false] {
                            let cols = || vec![ColumnSpec::new(ColumnKind::Int, false), ColumnSpec::new(ColumnKind::Keyword, false)];
                            let what = |k: &str| format!("{form} {k} positions={positions} seed={seed}");
                            same_segment(&schema(&a, shapes[0].0, PositionGaps::Collapse, positions, vec![]), &data[0], None, &what("one field"), &mut seen);
                            for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
                                same_segment(&schema(&a, shapes[1].0, gaps, positions, vec![]), &data[1], None, &what(&format!("three fields {gaps:?}")), &mut seen);
                            }
                            same_segment(&schema(&a, shapes[2].0, PositionGaps::Preserve, positions, cols()), &data[2], Some(1), &what("covered"), &mut seen);
                        }
                    }
                    seen
                })
            })
            .collect();
        runs.into_iter().map(|h| h.join().unwrap()).fold(Seen::default(), Seen::or)
    });
    assert!(seen.extent_below_dl && seen.stacked && seen.repeated && seen.nul && seen.same_key, "{seen:?}");
}

/// C14: an n-gram's longest term is 4 x ngram_max bytes, not maxtoken: every gram of emoji, CJK
/// and mixed text round-trips, the longest a 1,020-byte gram of 255 emoji.
#[test]
fn ngram_terms_round_trip() {
    let emoji = "🚀".repeat(300);
    let cycle: String = ["🚀", "🎉", "😀", "🌍", "🍕"].iter().cycle().take(300).copied().collect();
    let cjk: String = "東京中文字".chars().cycle().take(300).collect();
    let mixed: String = "Straße ﬃ café 東京 🚀 x ".chars().cycle().take(300).collect();
    let values = [emoji.as_str(), cycle.as_str(), cjk.as_str(), mixed.as_str()];
    let mut forms = Vec::new();
    for (min, max) in [(2, 2), (1, 255), (255, 255)] {
        forms.push(format!("ngram ngram={min},{max}"));
        forms.push(format!("ngram ngram={min},{max} prefix_only=on"));
    }
    forms.push("edge_ngram ngram=1,255 case=fold accents=ascii".into());
    let mut longest = 0;
    for form in &forms {
        let a = an(form);
        assert_eq!(a.to_string().contains("maxtoken=256"), true, "{form}: the text form's default maxtoken");
        let s = schema(&a, &[false], PositionGaps::Collapse, true, vec![]);
        let ra = RowAnalyzer::new(Arc::new(s.clone()));
        let mut scratch = RowScratch::new();
        let (mut x, mut y) = (builder(&s), builder(&s));
        for (id, v) in values.iter().enumerate() {
            let texts = [Some(TextValue::One(v))];
            let section = analyze(&ra, &mut scratch, &texts).unwrap_or_else(|e| panic!("{form}: {e}"));
            decode_analyzed(&s, 1, &section, &mut CheckOnly, &|| false).unwrap_or_else(|e| panic!("{form}: {e}"));
            x.add_row(id as u64, &texts, &[]).unwrap();
            y.add_analyzed(id as u64, 1, &section, &[]).unwrap();
            if form.starts_with("ngram") {
                let mut most = 0;
                try_field_tokens(&a, PositionGaps::Collapse, TextValue::One(v), |t, _| most = most.max(t.len())).unwrap();
                longest = longest.max(most);
                // the positive control: with the term limit hard-wired to maxtoken, a long gram is refused
                if most > 256 {
                    oracle::set_term_limit(256);
                    assert_eq!(refused(analyze(&ra, &mut scratch, &texts)), INVALID, "{form}");
                    assert_eq!(refused(decode_analyzed(&s, 1, &section, &mut CheckOnly, &|| false)), INVALID, "{form}");
                    oracle::set_term_limit(0);
                }
            }
        }
        assert!(bytes(x) == bytes(y), "{form}");
    }
    assert_eq!(longest, 1020, "a 255-emoji gram is among the terms");
    assert_eq!(an("ngram ngram=1,255").max_term_bytes(), Some(1020));
    assert_eq!(an("edge_ngram ngram=1,255").max_term_bytes(), None);
    assert_eq!(an("standard").max_term_bytes(), Some(256));
    assert_eq!(an("standard maxtoken=none").max_term_bytes(), None);
}

/// Each limit the decoder checks that the writer can reach (a term past a hand-set term limit,
/// a span total past a test limit) is refused by `analyze_row` first, appending nothing.
#[test]
fn analyze_row_refuses_what_decode_refuses() {
    let s = schema(&an("whitespace"), &[false, false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let mut scratch = RowScratch::new();
    let mut out = BoundedBuf::new(1 << 20);
    out.extend(b"head").unwrap();
    let long = [Some(TextValue::One("abcd abcde")), None];
    let section = analyze(&ra, &mut scratch, &long).unwrap();
    oracle::set_term_limit(4);
    assert_eq!(refused(ra.analyze_row(&mut scratch, &long, &mut out, &|| false)), INVALID);
    assert_eq!(refused(decode_analyzed(&s, 2, &section, &mut CheckOnly, &|| false)), INVALID);
    oracle::set_term_limit(0);
    let six = [Some(TextValue::One("a b c")), Some(TextValue::One("d e f"))];
    let section = analyze(&ra, &mut scratch, &six).unwrap();
    oracle::set_span_limit(5);
    assert_eq!(refused(ra.analyze_row(&mut scratch, &six, &mut out, &|| false)), INVALID);
    assert_eq!(refused(decode_analyzed(&s, 2, &section, &mut CheckOnly, &|| false)), INVALID);
    oracle::set_span_limit(6);
    ra.analyze_row(&mut scratch, &six, &mut out, &|| false).unwrap();
    oracle::set_span_limit(0);
    let written = out.into_inner();
    assert_eq!(&written[..4], b"head", "the refusals appended nothing");
    assert_eq!(&written[4..], &section[..]);
}

/// I21: the whole-row span total is one limit for both builder paths.
#[test]
fn row_span_total_two_fields() {
    let s = schema(&an("whitespace"), &[false, false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let mut scratch = RowScratch::new();
    let (t600, t500) = (words(600), words(500));
    let big = [Some(TextValue::One(t600.as_str())), Some(TextValue::One(t600.as_str()))];
    let small = [Some(TextValue::One(t500.as_str())), Some(TextValue::One(t500.as_str()))];
    let section = analyze(&ra, &mut scratch, &big).unwrap();
    oracle::set_span_limit(1000);
    let (mut a, mut b) = (builder(&s), builder(&s));
    assert_eq!(refused(a.add_row(0, &big, &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    assert_eq!(refused(b.add_analyzed(0, 2, &section, &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    assert_eq!((a.rows(), b.rows()), (0, 0));
    let section = analyze(&ra, &mut scratch, &small).unwrap();
    a.add_row(1, &small, &[]).unwrap();
    b.add_analyzed(1, 2, &section, &[]).unwrap();
    oracle::set_span_limit(0);
    assert!(bytes(a) == bytes(b));
}

/// M4: a `RowAnalyzer`'s own allocation, the schema it shares aside.
#[test]
fn row_analyzer_own_bytes() {
    for n in [1, 10, 1000] {
        let s = Arc::new(schema(&an("standard"), &vec![false; n], PositionGaps::Collapse, true, vec![]));
        let before = allocated();
        let ra = RowAnalyzer::new(s.clone());
        let own = allocated() - before;
        drop(ra);
        assert!(own <= 256 + 32 * n as u64, "{n} fields: {own} bytes");
    }
}

/// A test sink keeping everything the decoder delivers.
#[derive(Default)]
struct Collect(Vec<Field>);

#[derive(Debug, PartialEq)]
struct Field {
    field: usize,
    dl: u32,
    extent: u32,
    terms: Vec<(Vec<u8>, u32, Vec<u32>)>,
}

impl AnalyzedSink for Collect {
    fn field(&mut self, field: usize, dl: u32, extent: u32) -> io::Result<()> {
        self.0.push(Field { field, dl, extent, terms: Vec::new() });
        Ok(())
    }
    fn term(&mut self, term: &[u8], tf: u32, positions: &[u32]) -> io::Result<()> {
        self.0.last_mut().unwrap().terms.push((term.to_vec(), tf, positions.to_vec()));
        Ok(())
    }
}

/// What the decoder must deliver for `texts`, from the tokens as `try_field_tokens` places them.
fn expected(s: &Schema, texts: &[Option<TextValue>]) -> Vec<Field> {
    placed(s, texts)
        .into_iter()
        .enumerate()
        .filter_map(|(f, toks)| {
            let toks = toks?;
            let mut by: BTreeMap<Vec<u8>, Vec<u32>> = BTreeMap::new();
            for (t, p) in &toks {
                by.entry(t.as_bytes().to_vec()).or_default().push(*p);
            }
            let dl = toks.len() as u32;
            let actual = toks.iter().map(|t| t.1 + 1).max().unwrap_or(0);
            let keep = s.fields[f].positions;
            let terms = by.into_iter().map(|(t, ps)| (t, ps.len() as u32, if keep { ps } else { Vec::new() })).collect();
            Some(Field { field: f, dl, extent: actual.max(dl), terms })
        })
        .collect()
}

/// The section `texts` must encode to, written from the layout (`analyzed.rs`'s module docs) and
/// `expected`'s fields: the count of fields present; per field its number, dl, extent - dl and
/// term count; per term (in byte order) the prefix shared with the previous term, the rest's
/// length and bytes, tf, and when the field keeps positions their gaps; all varints.
fn reference_section(s: &Schema, texts: &[Option<TextValue>]) -> Vec<u8> {
    let fields = expected(s, texts);
    let mut out = Vec::new();
    varint(&mut out, fields.len() as u64);
    for f in &fields {
        for v in [f.field as u64, f.dl.into(), (f.extent - f.dl).into(), f.terms.len() as u64] {
            varint(&mut out, v);
        }
        let mut prev: &[u8] = &[];
        for (t, tf, positions) in &f.terms {
            let shared = prev.iter().zip(t).take_while(|(a, b)| a == b).count();
            varint(&mut out, shared as u64);
            varint(&mut out, (t.len() - shared) as u64);
            out.extend_from_slice(&t[shared..]);
            varint(&mut out, (*tf).into());
            let mut last = 0;
            for &p in positions {
                varint(&mut out, (p - last).into());
                last = p;
            }
            prev = t;
        }
    }
    out
}

#[test]
fn analyzed_section_round_trips() {
    for form in ["standard stop=english", "whitespace", "ngram ngram=1,3", "edge_ngram ngram=2,4", "edge_ngram ngram=2,4 stem=english"] {
        for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
            for positions in [true, false] {
                let s = schema(&an(form), &[false, true, false], gaps, positions, vec![]);
                let ra = RowAnalyzer::new(Arc::new(s.clone()));
                let mut scratch = RowScratch::new();
                for row in rows(11, &[false, true, false], false) {
                    row.with(|texts| {
                        let section = analyze(&ra, &mut scratch, texts).unwrap();
                        let mut got = Collect::default();
                        decode_analyzed(&s, 3, &section, &mut got, &|| false).unwrap();
                        assert_eq!(got.0, expected(&s, texts), "{form} {gaps:?} {positions} {row:?}");
                    });
                }
            }
        }
    }
}

#[test]
fn analyzed_section_under_wider_schema() {
    let a = an("standard");
    let (two, four) = (schema(&a, &[false, true], PositionGaps::Preserve, true, vec![]), schema(&a, &[false, true, false, false], PositionGaps::Preserve, true, vec![]));
    let ra = RowAnalyzer::new(Arc::new(two.clone()));
    let mut scratch = RowScratch::new();
    let (mut x, mut y) = (builder(&four), builder(&four));
    for (id, row) in rows(5, &[false, true], false).iter().enumerate() {
        row.with(|texts| {
            let section = analyze(&ra, &mut scratch, texts).unwrap();
            let mut got = Collect::default();
            decode_analyzed(&four, 2, &section, &mut got, &|| false).unwrap();
            assert!(got.0.iter().all(|f| f.field < 2), "fields 2 and 3 absent");
            assert_eq!(got.0, expected(&two, texts));
            let wide: Vec<Option<TextValue>> = texts.iter().copied().chain([None, None]).collect();
            x.add_row(id as u64, &wide, &[]).unwrap();
            y.add_analyzed(id as u64, 2, &section, &[]).unwrap();
        });
    }
    assert!(bytes(x) == bytes(y));
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A hand-written section: varints and raw bytes.
#[derive(Clone, Default)]
struct Sec(Vec<u8>);

impl Sec {
    fn v(mut self, x: u64) -> Sec {
        varint(&mut self.0, x);
        self
    }
    fn b(mut self, bytes: &[u8]) -> Sec {
        self.0.extend_from_slice(bytes);
        self
    }
    /// A term: its shared prefix length, its suffix, its tf.
    fn term(self, shared: u64, suffix: &[u8], tf: u64) -> Sec {
        self.v(shared).v(suffix.len() as u64).b(suffix).v(tf)
    }
}

fn sec() -> Sec {
    Sec::default()
}

/// R21's section list: each malformed section is refused (`analyzed-row-invalid`) by `CheckOnly`
/// and by `add_analyzed`, which then holds no row; a span total past the builder's limit is the
/// builder's own `builder-limit` there, as `add_row` refuses it (I21, `row_span_total_two_fields`).
#[test]
fn analyzed_section_refusals() {
    let w = an("whitespace");
    let with = schema(&w, &[false, false], PositionGaps::Collapse, true, vec![]);
    let without = schema(&w, &[false, false], PositionGaps::Collapse, false, vec![]);
    let short = schema(&an("whitespace maxtoken=4"), &[false, false], PositionGaps::Collapse, true, vec![]);
    // field 0: "a" at 0 and "b" at 1
    let valid = sec().v(1).v(0).v(2).v(0).v(2).term(0, b"a", 1).v(0).term(0, b"b", 1).v(1);
    let bare = sec().v(1).v(0).v(2).v(0).v(2).term(0, b"a", 1).term(0, b"b", 1);
    let accepted = |s: &Schema, fields: usize, sec: &Sec| {
        decode_analyzed(s, fields, &sec.0, &mut CheckOnly, &|| false).unwrap();
        builder(s).add_analyzed(0, fields, &sec.0, &[]).unwrap();
    };
    accepted(&with, 2, &valid);
    accepted(&without, 2, &bare);
    let mut truncated = valid.clone();
    truncated.0.pop();
    let half = 1u64 << 31;
    let cases: Vec<(&str, &Schema, usize, Sec)> = vec![
        ("truncated", &with, 2, truncated),
        ("trailing bytes", &with, 2, valid.clone().b(&[0])),
        ("a varint past 10 bytes", &with, 2, sec().b(&[0x80; 10]).b(&[0])),
        ("a tenth varint byte above 1", &with, 2, sec().b(&[0xff; 9]).b(&[2])),
        ("more fields than the record", &with, 1, sec().v(2).v(0).v(0).v(0).v(0).v(1).v(0).v(0).v(0)),
        ("field ids descending", &with, 2, sec().v(2).v(1).v(0).v(0).v(0).v(0).v(0).v(0).v(0)),
        ("a field id repeated", &with, 2, sec().v(2).v(0).v(0).v(0).v(0).v(0).v(0).v(0).v(0)),
        ("a field id past the record's", &with, 1, sec().v(1).v(1).v(0).v(0).v(0)),
        ("a record wider than the schema", &with, 3, sec().v(0)),
        ("an extent past 2^32 - 1", &with, 2, sec().v(1).v(0).v(0).v(1 << 32).v(0)),
        ("a term count above the bytes left", &with, 2, sec().v(1).v(0).v(1).v(0).v(9).term(0, b"a", 1).v(0)),
        ("a suffix past the bytes left", &with, 2, sec().v(1).v(0).v(1).v(0).v(1).v(0).v(9).b(b"ab")),
        ("a shared prefix past the previous term", &with, 2, sec().v(1).v(0).v(1).v(0).v(1).term(1, b"a", 1).v(0)),
        ("a term past max_term_bytes", &short, 2, sec().v(1).v(0).v(1).v(0).v(1).term(0, b"abcde", 1).v(0)),
        ("terms descending", &with, 2, sec().v(1).v(0).v(2).v(0).v(2).term(0, b"b", 1).v(0).term(0, b"a", 1).v(1)),
        ("a term repeated", &with, 2, sec().v(1).v(0).v(2).v(0).v(2).term(0, b"a", 1).v(0).term(1, b"", 1).v(1)),
        ("tf 0", &with, 2, sec().v(1).v(0).v(0).v(0).v(1).term(0, b"a", 0)),
        ("a tf past the bytes left", &with, 2, sec().v(1).v(0).v(5).v(0).v(1).term(0, b"a", 5).v(0)),
        ("tfs summing past u32", &without, 2, sec().v(1).v(0).v(u32::MAX as u64).v(0).v(2).term(0, b"a", half).term(0, b"b", half)),
        ("tfs summing to other than dl", &with, 2, sec().v(1).v(0).v(3).v(0).v(2).term(0, b"a", 1).v(0).term(0, b"b", 1).v(1)),
        ("a span total past 2^32 - 1", &without, 2, sec().v(2).v(0).v(half).v(0).v(1).term(0, b"a", half).v(1).v(half).v(0).v(1).term(0, b"a", half)),
        ("positions where the field keeps none", &without, 2, valid.clone()),
        ("no positions where the field keeps them", &with, 2, bare.clone()),
        ("positions summing past u32", &with, 2, sec().v(1).v(0).v(2).v(u32::MAX as u64 - 2).v(1).term(0, b"a", 2).v(u32::MAX as u64).v(1)),
        ("a position at the extent", &with, 2, sec().v(1).v(0).v(1).v(0).v(1).term(0, b"a", 1).v(1)),
        ("a position gap past 2^64", &with, 2, sec().v(1).v(0).v(2).v(0).v(1).term(0, b"a", 2).v(1).v(u64::MAX)),
        ("tfs past 2^64", &without, 2, sec().v(1).v(0).v(1).v(0).v(2).term(0, b"a", 1).term(0, b"b", u64::MAX)),
    ];
    for (what, s, fields, sec) in cases {
        assert_eq!(refused(decode_analyzed(s, fields, &sec.0, &mut CheckOnly, &|| false)), INVALID, "{what}: CheckOnly");
        let mut b = builder(s);
        let built = if what.starts_with("a span total") { (io::ErrorKind::InvalidInput, "builder-limit") } else { INVALID };
        assert_eq!(refused(b.add_analyzed(0, fields, &sec.0, &[])), built, "{what}: add_analyzed");
        assert_eq!(b.rows(), 0, "{what}");
    }
    // zero position gaps (one term twice at one position) decode
    let twice = sec().v(1).v(0).v(2).v(2).v(1).term(0, b"a", 2).v(3).v(0);
    let mut got = Collect::default();
    decode_analyzed(&with, 2, &twice.0, &mut got, &|| false).unwrap();
    assert_eq!(got.0, [Field { field: 0, dl: 2, extent: 4, terms: vec![(b"a".to_vec(), 2, vec![3, 3])] }]);
    accepted(&with, 2, &twice);
}

/// Hostile counts and lengths are refused (and long valid terms accepted) without allocating
/// in proportion to them: the decoder materializes nothing.
#[test]
fn analyzed_section_allocation() {
    let w = an("whitespace");
    let with = schema(&w, &[false], PositionGaps::Collapse, true, vec![]);
    let max = schema(&an("whitespace maxtoken=2692"), &[false], PositionGaps::Collapse, false, vec![]);
    let none = schema(&an("whitespace maxtoken=none"), &[false], PositionGaps::Collapse, false, vec![]);
    let long = |n: usize| sec().v(1).v(0).v(1).v(0).v(1).term(0, &vec![b'q'; n], 1);
    let mut many = sec().v(1).v(0).v(10_000).v(0).v(10_000).term(0, &[vec![b'm'; 2689], vec![0; 3]].concat(), 1);
    for i in 1..10_000u32 {
        many = many.term(2689, &i.to_be_bytes()[1..], 1);
    }
    let refusals: Vec<(&str, &Schema, Sec)> = vec![
        ("a term count of 2^60", &with, sec().v(1).v(0).v(0).v(0).v(1 << 60)),
        ("a tf of 2^31 with three bytes left", &with, sec().v(1).v(0).v(1 << 31).v(0).v(1).term(0, b"a", 1 << 31).b(&[0, 0, 0])),
        ("a ten-byte varint ending in 0x02", &with, sec().b(&[0xff; 9]).b(&[2])),
        ("a 2,693-byte term under maxtoken=2692", &max, long(2693)),
    ];
    for (what, s, sec) in refusals {
        let before = allocated();
        assert_eq!(refused(decode_analyzed(s, 1, &sec.0, &mut CheckOnly, &|| false)), INVALID, "{what}");
        assert!(allocated() - before < 64 << 10, "{what}: CheckOnly allocated {}", allocated() - before);
        let mut b = builder(s);
        let before = allocated();
        assert_eq!(refused(b.add_analyzed(0, 1, &sec.0, &[])), INVALID, "{what}");
        assert!(allocated() - before < 64 << 10, "{what}: add_analyzed allocated {}", allocated() - before);
    }
    for (what, s, sec) in [("10,000 terms of 2,692 bytes", &max, many), ("a 5,000-byte term under maxtoken=none", &none, long(5000))] {
        let before = allocated();
        decode_analyzed(s, 1, &sec.0, &mut CheckOnly, &|| false).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(allocated() - before < 64 << 10, "{what}: CheckOnly allocated {}", allocated() - before);
        builder(s).add_analyzed(0, 1, &sec.0, &[]).unwrap_or_else(|e| panic!("{what}: {e}"));
    }
}

/// A section whose terms each share the whole term before and add one byte reconstructs bytes
/// quadratic in its length: ~1 MB here, ~45 GB of terms. Under an analyzer with no term limit
/// (`maxtoken=none`) it passes every per-term check, so the row's distinct term bytes are what
/// bounds it (2^32 - 1, the builder's limit): `CheckOnly` and `add_analyzed` refuse it with
/// `analyzed-row-invalid`, quickly and within a 64 MiB allocation budget, never an abort.
#[test]
fn analyzed_section_term_bytes_bounded() {
    let s = schema(&an("whitespace maxtoken=none"), &[false], PositionGaps::Collapse, false, vec![]);
    let (first, n) = (500_000u64, 83_000u64);
    let mut sec = sec().v(1).v(0).v(n + 1).v(0).v(n + 1).term(0, &vec![b'a'; first as usize], 1);
    for i in 0..n {
        sec = sec.term(first + i, b"a", 1);
    }
    assert!(sec.0.len() < 1 << 20, "{} bytes", sec.0.len());
    let mut b = builder(&s);
    let t = std::time::Instant::now();
    BUDGET.with(|x| x.set(allocated() + (64 << 20)));
    let checked = decode_analyzed(&s, 1, &sec.0, &mut CheckOnly, &|| false).map_err(|e| (e.kind(), id_of(&e)));
    let built = b.add_analyzed(0, 1, &sec.0, &[]).map_err(|e| (e.kind(), id_of(&e)));
    BUDGET.with(|x| x.set(0));
    assert_eq!((checked, built), (Err(INVALID), Err(INVALID)));
    assert_eq!(b.rows(), 0);
    assert!(t.elapsed().as_secs() < 10, "{:?}", t.elapsed());
}

/// The row's distinct term bytes, one limit for the writer, the reader and both builder paths
/// (lowered here): a term repeated counts once, and the field prefix of a several-field key not
/// at all.
#[test]
fn row_term_bytes_limit() {
    let s = schema(&an("whitespace"), &[false, false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let mut scratch = RowScratch::new();
    // 4 + 4 + 3 distinct bytes; "abcd" twice
    let row = [Some(TextValue::One("abcd efgh abcd")), Some(TextValue::One("ijk"))];
    let section = analyze(&ra, &mut scratch, &row).unwrap();
    oracle::set_term_bytes_limit(10);
    assert_eq!(refused(analyze(&ra, &mut scratch, &row)), INVALID);
    assert_eq!(refused(decode_analyzed(&s, 2, &section, &mut CheckOnly, &|| false)), INVALID);
    assert_eq!(refused(builder(&s).add_analyzed(0, 2, &section, &[])), INVALID);
    assert_eq!(refused(builder(&s).add_row(0, &row, &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    oracle::set_term_bytes_limit(11);
    assert_eq!(analyze(&ra, &mut scratch, &row).unwrap(), section);
    decode_analyzed(&s, 2, &section, &mut CheckOnly, &|| false).unwrap();
    let (mut x, mut y) = (builder(&s), builder(&s));
    x.add_row(0, &row, &[]).unwrap();
    y.add_analyzed(0, 2, &section, &[]).unwrap();
    oracle::set_term_bytes_limit(0);
    assert!(bytes(x) == bytes(y));
}

/// R23: the section stops at its buffer's limit.
#[test]
fn analyze_row_limit() {
    let s = schema(&an("whitespace"), &[false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s));
    let text = words(2000);
    assert!(text.len() >= 10_000);
    let mut out = BoundedBuf::new(1000);
    let e = ra.analyze_row(&mut RowScratch::new(), &[Some(TextValue::One(&text))], &mut out, &|| false).unwrap_err();
    assert_eq!((e.kind(), id_of(&e)), (io::ErrorKind::InvalidInput, "row-too-large"));
    assert!(out.len() <= 1000 + 16, "{} bytes written", out.len());
    // the buffer's own refusal: a byte past the limit
    let mut b = BoundedBuf::new(2);
    b.push(1).unwrap();
    b.extend(&[2]).unwrap();
    assert_eq!(refused(b.push(3)), (io::ErrorKind::InvalidInput, "row-too-large"));
    assert_eq!(b.into_inner(), [1, 2]);
}

/// R23 at every limit near a section's length: within 10 bytes of the limit each varint takes the
/// checked path, so at each limit from 20 below the section's length to 20 above it, the section is
/// written whole (its bytes, as unbounded) or refused `row-too-large` with nothing written. The
/// rows' varints run to several bytes (positions past 127 and 16,383, a 200-byte suffix).
#[test]
fn analyze_row_at_each_limit_near_its_length() {
    let s = schema(&an("whitespace maxtoken=none"), &[false, true], PositionGaps::Preserve, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s));
    let long = "q".repeat(200);
    let many: Vec<String> = (0..3).map(|i| format!("{} w{i}", words(20_000))).collect();
    let rows: [(String, Vec<&str>); 3] = [
        ("a b c".into(), vec!["d"]),
        (format!("{} {long} {long}x z", words(300)), vec!["k", &long]),
        (words(9000), many.iter().map(String::as_str).collect()),
    ];
    let mut scratch = RowScratch::new();
    for (one, list) in &rows {
        let texts = [Some(TextValue::One(one)), Some(TextValue::Many(list))];
        let full = analyze(&ra, &mut scratch, &texts).unwrap();
        for limit in full.len() - 20..=full.len() + 20 {
            let mut out = BoundedBuf::new(limit);
            let r = ra.analyze_row(&mut scratch, &texts, &mut out, &|| false);
            match limit >= full.len() {
                true => assert!(r.is_ok() && out.into_inner() == full, "limit {limit} of {}", full.len()),
                false => {
                    assert_eq!(refused(r), (io::ErrorKind::InvalidInput, "row-too-large"), "limit {limit} of {}", full.len());
                    assert!(out.is_empty(), "limit {limit}: {} bytes left", out.len());
                }
            }
            // as the raw path's preflight writes it: kept whole, or not kept with nothing written
            let mut out = BoundedBuf::new(limit);
            let kept = ra.analyze_or_check(&mut scratch, &texts, &mut out, &|| false).unwrap();
            let want = if limit >= full.len() { full.clone() } else { Vec::new() };
            assert!(kept == (limit >= full.len()) && out.into_inner() == want, "analyze_or_check, limit {limit} of {}", full.len());
        }
    }
}

fn million() -> String {
    "a ".repeat(1_000_000)
}

#[test]
fn analyze_row_cancels() {
    let s = schema(&an("whitespace"), &[false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s));
    let text = million();
    let mut out = BoundedBuf::new(usize::MAX);
    let e = ra.analyze_row(&mut RowScratch::new(), &[Some(TextValue::One(&text))], &mut out, &|| true).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(out.len(), 0);
}

#[test]
fn analyze_row_cadence() {
    let s = schema(&an("whitespace"), &[false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s));
    let text = million();
    let calls = Cell::new(0u64);
    let mut out = BoundedBuf::new(usize::MAX);
    ra.analyze_row(&mut RowScratch::new(), &[Some(TextValue::One(&text))], &mut out, &|| {
        calls.set(calls.get() + 1);
        false
    })
    .unwrap();
    let least = 1_000_000 / 4096;
    assert!((least..=least + 1).contains(&calls.get()), "{} calls", calls.get());
}

/// M4: the scratch shrinks back after an oversized row.
#[test]
fn row_scratch_retains_little() {
    let s = schema(&an("whitespace maxtoken=none"), &[false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s));
    let mut scratch = RowScratch::new();
    let word = "z".repeat(999);
    let big: String = (0..50_000).map(|i| format!("{word}{} ", i % 10)).collect();
    assert!(big.len() >= 50_000_000);
    for text in [big.as_str(), &"small words ".repeat(8)] {
        let mut out = BoundedBuf::new(usize::MAX);
        ra.analyze_row(&mut scratch, &[Some(TextValue::One(text))], &mut out, &|| false).unwrap();
        scratch.shrink_to(1 << 20);
        assert!(scratch.retained_bytes() <= 1 << 20, "{} bytes retained", scratch.retained_bytes());
    }
}

/// C16: `position_bound` from text lengths alone bounds every field's last position + 1 and the
/// row's span total, for every analyzer that gives a bound.
#[test]
fn position_bound_is_conservative() {
    let thousand: Vec<String> = (0..1000).map(|i| format!("e{i}")).collect();
    for tok in every_tokenizer() {
        let a = an(tok);
        for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
            let s = schema(&a, &[false, true, false], gaps, true, vec![]);
            let ra = RowAnalyzer::new(Arc::new(s.clone()));
            let mut data = rows(21, &[false, true, false], false);
            data.push(Row { texts: vec![Val::Null, Val::Many(thousand.clone()), Val::One(String::new())], values: Vec::new() });
            for row in &data {
                row.with(|texts| {
                    let bound = ra.position_bound(texts);
                    let Some(bound) = bound else {
                        assert_eq!(a.positions_per_byte(), None, "{tok}: no bound only where the analyzer gives none");
                        return;
                    };
                    let fields = placed(&s, texts);
                    let spans: u64 = fields.iter().flatten().map(|t| t.len() as u64).sum();
                    let last = fields.iter().flatten().filter_map(|t| t.last().map(|x| x.1 as u64 + 1)).max().unwrap_or(0);
                    assert!(bound >= spans && bound >= last, "{tok} {gaps:?}: bound {bound}, spans {spans}, last + 1 {last}: {row:?}");
                });
            }
            // convert= has no bound per byte of the value, but one per converted byte (item (a))
            if a.positions_per_byte().is_none() && !tok.contains("convert=") {
                assert_eq!(ra.position_bound(&[Some(TextValue::One("x"))]), None, "{tok}");
            }
        }
    }
}

/// Task 6 item (a): a `convert=` row's preflight (`position_bound`: the converted text's bytes
/// times the tokenizer's own bound) decides as `check_row` does: at position and span limits
/// around the row's bound and around its actual counts, accepting without analysis only rows the
/// full check accepts, so `append`'s decision is the full check's.
#[test]
fn convert_preflight_decides_as_check_row() {
    if !cfg!(feature = "chinese-convert") {
        return;
    }
    let mut forms = vec!["chinese_compatible convert=t2s", "chinese_compatible convert=s2twp maxtoken=4", "chinese_compatible convert=tw2sp long=truncate"];
    if cfg!(feature = "jieba") {
        forms.extend(["jieba convert=s2twp", "jieba convert=t2s maxtoken=4", "jieba search_mode=off convert=s2t", "jieba convert=tw2s long=truncate"]);
    }
    let zh = ["漢語拼音方案是中華人民共和國的漢字注音拉丁化方案", "鼠标和键盘是计算机的输入设备 软件 ABC def 123", "憂鬱的台灣烏龜，在信息技術和網絡上", "中华人民共和国成立了。我们在北京大学学习计算机科学与技术"];
    let row = |one: &str, many: &[&str]| Row { texts: vec![Val::One(one.to_string()), Val::Many(many.iter().map(|t| t.to_string()).collect())], values: Vec::new() };
    let data = [row(zh[0], &[zh[1], zh[2]]), row(zh[3], &[zh[3], zh[0], zh[1]]), row(&zh.concat(), &[]), row("", &[zh[2]])];
    let mut decided = (0, 0);
    for form in forms {
        let a = an(form);
        assert_eq!(a.positions_per_byte(), None, "{form}: still no bound per byte of the value");
        for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
            let s = schema(&a, &[false, true], gaps, true, vec![]);
            let ra = RowAnalyzer::new(Arc::new(s.clone()));
            let mut scratch = RowScratch::new();
            for r in &data {
                r.with(|texts| {
                    let bound = ra.position_bound(texts).unwrap_or_else(|| panic!("{form}: a convert= row has a bound"));
                    let fields = placed(&s, texts);
                    let spans: u64 = fields.iter().flatten().map(|t| t.len() as u64).sum();
                    let last = fields.iter().flatten().filter_map(|t| t.last().map(|x| x.1 as u64 + 1)).max().unwrap_or(0);
                    assert!(bound >= spans && bound >= last, "{form} {gaps:?}: bound {bound}, spans {spans}, last + 1 {last}");
                    let mut limits = vec![spans, last, bound];
                    limits.extend([spans, last, bound].map(|n| n + 1));
                    limits.extend([spans, last, bound].iter().filter(|&&n| n > 1).map(|n| n - 1));
                    for limit in limits {
                        for (position, span) in [(limit, 0), (0, limit)] {
                            oracle::set_position_limit(position);
                            oracle::set_span_limit(span);
                            let (p, sp) = row_limits();
                            let full = ra.check_row(&mut scratch, texts, &|| false);
                            if let Err(e) = &full {
                                assert_eq!((e.kind(), id_of(e)), (io::ErrorKind::InvalidData, "row-positions-over-limit"), "{form}");
                            }
                            // append's decision: the bound within both limits accepts, else the full check decides
                            let preflight = bound <= p.min(sp) || full.is_ok();
                            assert_eq!(preflight, full.is_ok(), "{form} {gaps:?}: limits {p}/{sp}, bound {bound}, spans {spans}, last + 1 {last}");
                            decided.0 += usize::from(bound <= p.min(sp));
                            decided.1 += usize::from(full.is_err());
                        }
                    }
                    oracle::set_position_limit(0);
                    oracle::set_span_limit(0);
                });
            }
        }
    }
    assert!(decided.0 > 0 && decided.1 > 0, "both the preflight's acceptances and the full check's refusals: {decided:?}");
}

fn one(t: &str) -> Option<TextValue<'_>> {
    Some(TextValue::One(t))
}

/// C16, each field tokenized once: `analyze_or_check` writes the section `analyze_row` writes where
/// it is kept, and otherwise (its buffer full, a term past a section's own limit) checks the rest
/// of the row, refusing what `check_row` refuses with the same error.
#[test]
fn analyze_or_check_decides_as_check_row() {
    let s = schema(&an("whitespace"), &[false, false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s));
    let mut scratch = RowScratch::new();
    let (w50, w60, w101) = (words(50), words(60), words(101));
    let (eight, w101x) = ("abcdefgh ijklmnop", format!("{w101} x"));
    // (row, the section's room, the row's own term bytes limit and the term limit (0: none),
    // fields tokenized, what both paths make of it)
    let rows: [([Option<TextValue>; 2], usize, (u64, usize), u64, &str); 11] = [
        ([one(&w50), one(&w50)], usize::MAX, (0, 0), 2, "kept"),
        // within the limits: its buffer fills
        ([one(&w50), one(&w50)], 10, (0, 0), 2, "raw"),
        // field 0's positions (the last at 100)
        ([one(&w101), None], usize::MAX, (0, 0), 1, "refused"),
        // the span total (120 of 100), whether or not the buffer filled first
        ([one(&w60), one(&w60)], usize::MAX, (0, 0), 2, "refused"),
        ([one(&w60), one(&w60)], 10, (0, 0), 2, "refused"),
        // field 1's positions once field 0 filled the buffer
        ([one(&w50), one(&w101x)], 10, (0, 0), 2, "refused"),
        ([None, one(&w101)], 0, (0, 0), 1, "refused"),
        // a limit only sections have ends the section, and the row is checked on: the row's
        // distinct term bytes (16 of 10), or one term past the field's term limit (8 bytes of 4,
        // the analyzer's own limit capped by hand, as no analyzer emits past its own)
        ([one(eight), one(&w50)], usize::MAX, (10, 0), 2, "raw"),
        ([one(eight), one(&w101)], usize::MAX, (10, 0), 2, "refused"),
        ([one("abcdefgh x"), one(&w50)], usize::MAX, (0, 4), 2, "raw"),
        ([one("abcdefgh"), one(&w101)], usize::MAX, (0, 4), 2, "refused"),
    ];
    oracle::set_position_limit(100);
    for (i, (texts, room, (term_bytes, term_limit), fields, want)) in rows.iter().enumerate() {
        oracle::set_term_bytes_limit(*term_bytes);
        oracle::set_term_limit(*term_limit);
        let mut out = BoundedBuf::new(*room);
        oracle::take_fields_tokenized();
        let r = ra.analyze_or_check(&mut scratch, texts, &mut out, &|| false);
        assert_eq!(oracle::take_fields_tokenized(), *fields, "row {i}: each field tokenized once");
        let checked = ra.check_row(&mut scratch, texts, &|| false);
        let full = analyze(&ra, &mut scratch, texts);
        let got = match (r, checked) {
            (Ok(true), Ok(())) => {
                assert!(out.into_inner() == full.unwrap(), "row {i}");
                "kept"
            }
            (Ok(false), Ok(())) => {
                assert!(out.is_empty(), "row {i}: {} bytes left", out.len());
                // what `analyze_row` makes of it: a section past the room, or that limit's refusal
                match full {
                    Ok(f) => assert!(f.len() > *room, "row {i}"),
                    Err(e) => {
                        assert_eq!((e.kind(), id_of(&e)), INVALID, "row {i}: {e}");
                        if *term_limit != 0 {
                            assert!(e.to_string().contains("a term of 8 bytes where field 0's analyzer emits at most 4"), "row {i}: {e}");
                        }
                    }
                }
                "raw"
            }
            (Err(e), Err(c)) => {
                assert_eq!((e.kind(), id_of(&e), e.to_string()), (c.kind(), id_of(&c), c.to_string()), "row {i}");
                "refused"
            }
            (r, c) => panic!("row {i}: {r:?} where check_row gives {c:?}"),
        };
        assert_eq!(got, *want, "row {i}");
    }
    oracle::set_term_limit(0);
    oracle::set_term_bytes_limit(0);
    oracle::set_position_limit(0);
}

/// A segment's distinct-term limit (lowered here), one limit for both builder paths. `add_analyzed`
/// counts a row's new terms only once its term count could pass the limit (`NewTerms`): rows whose
/// count passes it while their new terms don't are taken, a row with one new term too many is
/// refused, and the refusal changes nothing.
#[test]
fn distinct_term_limit_both_paths() {
    let s = schema(&an("whitespace"), &[false, false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let mut scratch = RowScratch::new();
    let rows: [[Option<TextValue>; 2]; 4] = [
        [one("a b c"), None],
        // 4 terms on 3: past the limit by their count, 1 of them new
        [one("a b c d"), None],
        // field 1's "a" is a term of its own: 1 new
        [one("a b"), one("a")],
        // 1 new on 5
        [one("e"), None],
    ];
    let sections: Vec<Vec<u8>> = rows.iter().map(|r| analyze(&ra, &mut scratch, r).unwrap()).collect();
    oracle::set_distinct_term_limit(5);
    let (mut x, mut y) = (builder(&s), builder(&s));
    for (id, (row, section)) in rows.iter().zip(&sections).enumerate().take(3) {
        x.add_row(id as u64, row, &[]).unwrap();
        y.add_analyzed(id as u64, 2, section, &[]).unwrap();
    }
    let e = y.add_analyzed(3, 2, &sections[3], &[]).unwrap_err();
    assert_eq!((e.kind(), id_of(&e)), (io::ErrorKind::InvalidInput, "builder-limit"));
    assert!(e.to_string().contains("a segment holds at most 5 distinct terms"), "{e}");
    assert_eq!(refused(x.add_row(3, &rows[3], &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    assert_eq!((x.rows(), y.rows()), (3, 3));
    oracle::set_distinct_term_limit(0);
    assert!(bytes(x) == bytes(y));
}

/// C16: `check_row` refuses exactly the rows `add_row` refuses, at a reduced limit.
#[test]
fn check_row_matches_builder() {
    oracle::set_position_limit(1000);
    let s = schema(&an("whitespace"), &[true], PositionGaps::Preserve, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let mut scratch = RowScratch::new();
    let (eleven, ten) = (vec!["w"; 11], vec!["w"; 10]);
    let over = [Some(TextValue::Many(&eleven))];
    let under = [Some(TextValue::Many(&ten))];
    assert_eq!((ra.position_bound(&over), ra.position_bound(&under)), (Some(1001), Some(901)));
    // ruling P5: the 10-element row is safe without analysis, the 11-element one is not
    let safe = |b: Option<u64>| b.is_some_and(|b| b <= row_limits().0.min(row_limits().1));
    assert_eq!(row_limits(), (1000, 1000));
    assert!(safe(ra.position_bound(&under)) && !safe(ra.position_bound(&over)));
    assert_eq!(refused(ra.check_row(&mut scratch, &over, &|| false)), (io::ErrorKind::InvalidData, "row-positions-over-limit"));
    assert_eq!(refused(builder(&s).add_row(0, &over, &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    ra.check_row(&mut scratch, &under, &|| false).unwrap();
    builder(&s).add_row(0, &under, &[]).unwrap();
    oracle::set_position_limit(0);
    oracle::set_span_limit(1000);
    let s = schema(&an("whitespace"), &[false, false], PositionGaps::Collapse, true, vec![]);
    let ra = RowAnalyzer::new(Arc::new(s.clone()));
    let (t600, t500) = (words(600), words(500));
    let over = [Some(TextValue::One(t600.as_str())), Some(TextValue::One(t600.as_str()))];
    let under = [Some(TextValue::One(t500.as_str())), Some(TextValue::One(t500.as_str()))];
    assert_eq!(refused(ra.check_row(&mut scratch, &over, &|| false)), (io::ErrorKind::InvalidData, "row-positions-over-limit"));
    assert_eq!(refused(builder(&s).add_row(0, &over, &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    ra.check_row(&mut scratch, &under, &|| false).unwrap();
    builder(&s).add_row(0, &under, &[]).unwrap();
    oracle::set_span_limit(0);
    assert_eq!(row_limits(), (u64::from(u32::MAX), u64::from(u32::MAX)));
}

/// One string in one collapsing field (`add_row`'s fast path) meets the position limit itself,
/// not only through the span count: under a span limit above it, the row whose last position
/// reaches the limit is refused, as the general path (a one-element list) refuses it.
#[test]
fn one_string_position_limit() {
    oracle::set_position_limit(1000);
    oracle::set_span_limit(5000);
    let s = schema(&an("standard stop=english"), &[false], PositionGaps::Collapse, true, vec![]);
    let at = vec!["w"; 1000].join(" ");
    let over = vec!["w"; 1001].join(" ");
    let stopped = format!("{} the", over); // a dropped last token takes no position
    for text in [&at, &over, &stopped] {
        let one = builder(&s).add_row(0, &[Some(TextValue::One(text))], &[]).map_err(|e| (e.kind(), id_of(&e)));
        let many = builder(&s).add_row(0, &[Some(TextValue::Many(&[text.as_str()]))], &[]).map_err(|e| (e.kind(), id_of(&e)));
        assert_eq!(one, many);
    }
    builder(&s).add_row(0, &[Some(TextValue::One(&at))], &[]).unwrap();
    assert_eq!(refused(builder(&s).add_row(0, &[Some(TextValue::One(&over))], &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    oracle::set_position_limit(0);
}

/// I21: every caller that places terms meets the position limit at its own error boundary.
#[test]
fn placement_boundaries() {
    oracle::set_position_limit(1000);
    let w = an("whitespace");
    let (over, at) = (words(1001), words(1000));
    let positions = |r: io::Result<bool>| r.map_err(|e| id_of(&e));
    // the builder
    let s = schema(&w, &[false], PositionGaps::Collapse, true, vec![]);
    assert_eq!(refused(builder(&s).add_row(0, &[Some(TextValue::One(&over))], &[])), (io::ErrorKind::InvalidInput, "builder-limit"));
    builder(&s).add_row(0, &[Some(TextValue::One(&at))], &[]).unwrap();
    // recheck
    let q = Query::parse_tin(&w, "w5").unwrap();
    let m = q.matcher().unwrap();
    assert_eq!(positions(m.matches_value(&w, PositionGaps::Collapse, TextValue::One(&over))), Err("row-positions-over-limit"));
    assert_eq!(positions(m.matches_value(&w, PositionGaps::Collapse, TextValue::One(&at))), Ok(true));
    assert_eq!(positions(m.matches(&w, &over)), Err("row-positions-over-limit"));
    // highlighting
    assert!(highlights(&w, PositionGaps::Collapse, TextValue::One(&over), std::slice::from_ref(&q)).is_err());
    assert!(highlights(&w, PositionGaps::Collapse, TextValue::One(&at), std::slice::from_ref(&q)).is_ok());
    assert!(placed_tokens(&w, PositionGaps::Collapse, TextValue::One(&over), |_, _, _, _| {}).is_err());
    assert!(placed_tokens(&w, PositionGaps::Collapse, TextValue::One(&at), |_, _, _, _| {}).is_ok());
    // rescoring's terms place nothing
    let mut n = 0;
    field_terms(&w, PositionGaps::Collapse, TextValue::One(&over), |_| n += 1);
    assert_eq!(n, 1001);
    // TIN: one word of 1,001 tokens (maxtoken splits it)
    let four = an("standard maxtoken=4");
    let parse = |n: usize| Query::parse_tin_field(&four, PositionGaps::Collapse, &"abcd".repeat(n), &TinqlOptions::default());
    assert_eq!(refused(parse(1001)).1, "row-positions-over-limit");
    parse(1000).unwrap();
    oracle::set_position_limit(0);
}

// ---- Task 4: a merge held in memory, and an in-memory segment's own bytes (R2)

/// Three segments of one schema (two fields, a covered column), each with rows of its own words.
fn three_segments() -> (Arc<Schema>, Vec<bitbm25::Segment>) {
    let cols = vec![ColumnSpec::new(ColumnKind::Int, false)];
    let s = Arc::new(schema(&an("whitespace"), &[false, true], PositionGaps::Preserve, true, cols));
    let segs = (0..3u64)
        .map(|k| {
            let mut b = builder(&s);
            for r in 0..(40 + 30 * k) {
                let (one, many) = (format!("w{} k{k} w{}", r % 7, r * 3 % 11), [format!("t{}", r % 5), format!("k{k}")]);
                let many: Vec<&str> = many.iter().map(String::as_str).collect();
                b.add_row(k * 1000 + r, &[Some(TextValue::One(&one)), Some(TextValue::Many(&many))], &[Value::Int(r as i64)]).unwrap();
            }
            b.finish().unwrap()
        })
        .collect();
    (s, segs)
}

fn merge_of(schema: &Arc<Schema>, segs: &[bitbm25::Segment]) -> bitbm25::Merge {
    bitbm25::Merge::in_schema(schema.clone(), segs.iter().map(|s| bitbm25::Part::new(s.clone(), None)).collect()).unwrap()
}

/// `Merge::finish` then `Segment::write_to` writes exactly W0's `Merge::write_to` bytes (both of
/// its paths: in memory and through a scratch directory), says how many, and a merge of finished
/// merges is the same again. `finish` refuses a scratch directory and a memory budget alike,
/// pointing to `write_to` (not to the scratch directory it would then refuse).
#[test]
fn merge_finish_equals_write_to() {
    let (s, segs) = three_segments();
    let mut w0 = Vec::new();
    merge_of(&s, &segs).write_to(&mut w0).unwrap();
    let scratch = std::env::temp_dir().join(format!("bitbm25-merge-finish-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let mut w0_scratch = Vec::new();
    merge_of(&s, &segs).scratch(&scratch).write_to(&mut w0_scratch).unwrap();
    std::fs::remove_dir_all(&scratch).unwrap();
    assert_eq!(w0, w0_scratch, "W0's two paths agree");
    let merged = merge_of(&s, &segs).finish().unwrap();
    let mut out = Vec::new();
    let n = merged.write_to(&mut out).unwrap();
    assert_eq!(out, w0, "finish, then write_to");
    assert_eq!(n, out.len() as u64);
    assert_eq!(merged.serialized_len(), out.len() as u64);
    // a run of finished merges, merged: what one merge of all the inputs writes
    let first = merge_of(&s, &segs[..2]).finish().unwrap();
    let again = merge_of(&s, &[first, segs[2].clone()]).finish().unwrap();
    let mut out2 = Vec::new();
    again.write_to(&mut out2).unwrap();
    assert_eq!(out2, w0, "merged in two steps");
    // under a wider current schema (a later jsonb path's column): the merged segment is its
    let mut wide = (*s).clone();
    wide.id.paths = 1;
    wide.columns.push(ColumnSpec::new(ColumnKind::Keyword, false));
    let wide = Arc::new(wide);
    let mut w0_wide = Vec::new();
    merge_of(&wide, &segs).write_to(&mut w0_wide).unwrap();
    let mut out3 = Vec::new();
    merge_of(&wide, &segs).finish().unwrap().write_to(&mut out3).unwrap();
    assert_ne!(w0_wide, w0, "the wider schema shows in the segment");
    assert_eq!(out3, w0_wide, "finish under the current schema");
    let dir = std::env::temp_dir().join(format!("bitbm25-merge-finish-refused-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (what, m) in [("a budget", merge_of(&s, &segs).memory(1 << 30)), ("a scratch directory", merge_of(&s, &segs).scratch(&dir)), ("both", merge_of(&s, &segs).memory(1 << 30).scratch(&dir))] {
        let e = m.finish().map(|s| s.info()).expect_err(what);
        assert_eq!((e.kind(), id_of(&e)), (io::ErrorKind::InvalidInput, "invalid-input"), "{what}");
        let text = e.to_string();
        assert!(text.contains("use write_to") && !text.contains("set Merge::scratch"), "{what}: {text}");
    }
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing written under the scratch directory");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `Segment::write_to` writes what `Builder::write_to` writes for the same rows, says how many,
/// and `serialized_len` (no section read) is that count, for every shape.
#[test]
fn segment_write_to_equals_builder() {
    let (s, segs) = three_segments();
    for (k, seg) in segs.iter().enumerate() {
        let mut out = Vec::new();
        let n = seg.write_to(&mut out).unwrap();
        assert_eq!(n, out.len() as u64);
        assert_eq!(seg.serialized_len(), n, "segment {k}");
        assert_eq!(seg.info().bytes, n, "segment {k}");
        assert_eq!(bitbm25::Segment::from_bytes(Arc::new(aligned(&out))).unwrap().info(), seg.info());
    }
    // one field without positions, and an empty segment
    for (positions, rows) in [(false, 25u64), (true, 0)] {
        let s1 = schema(&an("whitespace"), &[false], PositionGaps::Collapse, positions, vec![]);
        let fill = |b: &mut Builder| (0..rows).for_each(|r| b.add_row(r, &[Some(TextValue::One(&format!("w{} w{}", r % 3, r)))], &[]).unwrap());
        let (mut a, mut b) = (builder(&s1), builder(&s1));
        fill(&mut a);
        fill(&mut b);
        let want = bytes(a);
        let seg = b.finish().unwrap();
        let mut out = Vec::new();
        assert_eq!(seg.write_to(&mut out).unwrap(), want.len() as u64);
        assert_eq!(out, want, "positions {positions}, {rows} rows");
        assert_eq!(seg.serialized_len(), want.len() as u64);
    }
    let _ = s;
}

/// Bytes copied to an 8-aligned buffer (as `Segment::from_bytes` takes them).
fn aligned(b: &[u8]) -> Aligned {
    let mut words = vec![0u64; b.len().div_ceil(8)];
    // SAFETY: `words` holds at least `b.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), words.as_mut_ptr().cast::<u8>(), b.len()) };
    Aligned(words, b.len())
}

struct Aligned(Vec<u64>, usize);

impl AsRef<[u8]> for Aligned {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the first `len` bytes of the words, initialized by `aligned`.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.1) }
    }
}
