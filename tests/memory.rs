//! Allocation bounds of the engine contract, under a counting global allocator. Its own test
//! binary, and its tests run one at a time. The counters are the calling thread's (fixes-fr8 item
//! 10): libtest's own threads allocate while a test measures (its main thread starts the next
//! test and reports the last), and process-wide counters took their bytes for the test's. What a
//! test measures runs on its own thread, but for `merge_heap_within_budget`'s workers, whose bytes
//! it counts on purpose (`all`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use bitbm25::{oracle, Agg, Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, GroupKey, Merge, Part, Query, Schema, SchemaId, Search, TextValue, Value, Visibility};

#[path = "support/tapes.rs"]
mod tapes;

struct Counting;

/// Where a thread's live bytes start: a thread that frees what another allocated stays above zero.
const START: usize = 1 << 40;

// const-initialized and with no destructor, so the allocator allocates nothing to reach them
thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(START) };
    static PEAK: Cell<usize> = const { Cell::new(START) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) }; // allocation calls (a realloc is one)
    static APART: Cell<bool> = const { Cell::new(false) }; // what is allocated and freed now isn't counted
    static REFUSE: Cell<usize> = const { Cell::new(0) }; // the n-th allocation of 2 KiB or more from now fails (0: none)
}

/// Runs `f`, whose allocations aren't counted, nor its frees: a test's own store.
fn apart(f: &mut dyn FnMut()) {
    APART.set(true);
    f();
    APART.set(false);
}

static SERIAL: Mutex<()> = Mutex::new(()); // taken poisoned too: a failed test leaves the rest their own verdicts

/// Every thread's bytes together, for what runs on threads of its own.
mod all {
    use super::AtomicUsize;
    pub static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);
}

// SAFETY: forwards to System, counting bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if REFUSE.get() > 0 && l.size() >= 2 << 10 && !APART.get() {
            REFUSE.set(REFUSE.get() - 1);
            if REFUSE.get() == 0 {
                return std::ptr::null_mut();
            }
        }
        let p = unsafe { System.alloc(l) };
        if !p.is_null() && !APART.get() {
            ALLOCS.set(ALLOCS.get() + 1);
            LIVE.set(LIVE.get() + l.size());
            PEAK.set(PEAK.get().max(LIVE.get()));
            let now = all::LIVE.fetch_add(l.size(), Relaxed) + l.size();
            all::PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        if APART.get() {
            return;
        }
        LIVE.set(LIVE.get() - l.size());
        all::LIVE.fetch_sub(l.size(), Relaxed);
    }
}

#[global_allocator]
static A: Counting = Counting;

fn builder() -> Builder {
    let mut o = BuildOptions::default();
    o.analyzer = Analyzer::whitespace();
    o.positions = true;
    Builder::new(o).unwrap()
}

#[test]
fn builder_memory_bytes_tracks_heap() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let docs = oracle::corpus(20000, 3, 60);
    let before = LIVE.get();
    let mut b = builder();
    let mut last = 0;
    for (i, d) in docs.iter().enumerate() {
        b.add(i as u64, d).unwrap();
        if i % 1000 == 999 {
            let (est, heap) = (b.memory_bytes(), LIVE.get() - before);
            assert!(est >= last, "memory_bytes went down: {last} to {est}");
            assert!(est * 2 >= heap && est <= heap * 2, "row {i}: memory_bytes {est}, heap {heap}");
            last = est;
        }
    }
}

/// What a term costs beside its name and postings: a word of 16 bytes that one row has, in 80 bytes at
/// most, and one more posting of a word that many rows have, in 4. (A build cuts its runs by this.)
#[test]
fn builder_holds_terms_densely() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let held = |rows: u64, row: &dyn Fn(u64) -> String| {
        let before = LIVE.get();
        let mut b = Builder::new({
            let mut o = BuildOptions::default();
            o.analyzer = Analyzer::whitespace();
            o
        })
        .unwrap();
        for i in 0..rows {
            b.add(i, &row(i)).unwrap();
        }
        (LIVE.get() - before) as f64
    };
    let word = |i: u64| format!("{:016x}", i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let once = held(50_000, &|i| (0..4).map(|k| word(4 * i + k)).collect::<Vec<_>>().join(" ")) / 200_000.0;
    let often = held(50_000, &|i| (0..40).map(|k| word((i * 7 + k * k) % 200)).collect::<Vec<_>>().join(" ")) / 2_000_000.0;
    assert!(once <= 80.0 && often <= 4.0, "{once:.1} bytes a word, {often:.2} a posting");
}

/// Covered column values count too: a row of short text and a 200-byte keyword holds mostly the
/// keyword (a host cutting segments by `memory_bytes` would otherwise overrun its bound).
#[test]
fn builder_memory_bytes_counts_columns() {
    use bitbm25::{ColumnKind, ColumnSpec, FieldSpec, Schema, SchemaId, TextValue, Value};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut o = BuildOptions::default();
    o.schema = Some(Schema::new(SchemaId { base: 1, paths: 0 }, vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Keyword, false)]));
    let before = LIVE.get();
    let mut b = Builder::new(o).unwrap();
    for i in 0..20_000u64 {
        let key = format!("{i:0>200}");
        b.add_row(i, &[Some(TextValue::One("w"))], &[Value::Keyword(key.as_bytes().into())]).unwrap();
        if i % 1000 == 999 {
            let (est, heap) = (b.memory_bytes(), LIVE.get() - before);
            assert!(est * 2 >= heap && est <= heap * 2, "row {i}: memory_bytes {est}, heap {heap}");
        }
    }
}

/// The rows whose visibility an aggregate must ask about are charged at 24 bytes each, and take no
/// more: they were pushed one by one onto a list that held up to three times that while it grew.
#[test]
fn aggregate_asks_about_rows_within_its_charge() {
    /// Every row is visible, and every one must be asked about.
    struct Ask;
    impl Visibility for Ask {
        fn all_visible(&mut self, _: std::ops::RangeInclusive<u64>) -> bool {
            false
        }
        fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
            Ok(ids.len() as u64)
        }
        fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> std::io::Result<()> {
            out.clear();
            out.resize(ids.len(), true);
            Ok(())
        }
    }
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const ROWS: usize = 100_000;
    let mut o = BuildOptions::default();
    o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Int, false)]));
    let mut b = Builder::new(o).unwrap();
    for i in 0..ROWS {
        b.add_row(i as u64, &[Some(TextValue::One("x"))], &[Value::Int(i as i64 % 5)]).unwrap();
    }
    let search = Search::new(vec![Part::new(b.finish().unwrap(), None)], Query::Term("x".into())).unwrap();
    // the rows, a block's 24 bytes for every 64 of them, and room for the five groups
    let charge = 24 * ROWS + 24 * ROWS.div_ceil(64) + (16 << 10);
    let before = LIVE.get();
    PEAK.set(before);
    let out = search.aggregate_by(&[Agg::Count(None)], &[GroupKey::Column(0)], charge, &mut Ask).unwrap();
    let peak = PEAK.get() - before;
    assert_eq!(out.groups.len(), 5);
    // beside the charge: the ids and answers of one chunk of 65,536 rows, and the search's own
    let fixed = 9 * (1 << 16) + (256 << 10);
    eprintln!("an aggregate that asks about {ROWS} rows: peak {peak}, charged at most {charge}, {fixed} beside it");
    assert!(peak <= charge + fixed, "peak {peak} past {charge} charged and {fixed} beside it");
}

/// A count whose every block has a row to check holds 16 bytes for each, up to 48 while their list
/// grows, beside one chunk of 65,536 ids.
#[test]
fn count_holds_a_blocks_rows_as_a_mask() {
    /// Every row is visible, and every one must be asked about.
    struct Ask;
    impl Visibility for Ask {
        fn all_visible(&mut self, _: std::ops::RangeInclusive<u64>) -> bool {
            false
        }
        fn count_visible(&mut self, ids: &[u64]) -> std::io::Result<u64> {
            Ok(ids.len() as u64)
        }
    }
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const ROWS: usize = 600_000;
    let mut b = builder();
    for i in 0..ROWS {
        b.add(i as u64, "x").unwrap();
    }
    let search = Search::new(vec![Part::new(b.finish().unwrap(), None)], Query::Term("x".into())).unwrap();
    let before = LIVE.get();
    PEAK.set(before);
    assert_eq!(search.count(&mut Ask).unwrap(), ROWS as u64);
    let peak = PEAK.get() - before;
    let bound = 48 * ROWS.div_ceil(64) + 8 * (1 << 16) + (64 << 10); // the search's own last
    eprintln!("a count that asks about {ROWS} rows: peak {peak} of {bound}");
    assert!(peak <= bound, "peak {peak} past {bound}");
}

/// What an aggregate allocates is within its budget, whatever it keeps.
mod aggregates {
    use super::*;
    use super::tapes::{MemTapes, BLOCK};
    use bitbm25::{diagnostic, AggOutput, Aggregated, AllVisible, CmpOp, Decimal, Diagnostic, Filter, Group, Pred, SortKey, Sum, Tapes, Weighting};
    use std::borrow::Cow;
    use std::io;

    /// Every row is visible. A row whose id is a multiple of three, and any block that holds one, must
    /// be asked about.
    pub struct Third;
    impl Visibility for Third {
        fn all_visible(&mut self, ids: std::ops::RangeInclusive<u64>) -> bool {
            ids.start().div_ceil(3) * 3 > *ids.end()
        }
        fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
            Ok(ids.len() as u64)
        }
        fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()> {
            out.clear();
            out.resize(ids.len(), true);
            Ok(())
        }
    }

    pub const INT: u16 = 0; // distinct in every row
    pub const FLOAT: u16 = 1;
    pub const ANY: u16 = 2; // numeric: scales 0 to 6, every 50th value 60 digits long
    pub const NAME: u16 = 3; // a keyword, distinct in every row
    pub const WORD: u16 = 4; // a keyword, each in 4 rows: a dictionary's
    pub const TAGS: u16 = 5; // up to 3 of the words
    pub const MONEY: u16 = 6; // numeric(12,2)
    pub const FEW: u16 = 7; // one of 5 ints

    fn kw(s: String) -> Value<'static> {
        Value::Keyword(Cow::Owned(s.into_bytes()))
    }

    /// `rows` rows, ids ascending from 0. Text: `x` in every row, `y` in some, once or more.
    pub fn table(rows: u64) -> Vec<Part> {
        let kinds = [(ColumnKind::Int, false), (ColumnKind::Float, false), (ColumnKind::NumericAny, false), (ColumnKind::Keyword, false), (ColumnKind::Keyword, false), (ColumnKind::Keyword, true), (ColumnKind::Numeric { scale: 2 }, false), (ColumnKind::Int, false)];
        let mut o = BuildOptions::default();
        o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], kinds.iter().map(|(k, m)| ColumnSpec::new(k.clone(), *m)).collect()));
        let mut b = Builder::new(o).unwrap();
        for i in 0..rows {
            let any = match i % 50 {
                7 => Value::numeric_from_text(&format!("{i}{}.25", "3".repeat(60)), None).unwrap(),
                _ => Value::Numeric(Decimal::Finite { digits: i as i128 * 31, scale: (i % 7) as i16 }),
            };
            let word = |k: u64| kw(format!("word {:07}", k * 7919 % rows.div_ceil(4)));
            let values = [
                Value::Int((i * 1_000_003) as i64),
                Value::Float((i as f64 - 1000.0) * 1.7f64.powi((i % 300) as i32 - 150)),
                any,
                kw(format!("a name of its own {:09}", i * 1_000_003 % 1_000_000_007)),
                word(i),
                Value::Multi(Cow::Owned((0..i % 4).map(|k| word(i * 3 + k)).collect())),
                Value::Numeric(Decimal::Finite { digits: i as i128 * 37 % 1_000_000, scale: 2 }),
                Value::Int((i % 5) as i64),
            ];
            b.add_row(i, &[Some(TextValue::One(&format!("x{}", " y".repeat((i % 11) as usize))))], &values).unwrap();
        }
        vec![Part::new(b.finish().unwrap(), None)]
    }

    pub fn matching() -> Pred {
        Pred::Leaf { field: 0, query: Query::Or(vec![Query::Term("x".into()), Query::Term("y".into())]), weight: Weighting::Bm25 }
    }

    fn few_below(v: i64, a: Agg) -> Agg {
        Agg::Filtered(Box::new(a), Pred::Filter(Filter::Cmp { col: FEW, op: CmpOp::Lt, value: Value::Int(v) }))
    }

    pub fn by(col: u16) -> SortKey {
        SortKey::Column { col, desc: true, nulls_first: false }
    }

    /// Every aggregate, over one group and over many: a name, what is asked, and its keys.
    pub fn cases() -> Vec<(&'static str, Vec<Agg>, Vec<GroupKey>)> {
        let (one, each) = (vec![], vec![GroupKey::Column(INT)]);
        let words = vec![GroupKey::Column(WORD)];
        let half = vec![0.5, 0.1];
        vec![
            ("counts by int", vec![Agg::Count(None), Agg::Count(Some(TAGS))], each.clone()),
            ("counts and sums of ints by int", vec![Agg::Count(None), Agg::Sum(INT)], each.clone()),
            ("extremes of ints by two ints", vec![Agg::Min(INT), Agg::Max(FEW), Agg::Count(Some(INT))], vec![GroupKey::Column(FEW), GroupKey::Column(INT)]),
            ("sums by int", vec![Agg::Sum(INT), Agg::Avg(FLOAT), Agg::Sum(MONEY)], each.clone()),
            ("extremes and counts by int", vec![Agg::Min(NAME), Agg::Max(WORD), Agg::Max(ANY), Agg::Min(MONEY), Agg::Count(Some(NAME))], each.clone()),
            ("extremes by few", vec![Agg::Min(NAME), Agg::Max(ANY), Agg::Sum(ANY)], vec![GroupKey::Column(FEW)]),
            ("numeric sum by int", vec![Agg::Sum(ANY)], each.clone()),
            ("extremes by name", vec![Agg::Min(NAME), Agg::Max(ANY), Agg::Max(INT)], vec![GroupKey::Column(NAME)]),
            ("count by word", vec![Agg::Count(None)], words.clone()),
            ("sums and extremes by word", vec![Agg::Sum(INT), Agg::Avg(MONEY), Agg::Sum(ANY), Agg::Min(NAME)], words.clone()),
            ("sums by name", vec![Agg::Count(None), Agg::Sum(FLOAT)], vec![GroupKey::Column(NAME)]),
            ("sum by few and word", vec![Agg::Sum(INT)], vec![GroupKey::Column(FEW), GroupKey::Column(WORD)]),
            ("count by two keys", vec![Agg::Count(None)], vec![GroupKey::Column(NAME), GroupKey::Column(WORD)]),
            ("moments by word", vec![Agg::Moments(INT), Agg::Moments(MONEY)], words.clone()),
            ("numeric moments by word", vec![Agg::Moments(ANY)], words.clone()),
            ("distinct ints", vec![Agg::CountDistinct(INT)], one.clone()),
            ("distinct names", vec![Agg::CountDistinct(NAME)], one.clone()),
            ("distinct words", vec![Agg::CountDistinct(WORD)], one.clone()),
            ("distinct ints by word", vec![Agg::CountDistinct(INT), Agg::CountDistinct(WORD)], words.clone()),
            ("distinct sums", vec![Agg::SumDistinct(INT), Agg::AvgDistinct(FLOAT)], one.clone()),
            ("distinct numeric sum", vec![Agg::SumDistinct(ANY)], one.clone()),
            ("facet of ints", vec![Agg::Facet(INT)], one.clone()),
            ("facet of names", vec![Agg::Facet(NAME)], one.clone()),
            ("facet of tags", vec![Agg::Facet(TAGS)], one.clone()),
            ("facet of tags by int", vec![Agg::Facet(TAGS)], vec![GroupKey::Column(FEW)]),
            ("percentile_cont", vec![Agg::Percentile { col: FLOAT, fractions: half.clone(), cont: true }], one.clone()),
            ("percentile_disc", vec![Agg::Percentile { col: NAME, fractions: half.clone(), cont: false }], one.clone()),
            ("percentiles by word", vec![Agg::Percentile { col: INT, fractions: half.clone(), cont: true }, Agg::Percentile { col: NAME, fractions: half, cont: false }], words.clone()),
            ("array of names", vec![Agg::Collect { col: NAME, order: vec![by(NAME)], limit: None }], one.clone()),
            ("arrays by word", vec![Agg::Collect { col: INT, order: vec![by(FLOAT), by(INT)], limit: None }], words.clone()),
            ("slices by word", vec![Agg::Collect { col: NAME, order: vec![], limit: Some(1) }], words.clone()),
            ("array by score", vec![Agg::Collect { col: INT, order: vec![SortKey::Score], limit: Some(10) }], one.clone()),
            ("filtered", vec![few_below(3, Agg::Count(None)), few_below(2, Agg::Sum(INT)), Agg::Count(None)], words),
        ]
    }

    /// The least budget `f` succeeds under, found by halving between none and `enough`.
    pub fn least(enough: usize, f: impl Fn(usize) -> bool) -> usize {
        let (mut no, mut yes) = (0, enough);
        assert!(f(yes), "{yes} bytes were enough");
        while yes - no > 1 {
            let mid = no + (yes - no) / 2;
            if f(mid) { yes = mid } else { no = mid }
        }
        yes
    }

    /// `f`'s result, and the most bytes this thread held during it beyond those it held before.
    pub fn peak_of<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = LIVE.get();
        PEAK.set(before);
        let out = f();
        (out, PEAK.get() - before)
    }

    /// At the least budget an aggregate fits, the bytes the allocator hands out are within it: beside
    /// it are the search's own, and one row's values. Sizes on both sides of a table's doubling.
    #[test]
    fn charges_cover_the_heap() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut over = Vec::new();
        for rows in [3584, 3585] {
            let search = Search::new(table(rows), matching()).unwrap();
            for third in [false, true] {
                let run = |aggs: &[Agg], keys: &[GroupKey], budget| -> io::Result<AggOutput> {
                    match third {
                        true => search.aggregate_by(aggs, keys, budget, &mut Third),
                        false => search.aggregate_by(aggs, keys, budget, &mut AllVisible),
                    }
                };
                for (name, aggs, keys) in cases() {
                    let (_, free) = peak_of(|| run(&aggs, &keys, usize::MAX).unwrap()); // (and the columns' caches filled)
                    let need = least(8 * free, |b| run(&aggs, &keys, b).is_ok());
                    // (codes are settled in a hash table's order: when its values' lengths differ, a run
                    // can take some bytes more than the last)
                    let (need, peak) = (need..).find_map(|b| { let (r, peak) = peak_of(|| run(&aggs, &keys, b)); r.ok().map(|_| (b, peak)) }).unwrap();
                    let beside = 6 << 10;
                    eprintln!("{name}, {rows} rows, asked about {third}: charged {need}, held {peak}");
                    if peak > need + beside {
                        over.push(format!("{name} ({rows} rows, asked {third}): held {peak}, charged {need}"));
                    }
                }
            }
        }
        assert!(over.is_empty(), "past the charge:\n{}", over.join("\n"));
    }

    /// Groups by keywords cost what their rows do: numbers by code are kept only for rows that pay for them,
    /// however large the dictionary is, and they give way where the groups need their room: the least budget is
    /// that of segments where no word has two rows, which have no such numbers, and an integer key's, and an
    /// eighth more.
    #[test]
    fn a_large_dictionary_costs_what_its_rows_do() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        const WORDS: u64 = 60_000; // 240 kB of numbers
        let part = |rows: std::ops::Range<u64>| {
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], vec![ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Int, false)]));
            let mut b = Builder::new(o).unwrap();
            for i in rows {
                let (text, word) = (if i % 1_000 == 0 { "x few" } else { "x" }, i * 7 % WORDS);
                b.add_row(i, &[Some(TextValue::One(text))], &[kw(format!("word {word:06}")), Value::Int(word as i64)]).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        };
        let (one, singly) = (vec![part(0..3 * WORDS)], (0..3).map(|p| part(p * WORDS..(p + 1) * WORDS)).collect::<Vec<_>>());
        for (term, groups) in [("few", 60), ("x", WORDS)] {
            let search = Search::new(one.clone(), Query::Term(term.into())).unwrap();
            let once = Search::new(singly.clone(), Query::Term(term.into())).unwrap();
            let run = |key: u16| search.aggregate_by(&[Agg::Count(None)], &[GroupKey::Column(key)], usize::MAX, &mut AllVisible).unwrap();
            let whole = run(0); // (and the columns' caches filled)
            assert_eq!((whole.groups.len() as u64, whole.groups[0].rows), (groups, 3));
            let peak = |key: u16| peak_of(|| drop(run(key))).1;
            // the groups are held, and their rows made as they are asked for
            let fits = |search: &Search, key: u16, budget: usize| {
                let mut tapes = MemTapes::apart(BLOCK, apart);
                search.aggregate_spilling(&[Agg::Count(None)], &[GroupKey::Column(key)], budget, &mut AllVisible, &mut tapes).unwrap();
                tapes.made() == 0
            };
            let [need, int, single] = [(&search, 0), (&search, 1), (&once, 0)].map(|(s, key)| least(64 << 20, |b| fits(s, key, b)));
            eprintln!("{term}: {need} bytes for {groups} groups, {int} by an integer, {} and {} held", peak(0), peak(1));
            assert!((need..need + (512 << 10)).step_by(4 << 10).all(|b| fits(&search, 0, b)), "{term}: a larger budget than {need} didn't do");
            assert!(need <= int + int / 8 && need <= single + 1_024, "{term}: {need} bytes, {int} by an integer, {single} with a row a word");
            // (a row's own keyword, 11 bytes, and at most 16 for each row met of the numbers)
            assert!(peak(0) <= peak(1) + (groups * 11 + 3 * groups * 16) as usize + 1_024, "{term}: {} held, {} by an integer", peak(0), peak(1));
        }
    }

    /// Long keywords that begin alike, in dictionaries whose entries are rebuilt as they are read: what a run
    /// holds of them beside its charge is one row's, however many are looked up.
    #[test]
    fn rebuilt_keywords_are_held_one_at_a_time() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        const WORDS: u64 = 20_000;
        const LONG: usize = 8_000; // (64 of them, a block, are more than the room that a table leaves after it grew)
        let mut o = BuildOptions::default();
        o.schema = Some(Schema::new(SchemaId::default(), vec![], vec![ColumnSpec::new(ColumnKind::Keyword, false)]));
        let mut b = Builder::new(o).unwrap();
        for i in 0..2 * WORDS {
            b.add_row(i, &[], &[kw(format!("{}{:06}", "k".repeat(LONG), i * 7 % WORDS))]).unwrap();
        }
        let search = Search::new(vec![Part::new(b.finish().unwrap(), None)], Pred::True).unwrap();
        let run = |budget: usize| {
            let (mut groups, mut tapes) = (0, MemTapes::apart(BLOCK, apart));
            spilling(&search, &[Agg::Count(None)], &[GroupKey::Column(0)], budget, false, &mut tapes, &mut |_| groups += 1).unwrap();
            assert_eq!(groups, WORDS);
            tapes.made() == 0
        };
        run(1 << 30); // (the column's caches filled)
        let need = least(64 << 20, run);
        let (_, peak) = peak_of(|| run(need));
        // (the row at hand: its keyword, one that it is compared with, and its group's output)
        let row = 3 * (LONG + 6) + std::mem::size_of::<Group>() + 1_024;
        eprintln!("held {peak}, charged {need}, a row of {row}");
        assert!(peak <= need + row + (4 << 10), "held {peak}, charged {need}, with a row of {row}");
    }

    /// A distinct sum shows its largest value's scale, each as its lowest id has it. Where those ids
    /// come last the sum grows at the end, thousands of digits in every group: that is charged too.
    #[test]
    fn a_distinct_sums_last_scale_is_charged() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        const GROUPS: u64 = 500;
        let part = |ids: std::ops::Range<u64>, zeros: usize| {
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), vec![], vec![ColumnSpec::new(ColumnKind::Int, false), ColumnSpec::new(ColumnKind::NumericAny, false)]));
            let mut b = Builder::new(o).unwrap();
            let one = Value::numeric_from_text(&format!("1.{}", "0".repeat(zeros)), None).unwrap();
            ids.for_each(|id| b.add_row(id, &[], &[Value::Int((id % GROUPS) as i64), one.clone()]).unwrap());
            Part::new(b.finish().unwrap(), None)
        };
        let search = Search::new(vec![part(GROUPS..2 * GROUPS, 1), part(0..GROUPS, 9_000)], Pred::True).unwrap();
        for agg in [Agg::SumDistinct(1), Agg::Filtered(Box::new(Agg::AvgDistinct(1)), Pred::True)] {
            let run = |budget| search.aggregate_by(&[agg.clone()], &[GroupKey::Column(0)], budget, &mut AllVisible);
            let (out, free) = peak_of(|| run(usize::MAX).unwrap());
            let Some(Sum::Exact(sum)) = &out.groups[7].states[0].sum else { panic!("no sum") };
            assert_eq!((sum.scale, sum.magnitude.len() > 3_000), (9_000, true));
            let need = least(8 * free, |b| run(b).is_ok());
            let (_, peak) = peak_of(|| run(need).unwrap());
            assert!(peak <= need + (8 << 10), "{agg:?}: held {peak}, charged {need}");
        }
    }

    /// The ranges and the values an ordered aggregate leaves for later hold none of its order keys,
    /// however long those are and however often it splits.
    #[test]
    fn what_waits_in_order_is_small() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        const ROWS: u64 = 3_000;
        let mut o = BuildOptions::default();
        o.schema = Some(Schema::new(SchemaId::default(), vec![], vec![ColumnSpec::new(ColumnKind::Int, false), ColumnSpec::new(ColumnKind::Keyword, false)]));
        let mut b = Builder::new(o).unwrap();
        for id in 0..ROWS {
            b.add_row(id, &[], &[Value::Int(id as i64), kw(format!("{:06}{}", id * 7_919 % ROWS, "k".repeat(9_000)))]).unwrap();
        }
        let search = Search::new(vec![Part::new(b.finish().unwrap(), None)], Pred::True).unwrap();
        let aggs = [Agg::Collect { col: 0, order: vec![SortKey::Column { col: 1, desc: false, nulls_first: false }], limit: None }];
        let mut want: Vec<u64> = (0..ROWS).collect();
        want.sort_by_key(|id| id * 7_919 % ROWS);
        let budget = 168 << 10;
        search.aggregate_by(&aggs, &[], usize::MAX, &mut AllVisible).unwrap(); // (the columns' caches filled)
        let mut tapes = MemTapes::apart(BLOCK, apart);
        let (_, peak) = peak_of(|| spilling(&search, &aggs, &[], budget, false, &mut tapes, &mut |g| apart(&mut || assert!(g.states[0].values.iter().zip(&want).all(|(v, id)| *v == Value::Int(*id as i64))))).unwrap());
        // (and the row of the table at hand: its order key read, then copied into its item)
        let row = ROWS as usize * std::mem::size_of::<Value>() + 2 * 9_006;
        eprintln!("held {peak} under {budget}, with a row of {row}, {} tapes", tapes.made());
        assert!(peak <= budget + row + (4 << 10), "held {peak} under {budget}, with a row of {row}");
    }

    /// The heap bytes of one output row.
    fn row_bytes(g: &Group) -> usize {
        fn value(v: &Value) -> usize {
            std::mem::size_of::<Value>() + match v { Value::Keyword(k) => k.len(), Value::WideNumeric(w) => w.len(), _ => 0 }
        }
        fn sum(s: &Option<Sum>) -> usize {
            if let Some(Sum::Exact(b)) = s { b.magnitude.len() } else { 0 }
        }
        let states = g.states.iter().map(|s| std::mem::size_of_val(s) + sum(&s.sum) + s.moments.as_ref().map_or(0, |m| sum(&Some(m.0.clone())) + sum(&Some(m.1.clone()))) + s.min.iter().chain(&s.max).chain(&s.percentiles).chain(&s.values).map(value).sum::<usize>() + s.buckets.iter().map(|b| 16 + value(&b.0)).sum::<usize>());
        g.key.iter().map(value).sum::<usize>() + states.sum::<usize>()
    }

    /// `aggregate_spilling` at `budget`: its groups' rows made and dropped one by one, `each` called
    /// with them. Whether they came whole.
    fn spilling(search: &Search, aggs: &[Agg], keys: &[GroupKey], budget: usize, third: bool, tapes: &mut dyn Tapes, each: &mut dyn FnMut(Group)) -> io::Result<bool> {
        let made = match third {
            true => search.aggregate_spilling(aggs, keys, budget, &mut Third, tapes)?,
            false => search.aggregate_spilling(aggs, keys, budget, &mut AllVisible, tapes)?,
        };
        match made {
            Aggregated::Whole(out) => {
                out.groups.into_iter().for_each(each);
                Ok(true)
            }
            Aggregated::Parts(mut parts) => {
                while let Some(g) = parts.next_group(tapes)? {
                    each(g);
                }
                Ok(false)
            }
        }
    }

    /// Past its budget an aggregate holds the budget, all that its tapes hold included, and one output row:
    /// three times that row's values at most, while a vector of them grows.
    #[test]
    fn spilled_heap_within_budget() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let search = Search::new(table(20_000), matching()).unwrap();
        let (mut over, mut spilled) = (Vec::new(), 0);
        for (name, aggs, keys) in cases() {
            for third in [false, true] {
                search.aggregate_by(&aggs, &keys, usize::MAX, &mut Third).unwrap(); // the columns' caches filled
                // (several near each other: a table's doublings leave a different rest of each)
                for budget in [168 << 10, 184 << 10, 208 << 10, 232 << 10, 256 << 10, 1 << 20] {
                    let mut tapes = MemTapes::apart(BLOCK, apart);
                    tapes.beside = 16 << 10;
                    let (mut row, mut groups) = (0, 0);
                    let (whole, peak) = peak_of(|| spilling(&search, &aggs, &keys, budget, third, &mut tapes, &mut |g| (row, groups) = (row_bytes(&g).max(row), groups + 1)).unwrap());
                    eprintln!("{name}, {budget} bytes, asked about {third}: whole {whole}, {} tapes, {groups} groups, held {peak}, {} past the budget, a row of {row}", tapes.made(), peak.saturating_sub(budget));
                    spilled += (tapes.made() > 0) as usize;
                    if peak > budget + 3 * row + (4 << 10) {
                        over.push(format!("{name} ({budget} bytes, asked {third}): held {peak}, with a row of {row}"));
                    }
                }
            }
        }
        assert!(spilled > 60, "{spilled} runs wrote");
        assert!(over.is_empty(), "past the budget:\n{}", over.join("\n"));
    }

    /// One group that passes the budget, its key the last of a large dictionary in every part, or its
    /// states many and over as many columns. What a pass keeps to read by is within the budget too,
    /// whatever of the group isn't: beside it are only the group's states of one size, which take no
    /// more than their output, and then that output in place of all the rest.
    #[test]
    fn one_groups_caches_stay_within_the_budget() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        fn part(columns: Vec<ColumnSpec>, rows: impl Iterator<Item = (u64, &'static str, Vec<Value<'static>>)>) -> Part {
            let mut o = BuildOptions::default();
            o.schema = Some(Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace())], columns));
            let mut b = Builder::new(o).unwrap();
            rows.for_each(|(id, text, values)| b.add_row(id, &[Some(TextValue::One(text))], &values).unwrap());
            Part::new(b.finish().unwrap(), None)
        }
        const WORDS: u64 = 60_000; // a cache by code has 16 bytes for each
        let (word, int) = (ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Int, false));
        let words = (0..3u64).map(|p| {
            part(vec![word.clone(), int.clone()], (0..2 * WORDS + 6_000).map(|i| {
                let id = p * 1_000_000 + i;
                let (text, word) = if i < 2 * WORDS { ("x", format!("word {:06}", i % WORDS)) } else { ("z", "zzz".to_string()) };
                (id, text, vec![kw(word), Value::Int(id as i64 * 7)])
            }))
        });
        let wide = part(vec![int.clone(); 1_000], (0..200).map(|i| (i, "z", (0..1_000).map(|c| Value::Int((i * c % 91) as i64)).collect())));
        let grow = vec![Agg::Count(None), Agg::Sum(1), Agg::Max(1), Agg::CountDistinct(1), Agg::Percentile { col: 1, fractions: vec![0.5], cont: true }];
        let (words, wide) = (words.collect::<Vec<_>>(), vec![wide]);
        let mut over = Vec::new();
        for (name, parts, aggs, keys, budget) in [
            ("the last word", &words, grow, vec![GroupKey::Column(0)], 256 << 10),
            ("the last word, 1,000 sums", &words, [vec![Agg::CountDistinct(1)], vec![Agg::Sum(1); 1_000]].concat(), vec![GroupKey::Column(0)], 128 << 10),
            ("the last word, 1,000 sums in words", &words, vec![Agg::Sum(1); 1_000], vec![GroupKey::Column(0)], 20 << 10),
            ("1,000 columns", &wide, (0..1_000).map(|c| Agg::Count(Some(c))).collect(), vec![], 128 << 10),
        ] {
            let search = Search::new(parts.clone(), Query::Term("z".into())).unwrap();
            let want = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap(); // (and the columns' caches filled)
            let mut tapes = MemTapes::apart(BLOCK, apart);
            let (mut row, mut got) = (0, Vec::new());
            let (whole, peak) = peak_of(|| spilling(&search, &aggs, &keys, budget, false, &mut tapes, &mut |g| {
                row = row_bytes(&g);
                apart(&mut || got.push(format!("{g:?}")));
            }).unwrap());
            eprintln!("{name}, {budget} bytes: {} tapes, held {peak}, a row of {row}", tapes.made());
            assert!(!whole && tapes.made() > 0, "{name}: it fitted");
            apart(&mut || assert_eq!(got, [format!("{:?}", want.groups[0])], "{name}"));
            apart(&mut || got = Vec::new());
            // (the call's list of aggregates is copied, and again for the pass over one group)
            let asked = 2 * std::mem::size_of_val(&aggs[..]);
            // (once something is written, a budget less than sixteen tapes' buffers is taken as that)
            if peak > budget.max(16 * BLOCK).max(row) + row + asked + (4 << 10) {
                over.push(format!("{name}: held {peak} under {budget}, with a row of {row}"));
            }
        }
        assert!(over.is_empty(), "past the budget:\n{}", over.join("\n"));
    }

    /// Groups that fit a budget their output passes: nothing is written, and the rows, made one at a
    /// time within the budget, are the same in the same order.
    #[test]
    fn output_is_charged() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let search = Search::new(table(3585), matching()).unwrap();
        let mut between = 0;
        for (name, aggs, keys) in cases() {
            let want: Vec<String> = search.aggregate_by(&aggs, &keys, usize::MAX, &mut AllVisible).unwrap().groups.iter().map(|g| format!("{g:?}")).collect();
            let whole = least(64 << 20, |b| search.aggregate_by(&aggs, &keys, b, &mut AllVisible).is_ok());
            let budget = whole - whole / 50;
            let mut tapes = MemTapes::apart(BLOCK, apart);
            let (mut same, mut got, mut row) = (true, 0, 0);
            let (all, peak) = peak_of(|| spilling(&search, &aggs, &keys, budget, false, &mut tapes, &mut |g| {
                apart(&mut || same &= want.get(got).is_some_and(|w| *w == format!("{g:?}")));
                (got, row) = (got + 1, row.max(row_bytes(&g)));
            }).unwrap());
            assert!(!all, "{name}: whole under {whole} bytes");
            if tapes.made() > 0 {
                continue; // its groups need as much as their output
            }
            between += 1;
            assert!(same && got == want.len(), "{name}: other rows, or in another order");
            assert!(peak <= budget + row + (6 << 10), "{name}: held {peak} under {budget}, with a row of {row}");
        }
        assert!(between >= 3, "{between} cases' output is what passed the budget");
    }

    /// Memory the allocator refuses is the budget's refusal, whichever allocation it is, and never the
    /// end of the process: in memory, on the way to the tapes, and back.
    #[test]
    fn refused_memory_is_an_error() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let search = Search::new(table(3585), matching()).unwrap();
        for (name, aggs, keys) in cases() {
            let sorted = |mut groups: Vec<String>| {
                groups.sort_unstable();
                groups
            };
            // (and the columns' caches filled)
            let want = sorted(search.aggregate_by(&aggs, &keys, usize::MAX, &mut Third).unwrap().groups.iter().map(|g| format!("{g:?}")).collect());
            for budget in [usize::MAX, 64 << 10] {
                let (mut refused, mut done) = (0, false);
                for n in 1.. {
                    REFUSE.set(n);
                    let mut got = Vec::new();
                    let r = match budget {
                        usize::MAX => search.aggregate_by(&aggs, &keys, budget, &mut Third).map(|_| ()),
                        _ => spilling(&search, &aggs, &keys, budget, true, &mut MemTapes::apart(512, apart), &mut |g| {
                            let left = REFUSE.replace(0); // (the test's own allocations are never refused)
                            got.push(format!("{g:?}"));
                            REFUSE.set(left);
                        })
                        .map(|_| ()),
                    };
                    let left = REFUSE.replace(0);
                    if budget != usize::MAX && r.is_ok() {
                        assert!(sorted(got) == want, "{name}, allocation {n}: another answer");
                    }
                    if left > 0 {
                        r.unwrap();
                        done = true;
                        break; // it allocates fewer times than that
                    }
                    match r {
                        Err(e) => assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "agg-memory-exceeded", .. })), "{name}, allocation {n}: {e:?}"),
                        Ok(()) => assert!(budget != usize::MAX, "{name}: allocation {n} was refused, and it didn't matter"),
                    }
                    refused += 1;
                }
                assert!(done);
                eprintln!("{name}, {budget} bytes: {refused} allocations refused");
            }
        }
    }
}

#[test]
fn clone_is_cheap() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut b = builder();
    for (i, d) in oracle::corpus(50000, 5, 20).iter().enumerate() {
        b.add(i as u64, d).unwrap();
    }
    let seg = b.finish().unwrap();
    let before = LIVE.get();
    let copies: Vec<_> = (0..100).map(|_| seg.clone()).collect();
    let grew = LIVE.get() - before;
    assert!(grew <= 100 * 8 + 64, "100 clones allocated {grew} bytes"); // the Vec of them, nothing per clone
    drop(copies);
}

/// The one test here whose work runs on other threads (4 merge workers), so it counts every
/// thread's bytes, and libtest's few hundred with them.
#[test]
fn merge_heap_within_budget() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let parts: Vec<Part> = (0..3)
        .map(|p| {
            let mut b = builder();
            for (i, d) in oracle::corpus(15000, 7 + p, 50).iter().enumerate() {
                b.add(p * 100_000 + i as u64, d).unwrap();
            }
            Part::new(b.finish().unwrap(), None)
        })
        .collect();
    let dir = std::env::temp_dir().join(format!("bitbm25-memory-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for threads in [1, 4] {
    let need = Merge::new(parts.clone()).unwrap().threads(threads).memory_needed();
    for budget in [need, need * 4] {
        let m = Merge::new(parts.clone()).unwrap().threads(threads).memory(budget).scratch(&dir);
        let mut out = std::io::sink();
        let base = all::LIVE.load(Relaxed);
        all::PEAK.store(base, Relaxed);
        m.write_to(&mut out).unwrap();
        let peak = all::PEAK.load(Relaxed) - base;
        eprintln!("{threads} threads: peak {peak}, budget {budget}, needed {need}");
        assert!(peak <= budget.max(need), "{threads} threads: peak {peak} over budget {budget} (needed {need})");
    }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A leaf's TINQL parses with a few allocations a word (its token, its text, its term): every scan
/// start parses its leaves, and every plan's estimate parses those its cache hasn't seen.
#[test]
fn tinql_leaf_parse_allocates_a_few_times_a_word() {
    use bitbm25::{PositionGaps, Query, TinqlOptions};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (a, o) = (Analyzer::whitespace(), TinqlOptions::default());
    for (text, words) in [("w1", 1), ("w25 w258 w26", 3), ("w232 OR w26737 OR w504 OR w52 OR w8191", 5)] {
        let parse = || Query::parse_tin_leaf(&a, PositionGaps::Collapse, text, &o).unwrap();
        drop(parse()); // (what is set up once, before counting)
        let before = ALLOCS.get();
        let q = parse();
        let n = ALLOCS.get() - before;
        drop(q);
        assert!(n <= 4 * words + 2, "{text:?}: {n} allocations for {words} words");
    }
}

/// F6: the heap a highlight holds at its peak, and after, per byte of the document, outside palloc
/// and `work_mem`: for English-like text, and for one-letter tokens (a token every two bytes, a
/// mark every few), which hold the most tokens and marks a byte. Each ceiling is the figure the
/// highlight reached (fixes-fr1, after the term-numbered rework), rounded up to the next whole
/// multiple, the slack this test always had. Before the rework English measured 24.4x at its
/// peak and 13.9x held, under ceilings of 25x and 14x, and one-letter tokens 68.0x and 40.0x.
#[test]
fn highlight_heap_per_document_byte() {
    use bitbm25::{Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut r = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        r
    };
    let words = ["apple", "banana", "the", "of", "running", "quickly", "house", "pie", "grower", "season", "and", "a"];
    let mut english = String::new();
    while english.len() < 1 << 20 {
        let r = next();
        let w = words[(r % words.len() as u64) as usize];
        if r % 7 == 0 { english.push_str(&format!("{w}{} ", r % 5000)) } else { english.push_str(w); english.push(' ') }
    }
    let mut short = String::new();
    while short.len() < 1 << 20 {
        short.push((b'a' + (next() % 5) as u8) as char);
        short.push(' ');
    }
    // (document, query, peak and held ceilings, per byte)
    let cases = [("english", &english, "apple OR \"the house\"", 14, 6), ("one-letter", &short, "a OR \"b c\"", 41, 25)];
    for (name, doc, query, peak_x, held_x) in cases {
        for form in ["standard", "standard stem=english", "whitespace"] {
            let a: Analyzer = form.parse().unwrap();
            let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, query, &Default::default()).unwrap().0;
            let hl = Highlighter::new(&[q]).unwrap();
            let before = LIVE.get();
            PEAK.set(before);
            let h = hl.highlights(&a, PositionGaps::Collapse, TextValue::One(doc)).unwrap();
            let (peak, held) = (PEAK.get() - before, LIVE.get() - before);
            eprintln!("{name} {form}: {} bytes, {} tokens, {} marks: peak {peak} ({:.1}x), held {held} ({:.1}x)", doc.len(), h.tokens.len(), h.marks.len(), peak as f64 / doc.len() as f64, held as f64 / doc.len() as f64);
            assert!(peak <= peak_x * doc.len() && held <= held_x * doc.len(), "{name} {form}: peak {peak} ({:.1}x), held {held} ({:.1}x) for {} bytes", peak as f64 / doc.len() as f64, held as f64 / doc.len() as f64, doc.len());
            // the marks alone, without the tokens no fragment is cut from (highlight,
            // highlight_ansi, highlight_info): the same marks, in no more heap
            let before = LIVE.get();
            PEAK.set(before);
            let m = hl.marks(&a, PositionGaps::Collapse, TextValue::One(doc)).unwrap();
            let (mpeak, mheld) = (PEAK.get() - before, LIVE.get() - before);
            eprintln!("{name} {form}, marks alone: peak {mpeak} ({:.1}x), held {mheld} ({:.1}x)", mpeak as f64 / doc.len() as f64, mheld as f64 / doc.len() as f64);
            // without their terms, which only a snippet scores (fixes-fr2 F2)
            let plain = |ms: &[bitbm25::Mark]| ms.iter().map(|m| (m.element, m.range.clone(), m.parts.clone())).collect::<Vec<_>>();
            assert!(m.tokens.is_empty() && m.marks.iter().all(|m| m.terms.is_empty()) && plain(&m.marks) == plain(&h.marks) && m.parts == h.parts, "{name} {form}: the marks alone differ");
            assert!(mpeak <= peak && mheld <= held, "{name} {form}: the marks alone took peak {mpeak}, held {mheld}");
        }
    }
}

/// Finding 2 (fixes-fr2): a highlight's heap stays within its bound (`Highlighter::bound`, plus
/// what it charged past it as it ran: `Highlights::heap`) on inputs built to reach it: one-letter
/// tokens marked by several parts, patterns, a phrase with a pinned gap, a proximity whose
/// intervals overlap, grams stacked at each character, one huge word, words split at the
/// smallest `maxtoken` (stemmed too), distinct terms throughout, folded and stemmed terms, and an
/// array of many elements; with each mark's terms and tokens (a snippet's) and without (marks).
/// A budget under the bound holds the highlight to it as the value is read (fixes-fr3 I1): it
/// gives the same marks within the budget, or is refused having used at most the budget and
/// holding nothing; one-letter tokens, as many as the worst case has, are refused. A budget no
/// value fits is refused before anything is allocated, and one that leaves too little for the
/// proximity's marks is refused as they come, within it.
#[test]
fn highlight_heap_within_its_bound() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut r = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        r
    };
    let one_letter = "a ".repeat(1 << 18);
    let letters: String = (0..1 << 18).map(|i| ["a ", "b ", "c "][i % 3]).collect();
    let distinct: String = (0..1 << 16).map(|i| format!("w{i} ")).collect();
    let mut words = String::new();
    while words.len() < 1 << 19 {
        let n = 1 + next() % 12;
        words.extend((0..n).map(|_| (b'a' + (next() % 6) as u8) as char));
        words.push(' ');
    }
    let mut mixed = String::new();
    let vocab = ["Running", "HOUSES", "İstanbul", "ﬁsh", "Straße", "pie", "naïve", "ΣΊΣΥΦΟΣ", "apple"];
    while mixed.len() < 1 << 19 {
        mixed.push_str(vocab[(next() % vocab.len() as u64) as usize]);
        mixed.push(' ');
    }
    let huge = "x".repeat(1 << 20);
    let elements: Vec<String> = (0..1 << 15).map(|i| format!("e{} a", i % 7)).collect();
    let elements: Vec<&str> = elements.iter().map(String::as_str).collect();
    let cases: Vec<(&str, &str, TextValue, &str)> = vec![
        ("one letter, several parts", "whitespace", TextValue::One(&one_letter), "a OR a* OR a~1 OR \"a a\""),
        ("pinned gap", "whitespace", TextValue::One(&letters), "\"a _ c\""),
        ("proximity", "whitespace", TextValue::One(&letters), "a NEAR/20 c"),
        ("grams", "ngram ngram=1,3", TextValue::One(&words), "\"abc\" OR ab OR f"),
        ("edge grams", "edge_ngram ngram=2,4", TextValue::One(&words), "abc OR \"ab cd\""),
        ("huge word", "whitespace maxtoken=none", TextValue::One(&huge), "x* OR xx~1"),
        ("split words", "standard maxtoken=4", TextValue::One(&words), "ab OR cd OR \"ef ab\""),
        ("split stemmed words", "standard stem=greek maxtoken=4", TextValue::One(&mixed), "σισυφ* OR \"pie apple\""),
        ("distinct terms", "whitespace", TextValue::One(&distinct), "w1* OR w12345 OR \"w1 w2\""),
        ("folded and stemmed", "standard stem=english", TextValue::One(&mixed), "running OR \"house pie\" OR istanbul*"),
        ("array", "whitespace", TextValue::Many(&elements), "a OR \"e1 a\" OR e*"),
    ];
    let mut wrong = Vec::new();
    for (name, form, value, query) in cases {
        let a: Analyzer = form.parse().unwrap();
        let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, query, &Default::default()).unwrap().0;
        let hl = Highlighter::new(&[q]).unwrap();
        let bytes: usize = match value {
            TextValue::One(t) => t.len(),
            TextValue::Many(ts) => ts.iter().map(|t| t.len()).sum(),
        };
        for with_tokens in [true, false] {
            let bound = hl.bound(&a, &value, with_tokens, &Downstream::default());
            let before = LIVE.get();
            PEAK.set(before);
            let h = hl.highlights_within(&a, PositionGaps::Collapse, value, with_tokens, &Budget::NONE).unwrap();
            let peak = (PEAK.get() - before) as u64;
            eprintln!("{name} ({form}, tokens {with_tokens}): {bytes} bytes, {} tokens, {} marks: peak {peak} ({:.1}/byte), bound {bound} ({:.1}/byte, {:.1}x the peak), charged {}", h.tokens.len(), h.marks.len(), peak as f64 / bytes as f64, bound as f64 / bytes as f64, bound as f64 / peak as f64, h.heap - bound);
            if peak > h.heap {
                wrong.push(format!("{name} ({form}, tokens {with_tokens}): peak {peak} past its heap {} (bound {bound})", h.heap));
            }
            if h.marks.is_empty() {
                wrong.push(format!("{name} ({form}): marked nothing, so measured nothing"));
            }
            // a budget under the bound, a byte and an eighth: held to it as the value is read
            for budget in [bound - 1, bound / 8] {
                let before = LIVE.get();
                PEAK.set(before);
                let r = hl.highlights_within(&a, PositionGaps::Collapse, value, with_tokens, &Budget { bytes: budget, then: Downstream::default() });
                // held after: the analyzer's lent buffers (a thread's few terms' worth) may come back smaller
                let (peak, live) = ((PEAK.get() - before) as u64, LIVE.get() as i64 - before as i64);
                let what = format!("{name} ({form}, tokens {with_tokens}) within {budget} of its bound {bound}");
                match r {
                    Ok(held) => {
                        eprintln!("{what}: admitted, peak {peak}, heap {}", held.heap);
                        if peak > held.heap || held.heap > budget || held.marks != h.marks || held.tokens != h.tokens {
                            wrong.push(format!("{what}: peak {peak}, heap {}, marks equal: {}", held.heap, held.marks == h.marks));
                        }
                        if name == "one letter, several parts" {
                            wrong.push(format!("{what}: admitted as many tokens as its worst case has"));
                        }
                    }
                    Err(e) => {
                        eprintln!("{what}: refused, peak {peak}");
                        if e.kind() != std::io::ErrorKind::QuotaExceeded || peak > budget || live > 0 {
                            wrong.push(format!("{what}: {:?} after a peak of {peak}, {live} bytes held", e.kind()));
                        }
                    }
                }
            }
            drop(h);
            // a budget no value fits: refused before anything is allocated
            let before = LIVE.get();
            PEAK.set(before);
            let e = hl.highlights_within(&a, PositionGaps::Collapse, value, with_tokens, &Budget { bytes: 1, then: Downstream::default() }).unwrap_err();
            let peak = PEAK.get() - before;
            if e.kind() != std::io::ErrorKind::QuotaExceeded || peak != 0 {
                wrong.push(format!("{name} ({form}, tokens {with_tokens}): within a byte, {:?} after a peak of {peak}", e.kind()));
            }
        }
    }
    // the proximity's marks overlap, each holding its tokens: a budget leaving a few marks' room
    // past the bound refuses them as they come, within it
    let a = Analyzer::whitespace();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "a NEAR/20 c", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let value = TextValue::One(&letters);
    let bound = hl.bound(&a, &value, true, &Downstream::default());
    let budget = Budget { bytes: bound + 4096, then: Downstream::default() };
    let before = LIVE.get();
    PEAK.set(before);
    let e = hl.highlights_within(&a, PositionGaps::Collapse, value, true, &budget).unwrap_err();
    let peak = (PEAK.get() - before) as u64;
    if e.kind() != std::io::ErrorKind::QuotaExceeded || peak > budget.bytes || LIVE.get() != before {
        wrong.push(format!("proximity past its budget: {:?}, peak {peak} of {}, {} bytes left held", e.kind(), budget.bytes, LIVE.get() - before));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C1: a word is folded, stop-tested and stemmed whole before the long-token policy cuts
/// it, and unicode-normalization holds a run of combining marks (8 bytes a mark) until a starter
/// ends it: `literal maxtoken=4` stores at most 4 bytes, but a value of marks held their whole run.
/// Within its bound and within 64 KiB, a highlight of such a value peaks within what it admits,
/// or is refused within the budget: marks alone (U+0344, two marks of class 230 each), a long run
/// after a starter, and each normalizing filter (accent fold, stopwords, stemmer).
#[test]
fn folding_a_word_holds_no_run_of_marks() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let marks = "\u{344}".repeat(10_000);
    let after = format!("a{}", "\u{301}".repeat(10_000));
    let cases: [(&str, &str); 5] = [
        ("literal maxtoken=4 long=discard", &marks),
        ("literal maxtoken=4 long=discard", &after),
        ("literal maxtoken=4 long=truncate accents=fold case=preserve", &after),
        ("literal maxtoken=4 long=discard accents=preserve stop=english", &after),
        ("literal maxtoken=4 long=discard accents=preserve stem=english", &after),
    ];
    let mut wrong = Vec::new();
    for (form, text) in cases {
        let a: Analyzer = form.parse().unwrap();
        let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "x", &Default::default()).unwrap().0;
        let hl = Highlighter::new(&[q]).unwrap();
        let value = TextValue::One(text);
        let bound = hl.bound(&a, &value, false, &Downstream::default());
        for budget in [bound, 64 << 10] {
            let before = LIVE.get();
            PEAK.set(before);
            let r = hl.highlights_within(&a, PositionGaps::Collapse, value, false, &Budget { bytes: budget, then: Downstream::default() });
            let peak = (PEAK.get() - before) as u64;
            let what = format!("{form}, {} bytes within {budget} (bound {bound})", text.len());
            match r {
                Ok(h) => {
                    eprintln!("{what}: admitted, peak {peak}, heap {}", h.heap);
                    if peak > h.heap || h.heap > budget {
                        wrong.push(format!("{what}: admitted, peak {peak} past its heap {}", h.heap));
                    }
                }
                Err(e) => {
                    eprintln!("{what}: refused, peak {peak}");
                    if e.kind() != std::io::ErrorKind::QuotaExceeded || peak > budget {
                        wrong.push(format!("{what}: {:?} after a peak of {peak}", e.kind()));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 (the re-check's slot table): once a short value displaced another's remembered
/// bound, a field highlighter built a table of a remembered bound for each short length, 1,024 of
/// them (112 KiB), infallibly and outside every budget. Two one-element values whose lengths share
/// a slot (1 and 65 bytes), highlighted within 64 KiB, each peak within it.
#[test]
fn field_highlighter_slots_within_budget() {
    use bitbm25::{Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Analyzer::whitespace();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "a", &Default::default()).unwrap().0;
    let fh = FieldHighlighter::new(Highlighter::new(&[q]).unwrap(), a, PositionGaps::Collapse);
    let budget = Budget { bytes: 64 << 10, then: Downstream::default() };
    let long = format!("a{}", " b".repeat(32));
    let mut wrong = Vec::new();
    for value in ["a", long.as_str(), "a", long.as_str()] {
        let before = LIVE.get();
        PEAK.set(before);
        let h = fh.highlights_within(TextValue::One(value), true, &budget);
        let peak = (PEAK.get() - before) as u64;
        match h {
            Ok(h) if peak <= budget.bytes && h.marks.len() == 1 => {}
            h => wrong.push(format!("{} bytes: peak {peak} of {}, {:?}", value.len(), budget.bytes, h.map(|h| h.marks.len()))),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr7 and fixes-fr8 item 2 (the re-checks' short slots): a field highlighter's table of
/// short values' slots, `SLOTS` bytes, is the call site's, outside every call's limit, so the call
/// that builds it answers as a fresh site does, its heap included, and no later charge of a call
/// is refused for it. Within 128 KiB, a phrase query `"a b"` whose caller writes a 30,000-byte
/// closing tag for each mark, and one whose caller writes none, over a 67-byte value that matches
/// nothing and `a b`, whose lengths share a slot, twice: every call gives what a highlighter of
/// its own gives, and peaks within the heap it reports, but for the one call that builds the
/// table, by at most its bytes.
#[test]
fn field_highlighter_slots_outside_every_call() {
    use bitbm25::{Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, Query, TextValue};
    const SLOTS: u64 = 114_688; // the size the error page gives
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Analyzer::whitespace();
    let nonmatch = format!("c{}", " c".repeat(33));
    assert_eq!((nonmatch.len() + 7) % 64, (3 + 7) % 64, "the two values share a slot");
    let mut wrong = Vec::new();
    for per_mark in [3 * 30_000, 0] {
        let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "\"a b\"", &Default::default()).unwrap().0;
        let site = || FieldHighlighter::new(Highlighter::new(std::slice::from_ref(&q)).unwrap(), a.clone(), PositionGaps::Collapse);
        let (fh, budget) = (site(), Budget { bytes: 128 << 10, then: Downstream { per_mark, ..Downstream::default() } });
        let mut built = 0;
        for value in [nonmatch.as_str(), "a b", nonmatch.as_str(), "a b"] {
            let fresh = site().highlights_within(TextValue::One(value), false, &budget).unwrap();
            let before = LIVE.get();
            PEAK.set(before);
            let h = fh.highlights_within(TextValue::One(value), false, &budget);
            let peak = (PEAK.get() - before) as u64;
            let what = format!("per mark {per_mark}, {} bytes", value.len());
            match h {
                Ok(h) if h == fresh && peak <= h.heap + SLOTS => {
                    eprintln!("{what}: peak {peak}, heap {}", h.heap);
                    built += u32::from(peak > h.heap);
                }
                Ok(h) => wrong.push(format!("{what}: peak {peak}, heap {} against {} at a site of its own", h.heap, fresh.heap)),
                Err(e) => wrong.push(format!("{what}: {:?} after a peak of {peak}", e.kind())),
            }
        }
        if built > 1 {
            wrong.push(format!("per mark {per_mark}: {built} calls peaked past their heap"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 phase 2 (the slot table, found by pg's `array_preparation_within_its_limit`): a
/// refusal's DETAIL asks the field highlighter for the value's bound with no budget, and that
/// went through the remembered bounds: a short value displacing its own budgeted entry built the
/// 1,024 short slots (112 KiB), the budget it checks them against being none. A short value
/// refused within 64 KiB, then its bound for the DETAIL: together they peak within the 64 KiB.
#[test]
fn field_highlighter_refusal_bound_within_budget() {
    use bitbm25::{Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Analyzer::whitespace();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "a", &Default::default()).unwrap().0;
    let fh = FieldHighlighter::new(Highlighter::new(&[q]).unwrap(), a, PositionGaps::Collapse);
    // what the caller builds passes the budget by itself: refused before the value is read
    let then = Downstream { fixed: 1 << 20, ..Downstream::default() };
    let budget = Budget { bytes: 64 << 10, then };
    let value = TextValue::One("a b");
    let before = LIVE.get();
    PEAK.set(before);
    let refused = fh.highlights_within(value, false, &budget).map(|_| ()).map_err(|e| e.kind());
    let bound = fh.bound(&value, false, &then);
    let peak = (PEAK.get() - before) as u64;
    assert!(refused == Err(std::io::ErrorKind::QuotaExceeded) && bound > budget.bytes && peak <= budget.bytes, "{refused:?}, bound {bound}, peak {peak} of {}", budget.bytes);
}

/// fixes-fr4 (the round 3 review's Minor 3): a value held to its budget is refused at the token
/// past its most within the budget, a new term as well as a repeated one. 7,168 distinct terms
/// fill a term table of 8,192 slots (7/8 of them), held to exactly their count by the least budget
/// a byte under the one that admits a token more. Refused at that token, a value whose last token
/// is a new term numbers it first, moving the table to twice its slots; one whose last token
/// repeats a term stores nothing. This guards the real heap at a refusal. It passes with the bound
/// as it was before fixes-fr4 too, whose later phases already leave room for the doubled table
/// here. The unit test `heap_bound::tests::held_bound_covers_the_token_past_its_most` pins the
/// bound's charge for the token past a held most (a most of k tokens bounded as k + 1).
#[test]
fn highlight_token_past_its_most_within_budget() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Analyzer::whitespace();
    // a query that marks nothing: past placement the highlight charges nothing
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "zz", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let n = 7168;
    let held: String = (0..n).map(|i| format!("w{i:05} ")).collect();
    let (new, repeat) = (format!("{held}w{n:05}"), format!("{held}w{:05}", 0));
    let within = |text: &str, bytes: u64| hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(text), false, &Budget { bytes, then: Downstream::default() });
    // the least budget that admits all n + 1 tokens; a byte under it holds the value to n
    let (mut lo, mut hi) = (0, hl.bound(&a, &TextValue::One(&new), false, &Downstream::default()));
    assert!(within(&new, hi).is_ok(), "admitted within its bound");
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if within(&new, mid).is_ok() {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    assert!(within(&repeat, hi).is_ok(), "the repeat admitted where the new term is");
    let peak = |text: &str| {
        let before = LIVE.get();
        PEAK.set(before);
        let e = within(text, lo).expect_err("held to n tokens, refused at the next");
        assert_eq!(e.kind(), std::io::ErrorKind::QuotaExceeded, "{e}");
        (PEAK.get() - before) as u64
    };
    let (new_peak, repeat_peak) = (peak(&new), peak(&repeat));
    assert!(new_peak <= lo && repeat_peak <= lo, "refused at token {} within a budget of {lo}: a new term peaked at {new_peak} bytes, a repeated one at {repeat_peak}", n + 1);
}

/// fixes-fr4 (the round 3 review's test gap): a snippet copies its marks' terms before charging
/// them only where all of them fit what the budget leaves (4bad9a6); where they don't, each is
/// charged before it is copied, so a snippet refused part way through the copies holds at most
/// its budget. A phrase of 100 words of 2,000 bytes, over a value of 300 such words, marks each
/// start with 100 tokens, so the copies are tens of times the value, and half of them is more than
/// the bound's room past the heap the snippet uses. Held to a budget that leaves room for half of
/// their charge, the snippet is refused within it (copied all at once, it peaks past it).
#[test]
fn snippet_refused_while_copying_terms_within_budget() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a: Analyzer = "whitespace maxtoken=2692".parse().unwrap();
    let word = format!("x{}", "y".repeat(1999));
    let text = format!("{word} ").repeat(300);
    let phrase = format!("\"{}\"", vec![word.as_str(); 100].join(" "));
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, &phrase, &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let value = TextValue::One(&text);
    let within = |bytes: u64| hl.highlights_within(&a, PositionGaps::Collapse, value, true, &Budget { bytes, then: Downstream::default() });
    // a byte under the worst case's bound: held to the bound of what it placed, and admitted
    let held = within(hl.bound(&a, &value, true, &Downstream::default()) - 1).expect("admitted");
    let copies: u64 = held.marks.iter().flat_map(|m| &m.terms).map(|t| (std::mem::size_of::<String>() + t.len()) as u64).sum();
    assert!(copies > 40 * text.len() as u64, "the copies, {copies} bytes, are many times the value's {}", text.len());
    let budget = held.heap - copies / 2;
    let before = LIVE.get();
    PEAK.set(before);
    let e = within(budget).expect_err("no room for half the copies");
    let peak = (PEAK.get() - before) as u64;
    assert_eq!(e.kind(), std::io::ErrorKind::QuotaExceeded, "{e}");
    assert!(peak <= budget, "refused copying the terms past a budget of {budget} after a peak of {peak} (copies {copies}, heap admitted {})", held.heap);
}

/// fixes-fr2 F2 (the security review of 77ae644): TINQL takes any u32 fuzzy distance. A far
/// fuzzy term's bound neither panics nor wraps: it is at least the same term's at distance 2,
/// a budget under that holds it to that budget as the value is read (fixes-fr3 I1: admitted
/// within it, or refused having used at most it), and the real peak of the highlight stays
/// within its heap.
#[test]
fn highlight_bound_of_far_fuzzy_terms() {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let text: String = (0..1 << 17).map(|i| ["word ", "ward ", "wordy "][i % 3]).collect();
    let a = Analyzer::whitespace();
    let value = TextValue::One(&text);
    let of = |query: &str| {
        catch_unwind(AssertUnwindSafe(|| {
            let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, query, &Default::default()).unwrap().0;
            let hl = Highlighter::new(&[q]).unwrap();
            let bound = hl.bound(&a, &value, true, &Downstream::default());
            (hl, bound)
        }))
    };
    let near = of("word~2").expect("word~2's bound").1;
    let mut wrong = Vec::new();
    for query in ["word~4000000000", "word~4294967295"] {
        let Ok((hl, bound)) = of(query) else {
            wrong.push(format!("{query}: building it or its bound panicked"));
            continue;
        };
        if bound < near {
            wrong.push(format!("{query}: bound {bound} below word~2's {near}"));
        }
        let small = Budget { bytes: near - 1, then: Downstream::default() };
        let before = LIVE.get();
        PEAK.set(before);
        let r = catch_unwind(AssertUnwindSafe(|| hl.highlights_within(&a, PositionGaps::Collapse, value, true, &small)));
        let peak = PEAK.get() - before;
        // held to a budget under word~2's bound as the value is read (fixes-fr3 I1): within it
        match r {
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::QuotaExceeded && peak as u64 <= small.bytes => {}
            Ok(Err(e)) => wrong.push(format!("{query}: a budget of {} bytes gave {:?} after a peak of {peak}", small.bytes, e.kind())),
            Ok(Ok(h)) if peak as u64 <= h.heap && h.heap <= small.bytes && !h.marks.is_empty() => {}
            Ok(Ok(h)) => wrong.push(format!("{query}: a budget of {} bytes admitted it past it: {} marks, heap {}, peak {peak}", small.bytes, h.marks.len(), h.heap)),
            Err(_) => wrong.push(format!("{query}: highlighting within {} bytes panicked", small.bytes)),
        }
        let before = LIVE.get();
        PEAK.set(before);
        match catch_unwind(AssertUnwindSafe(|| hl.highlights_within(&a, PositionGaps::Collapse, value, true, &Budget::NONE))) {
            Ok(Ok(h)) => {
                let peak = (PEAK.get() - before) as u64;
                eprintln!("{query}: {} marks, peak {peak}, heap {} (bound {bound}; word~2's {near})", h.marks.len(), h.heap);
                if peak > h.heap || h.marks.is_empty() {
                    wrong.push(format!("{query}: peak {peak} past its heap {}, {} marks", h.heap, h.marks.len()));
                }
            }
            Ok(Err(e)) => wrong.push(format!("{query}: unbudgeted, {e}")),
            Err(_) => wrong.push(format!("{query}: highlighting it unbudgeted panicked")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr2 F2 (the review of 77ae644): a fuzzy term's kept edit rows stay within
/// `MAX_EDIT_CELLS` (4 Mi cells, 16 MiB) for every row, not only the last: a 256-letter literal at
/// distance 99,744 against a term of 100,000 letters, whose last row is one cell wide and whose
/// others are 257, tests the term alone in three rows.
#[test]
fn fuzzy_rows_within_their_cap() {
    use bitbm25::{Budget, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a: Analyzer = "whitespace maxtoken=none".parse().unwrap();
    let text = "x".repeat(100_000);
    let query = format!("{}~99744", "a".repeat(256));
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, &query, &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let before = LIVE.get();
    PEAK.set(before);
    let h = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(&text), false, &Budget::NONE).unwrap();
    let peak = PEAK.get() - before;
    assert!(peak < 32 << 20, "highlighting one 100,000-letter term with a fuzzy literal peaked at {peak} bytes ({} marks)", h.marks.len());
}

/// fixes-fr9: a query's regular expression within what its call counts. 500 capture groups or 50
/// letters between word boundaries, over one word of 50 Thai letters: the lazy DFA stops at a byte
/// past ASCII beside a Unicode word boundary, and the engine that goes on kept a slot of every
/// group for every state: 282 MB, where the call counted 25. With it, expressions built to grow
/// each part: a DFA of exponentially many states over 3,000 terms, whose cache fills and is cleared;
/// a Unicode class; a long alternation; word boundaries over words past ASCII. Each call marks what
/// it should and peaks within the heap it reports, unbudgeted and within 64 MiB.
#[test]
fn a_querys_regular_expression_within_its_bound() {
    use bitbm25::{Budget, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let ab = |i: usize| (0..24).map(|k| if (i.wrapping_mul(2_654_435_761) >> k) & 1 == 1 { 'a' } else { 'b' }).collect::<String>();
    let many: String = (0..3000).map(|i| ab(i) + " ").collect();
    let words: String = (0..3000).map(|i| format!("w{i}é ")).collect();
    let alternation = (0..500).map(|i| format!("w{}é?", i * 7)).collect::<Vec<_>>().join("|");
    let cases = [
        ("500 groups", format!(r"{}|\b\w{{50}}\b", "(a)".repeat(500)), "ก".repeat(50)),
        ("many states", "[ab]*a[ab]{14}".to_string(), many),
        ("a Unicode class", r"\w+".to_string(), words.clone()),
        ("a long alternation", alternation, words.clone()),
        ("word boundaries", r"\b\w+\b".to_string(), words),
    ];
    let a = Analyzer::whitespace();
    let mut wrong = Vec::new();
    for (what, pattern, text) in &cases {
        let hl = Highlighter::new(&[Query::Regex(pattern.clone())]).unwrap();
        for bytes in [u64::MAX, 64 << 20] {
            let before = LIVE.get();
            PEAK.set(before);
            let h = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One(text), false, &Budget { bytes, ..Budget::NONE });
            let peak = (PEAK.get() - before) as u64;
            eprintln!("{what} within {bytes}: peak {peak}, {:?}", h.as_ref().map(|h| (h.heap, h.marks.len())));
            match h {
                Ok(h) if peak <= h.heap && h.heap <= bytes && !h.marks.is_empty() => {}
                h => wrong.push(format!("{what} within {bytes}: peak {peak}, {:?}", h.map(|h| (h.heap, h.marks.len())))),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr9: each part of a regular expression's search state within what the bound counts for it
/// alone, whatever slack the rest of a call has: over few terms, where the states a term adds are
/// the most there are; over thousands, where the lazy DFA's cache fills and is cleared, with small
/// states and with large ones; where the DFA stops (a Unicode word boundary beside a byte past
/// ASCII) and the one-pass DFA or the PikeVM goes on; and for programs whose unions push most.
#[test]
fn a_regular_expressions_search_state_within_its_count() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let word = |i: usize, letters: [char; 4], n: usize| (0..n).map(|k| letters[(i.wrapping_mul(2_654_435_761) >> (k % 28)) & 3]).collect::<String>();
    let few: Vec<String> = ["foobar", "abab", "é", "ก", "word_9"].map(String::from).to_vec();
    let ascii: Vec<String> = (0..4000).map(|i| word(i, ['a', 'b', 'a', 'b'], 26)).collect();
    let past: Vec<String> = (0..4000).map(|i| word(i, ['a', 'é', 'ก', 'b'], 5 + i % 40)).collect();
    let alternation = (0..400).map(|i| format!("a{i}|b{}é", i * 3)).collect::<Vec<_>>().join("|");
    let patterns = [
        r"\w+", "foo.*bar", "[a-z]{3,8}", alternation.as_str(), "[ab]*a[ab]{14}", r"(?:\w{0,9}a){8}\w*", r"\b\w+\b", r"\b(?:\w+b|a.*)\b", r"\b(?:é|ก|a|b)+\b", r"(?:(?:|a|b|é|ก){6})*", r"\p{L}{40}|.{0,30}a",
    ];
    let mut wrong = Vec::new();
    for pattern in patterns {
        for (what, terms) in [("few", &few), ("ASCII", &ascii), ("past ASCII", &past)] {
            let (count, test) = oracle::regex_state(pattern, terms);
            let before = LIVE.get();
            PEAK.set(before);
            let matched = test();
            let peak = (PEAK.get() - before) as u64;
            eprintln!("{pattern:.30} over {what}: {matched} match, peak {peak} of {count} counted ({:.3})", peak as f64 / count as f64);
            if peak > count {
                wrong.push(format!("{pattern:.30} over {what}: peak {peak} past the {count} counted"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr9: what a regular expression is counted at follows the expression and the terms it
/// tests. Counted as 24 MiB whatever it was, a simple one over a few words was refused under any
/// smaller limit. `foo.*bar`, `\w+`, `[a-z]{3,8}` and an alternation of 40 words over 20 bytes are
/// served within 1 MiB, and peak within what they count.
#[test]
fn ordinary_regular_expressions_fit_a_small_limit() {
    use bitbm25::{Budget, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Analyzer::whitespace();
    let words = (0..40).map(|i| format!("foo{i}bar")).collect::<Vec<_>>().join("|");
    let mut wrong = Vec::new();
    for pattern in ["foo.*bar", r"\w+", "[a-z]{3,8}", words.as_str()] {
        let hl = Highlighter::new(&[Query::Regex(pattern.into())]).unwrap();
        let budget = Budget { bytes: 1 << 20, ..Budget::NONE };
        let before = LIVE.get();
        PEAK.set(before);
        let h = hl.highlights_within(&a, PositionGaps::Collapse, TextValue::One("foobar foo7bar small"), false, &budget);
        let peak = (PEAK.get() - before) as u64;
        eprintln!("{pattern:.20}: peak {peak}, {:?}", h.as_ref().map(|h| (h.heap, h.marks.len())).map_err(|e| e.kind()));
        match h {
            Ok(h) if peak <= h.heap && h.heap <= budget.bytes && !h.marks.is_empty() => {}
            h => wrong.push(format!("{pattern:.20}: peak {peak}, {:?}", h.map(|h| (h.heap, h.marks.len())).map_err(|e| e.kind()))),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C2: highlights `text` under `form` within its bound and within each of `budgets`:
/// each peaks within what it admits, or is refused within its budget. The analyzer runs once
/// first, so its dictionary is loaded (once a process, outside every call) before measuring.
#[cfg(any(feature = "icu", feature = "jieba", feature = "chinese-convert", feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn packaged_within(form: &str, text: &str, budgets: &[u64]) -> Vec<String> {
    value_within(form, bitbm25::TextValue::One(text), budgets)
}

/// `packaged_within` of any value.
fn value_within(form: &str, value: bitbm25::TextValue, budgets: &[u64]) -> Vec<String> {
    use bitbm25::{Budget, Downstream, Highlighter, PositionGaps, Query, TextValue};
    let a: Analyzer = form.parse().unwrap();
    a.for_each_token("warm 日本語 中文 한국어 ไทย", |_, _, _| {});
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "x", &Default::default()).unwrap().0;
    let hl = Highlighter::new(&[q]).unwrap();
    let (bytes, elements) = match value {
        TextValue::One(t) => (t.len(), 1),
        TextValue::Many(ts) => (ts.iter().map(|t| t.len()).sum(), ts.len()),
    };
    let bound = hl.bound(&a, &value, false, &Downstream::default());
    let mut wrong = Vec::new();
    for budget in std::iter::once(bound).chain(budgets.iter().copied()) {
        let before = LIVE.get();
        PEAK.set(before);
        let r = hl.highlights_within(&a, PositionGaps::Collapse, value, false, &Budget { bytes: budget, then: Downstream::default() });
        let peak = (PEAK.get() - before) as u64;
        let what = format!("{form}, {bytes} bytes in {elements} elements within {budget} (bound {bound})");
        match r {
            Ok(h) => {
                eprintln!("{what}: admitted, peak {peak}, heap {}", h.heap);
                if peak > h.heap || h.heap > budget {
                    wrong.push(format!("{what}: admitted, peak {peak} past its heap {}", h.heap));
                }
            }
            Err(e) => {
                eprintln!("{what}: refused, peak {peak}");
                if e.kind() != std::io::ErrorKind::QuotaExceeded || peak > budget {
                    wrong.push(format!("{what}: {:?} after a peak of {peak}", e.kind()));
                }
            }
        }
    }
    wrong
}

/// fixes-fr7 C2 (the re-check's Jieba example): what a tokenizer allocates for an element of no
/// byte. 4,096 empty elements, whose slices the placement holds (64 KiB exactly), under each
/// analyzer: Jieba reserved its DAG (520 bytes) for each, which a charge made a byte at a time
/// left out. Within 64 KiB and the value's own bound, each call peaks within what it admits or
/// is refused within its budget.
#[test]
fn empty_elements_within_budget() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    #[allow(unused_mut)]
    let mut forms = vec!["standard", "whitespace", "simple", "literal", "ngram ngram=2,3", "edge_ngram ngram=2,4", "chinese_compatible"];
    #[cfg(feature = "jieba")]
    forms.extend(["jieba", "jieba search_mode=off"]);
    #[cfg(feature = "chinese-convert")]
    forms.extend(["chinese_compatible convert=t2s", "chinese_compatible convert=s2twp", "chinese_compatible convert=tw2sp"]);
    #[cfg(all(feature = "jieba", feature = "chinese-convert"))]
    forms.push("jieba convert=t2s");
    #[cfg(feature = "icu")]
    forms.push("icu");
    #[cfg(feature = "lindera-ja")]
    forms.extend(["lindera_ja", "lindera_ja reading_form=on nfkc=on"]);
    #[cfg(feature = "lindera-ko")]
    forms.push("lindera_ko");
    #[cfg(feature = "lindera-zh")]
    forms.push("lindera_zh");
    let empties = vec![""; 4096];
    let mut wrong = Vec::new();
    for form in forms {
        wrong.extend(value_within(form, bitbm25::TextValue::Many(&empties), &[64 << 10]));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr8 item 5 (the fifth re-check's U+0130): `ngram`'s folded value and character map
/// within their charge where folding lengthens the value: U+0130, two bytes, folds to three (`i`
/// and U+0307) with its accents kept. Texts of it alone, their characters just past a power of two
/// (the map's list at its largest, moving), each value within its bound and within 64 KiB, and the
/// tokenizer's own peak within the charge it alone gets.
#[test]
fn folded_map_within_its_charge() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut wrong = Vec::new();
    for form in ["ngram ngram=2,3 accents=preserve", "ngram ngram=2,3", "ngram ngram=2,3 accents=ascii"] {
        let a: Analyzer = form.parse().unwrap();
        a.for_each_token("warm \u{130}", |_, _, _| {});
        for k in [1, 7, 10, 14] {
            let text = "\u{130}".repeat((1 << k) + 1);
            wrong.extend(value_within(form, bitbm25::TextValue::One(&text), &[64 << 10]));
            let charge = oracle::tokenizer_heap(&a, &text);
            let before = LIVE.get();
            PEAK.set(before);
            a.for_each_token(&text, |_, _, _| {});
            let peak = (PEAK.get() - before) as u64;
            eprintln!("{form}, {} bytes: tokenizer peak {peak}, charge {charge}", text.len());
            if peak > charge {
                wrong.push(format!("{form}, {} bytes: tokenizer peak {peak} past its charge {charge}", text.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C2 (the re-check's Lindera example): under `nfkc=on` Lindera read the value's whole
/// NFKC form and its source map (18 characters, 24 bytes each, for each U+FDFA), and its whole
/// token list, while the model sized them from the tokens the budget let the value keep. 4,096
/// U+FDFA under a reading form and the default split, within 1 MiB.
#[cfg(feature = "lindera-ja")]
#[test]
fn lindera_nfkc_map_within_budget() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let wrong = packaged_within("lindera_ja reading_form=on nfkc=on", &"\u{FDFA}".repeat(4096), &[1 << 20]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C2 (the re-check's OpenCC example): under `convert=` the converted copy and its
/// character map (24 bytes a character) were not charged at all. 1 MiB of spaces, which convert
/// to themselves and yield no word, within 24 MiB.
#[cfg(feature = "chinese-convert")]
#[test]
fn opencc_map_within_budget() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let wrong = packaged_within("chinese_compatible convert=t2s long=discard", &" ".repeat(1 << 20), &[24 << 20]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C2: Jieba reserves its words, tokens, route and DAG from the whole text before it
/// yields a token (about 60 bytes a byte), and the model charged 192 bytes a token the budget let
/// the value keep. 256 KiB of Chinese, within 8 MiB.
#[cfg(feature = "jieba")]
#[test]
fn jieba_lists_within_budget() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let text = "中华人民共和国北京大学我们是学生，今天天气很好。".repeat((256 << 10) / 72);
    let wrong = packaged_within("jieba", &text, &[8 << 20]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C2: ICU4X copies a complex-script run whole and runs its LSTM over it (some 48 bytes
/// a byte), which the model did not charge. 24 KiB of Thai with no space (one run), within 768
/// KiB.
#[cfg(feature = "icu")]
#[test]
fn icu_runs_within_budget() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let text = "ภาษาไทยเป็นภาษาที่ไม่มีการเว้นวรรคระหว่างคำ".repeat((24 << 10) / 126);
    let wrong = packaged_within("icu", &text, &[768 << 10]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Values that make Lindera grow most, for each form of `lang`: its longest sentences (`run`,
/// no delimiter, past 32 KiB), its prose, text NFKC lengthens most (U+FDFA), half-width kana,
/// and the surface whose first character starts the most lattice edges a byte in its dictionary
/// (`dense`, `fr6-tools/dictstats.py`), in sentences and in one run.
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn lindera_cases(lang: &str, prose: &str, run: &str, dense: &str) -> Vec<(String, String)> {
    let mut cases = Vec::new();
    let readings = lang != "zh";
    for opts in ["", " nfkc=on", " reading_form=on", " nfkc=on reading_form=on maxtoken=none"] {
        if opts.contains("reading") && !readings {
            continue;
        }
        let form = format!("lindera_{lang}{opts}");
        cases.push((form.clone(), prose.repeat((96 << 10) / prose.len() + 1)));
        cases.push((form.clone(), run.repeat((80 << 10) / run.len() + 1)));
        cases.push((form.clone(), "\u{FDFA}".repeat(8 << 10)));
        cases.push((form.clone(), "ｶﾞｷﾞｸﾞｹﾞｺﾞ".repeat(4 << 10)));
        cases.push((form.clone(), format!("{dense}\n").repeat((80 << 10) / (dense.len() + 1) + 1)));
        cases.push((form, dense.repeat((80 << 10) / dense.len() + 1)));
    }
    cases
}

/// fixes-fr6 C2: each packaged tokenizer's own heap within what the model charges it, over
/// values built to make each grow most: Lindera's (`lindera_cases`) for each built language;
/// Jieba over one long Han-class block of letters and digits, over prose, over punctuation (a
/// token a character) and over one repeated word, in both modes; OpenCC over prose in each
/// direction and over letters; ICU4X over each complex script and over Chinese and Japanese.
/// Within each value's bound, an eighth of it and 1 MiB: within what is admitted, or refused
/// within the budget.
#[cfg(any(feature = "icu", feature = "jieba", feature = "chinese-convert", feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
#[test]
fn packaged_heap_within_their_charge() {
    use bitbm25::{Downstream, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut wrong = Vec::new();
    for (form, text) in &packaged_cases() {
        let a: Analyzer = form.parse().unwrap();
        let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "x", &Default::default()).unwrap().0;
        let bound = Highlighter::new(&[q]).unwrap().bound(&a, &TextValue::One(text), false, &Downstream::default());
        wrong.extend(packaged_within(form, text, &[bound / 8, 1 << 20]));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 C2 (the controller's review of the placeholders): each packaged tokenizer's own
/// peak, its filters copying nothing (`case=preserve accents=preserve`), within the charge the
/// bound gives it alone (`oracle::tokenizer_heap`), so a constant under its tokenizer's measured
/// peak fails here, whatever slack the rest of the bound has. Prints each case's peak over its
/// charge, for pinning the constants.
#[cfg(any(feature = "icu", feature = "jieba", feature = "chinese-convert", feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
#[test]
fn tokenizer_heap_within_its_charge() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut wrong = Vec::new();
    for (form, text) in &packaged_cases() {
        let form = format!("{form} case=preserve accents=preserve");
        let a: Analyzer = form.parse().unwrap();
        a.for_each_token("warm 日本語 中文 한국어 ไทย", |_, _, _| {});
        let charge = oracle::tokenizer_heap(&a, text);
        let before = LIVE.get();
        PEAK.set(before);
        a.for_each_token(text, |_, _, _| {});
        let peak = (PEAK.get() - before) as u64;
        eprintln!("{form}, {} bytes: tokenizer peak {peak}, charge {charge} ({:.3} of it)", text.len(), peak as f64 / charge.max(1) as f64);
        if peak > charge {
            wrong.push(format!("{form}, {} bytes: tokenizer peak {peak} past its charge {charge}", text.len()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Values built to make each packaged tokenizer grow most (`packaged_heap_within_their_charge`).
#[cfg(any(feature = "icu", feature = "jieba", feature = "chinese-convert", feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
fn packaged_cases() -> Vec<(String, String)> {
    let mut cases: Vec<(String, String)> = Vec::new();
    #[cfg(feature = "lindera-ja")]
    cases.extend(lindera_cases("ja", "東京都に住んでいる私は、毎日電車で会社に通っています。\n", "東京特許許可局", "上田原"));
    #[cfg(feature = "lindera-ko")]
    cases.extend(lindera_cases("ko", "저는 서울에 살고 있으며, 매일 지하철로 회사에 다닙니다.\n", "대한민국서울특별시", "한다니까요"));
    #[cfg(feature = "lindera-zh")]
    cases.extend(lindera_cases("zh", "我住在北京，每天坐地铁去公司上班。\n", "中华人民共和国", "PA部"));
    #[cfg(feature = "jieba")]
    for form in ["jieba", "jieba search_mode=off"] {
        cases.push((form.into(), "abc123".repeat((256 << 10) / 6)));
        cases.push((form.into(), "中华人民共和国北京大学我们是学生，今天天气很好。".repeat((256 << 10) / 72)));
        cases.push((form.into(), "，".repeat(64 << 10)));
        cases.push((form.into(), "的".repeat(64 << 10)));
        // fixes-fr7 C2: a token a byte over an odd length (the tokens reserved at half of it
        // regrow twice), a run of prefix words at every character (the DAG's most edges), and
        // one HMM run of characters no word holds (its whole context)
        cases.push((form.into(), "!".repeat((64 << 10) + 1)));
        cases.push((form.into(), "百分之十三点三".repeat((96 << 10) / 21)));
        cases.push((form.into(), "龘".repeat(16 << 10)));
    }
    #[cfg(feature = "chinese-convert")]
    for form in ["chinese_compatible convert=t2s", "chinese_compatible convert=s2twp", "chinese_compatible convert=tw2sp"] {
        cases.push((form.into(), "這是一個測試，漢字簡體與繁體。软件和軟體。".repeat((128 << 10) / 63)));
        cases.push((form.into(), "a".repeat(64 << 10)));
        // fixes-fr7 C2: one Jieba word of 3,999 bytes no dictionary holds, which ST lengthens
        // to 5,332 (a later round's input past OpenCC's parallel threshold), and 2,145 bytes of
        // one unmatched run
        cases.push((form.into(), "\u{34C6}".repeat(1333)));
        cases.push((form.into(), format!("{}\u{3401}", "\u{3400}".repeat(714)).repeat(8)));
    }
    #[cfg(feature = "icu")]
    for text in ["ภาษาไทยเป็นภาษาที่ไม่มีการเว้นวรรคระหว่างคำ", "ພາສາລາວບໍ່ມີການຍະຫວ່າງລະຫວ່າງຄໍາ", "ភាសាខ្មែរមិនដកឃ្លារវាងពាក្យ", "မြန်မာဘာသာစကားသည်စကားလုံးများကြားတွင်", "中华人民共和国北京大学", "日本語の文章です"] {
        cases.push(("icu".into(), text.repeat((12 << 10) / text.len() + 1)));
    }
    cases
}

/// fixes-fr6 M2: a highlight under `convert=` converts its value at most once, as 98eb1cb's did:
/// sizing it for its bound, a remembered bound's lookup, a held value's placed bound and its
/// placement each converted it whole before. Through a highlighter and a field highlighter
/// (twice: the second a remembered bound), proven, held to just under its bound, and refused
/// under 1 KiB, each call converts once at most: a proven call once, and a call whose budget
/// can't hold OpenCC's work on a chunk not at all (refused before it converts).
#[cfg(feature = "chinese-convert")]
#[test]
fn a_highlight_converts_once() {
    use bitbm25::{Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let form = "chinese_compatible convert=t2s";
    let a: Analyzer = form.parse().unwrap();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "汉", &Default::default()).unwrap().0;
    let hl = Highlighter::new(std::slice::from_ref(&q)).unwrap();
    let fh = FieldHighlighter::new(Highlighter::new(&[q]).unwrap(), form.parse().unwrap(), PositionGaps::Collapse);
    let text = "漢字簡體與繁體。".repeat(2000);
    let value = TextValue::One(&text);
    let bound = hl.bound(&a, &value, true, &Downstream::default());
    let mut wrong = Vec::new();
    // (budget, the conversions it allows, whether it must be served)
    for (what, bytes, most, served) in [("proven", u64::MAX, 1, Some(true)), ("held", bound - 1, 1, None), ("refused", 1024, 0, Some(false))] {
        let budget = Budget { bytes, then: Downstream::default() };
        let mut check = |who: String, h: std::io::Result<bitbm25::Highlights>, n: u64| {
            let ok = h.as_ref().map(|h| h.marks.len()).map_err(|e| e.kind());
            if n > most || (what == "proven" && n != 1) || served.is_some_and(|s| s != ok.is_ok()) {
                wrong.push(format!("{what}, {who}: {n} conversions, {ok:?}"));
            }
        };
        oracle::take_conversions();
        let h = hl.highlights_within(&a, PositionGaps::Collapse, value, true, &budget);
        check("a highlighter".to_string(), h, oracle::take_conversions());
        for round in 0..2 {
            oracle::take_conversions();
            let h = fh.highlights_within(value, true, &budget);
            check(format!("a field highlighter, call {round}"), h, oracle::take_conversions());
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// fixes-fr6 M2: sizing a value converts nothing (its bound charges the mode's proven growth,
/// `Analyzer::tokenized_bound`), so a held value's placed bound, which sizes it again, converts
/// nothing either, and a call whose budget can't hold OpenCC's work on a chunk is refused before
/// it converts. So the placement's is the one conversion a call makes: at most one, through a
/// highlighter and a field highlighter (the second call a remembered bound), proven and held to
/// just under its bound; none refused under 1 KiB.
#[cfg(feature = "chinese-convert")]
#[test]
fn a_highlight_sizes_its_value_once() {
    use bitbm25::{Budget, Downstream, FieldHighlighter, Highlighter, PositionGaps, Query, TextValue};
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let form = "chinese_compatible convert=t2s";
    let a: Analyzer = form.parse().unwrap();
    let q = Query::parse_tin_leaf(&a, PositionGaps::Collapse, "汉", &Default::default()).unwrap().0;
    let hl = Highlighter::new(std::slice::from_ref(&q)).unwrap();
    let fh = FieldHighlighter::new(Highlighter::new(&[q]).unwrap(), form.parse().unwrap(), PositionGaps::Collapse);
    let text = "漢字簡體與繁體。".repeat(2000);
    let value = TextValue::One(&text);
    let bound = hl.bound(&a, &value, true, &Downstream::default());
    let mut wrong = Vec::new();
    for (what, bytes, most) in [("proven", u64::MAX, 1), ("held", bound - 1, 1), ("refused", 1024, 0)] {
        let budget = Budget { bytes, then: Downstream::default() };
        let mut check = |who: String, h: std::io::Result<bitbm25::Highlights>, n: u64| {
            let ok = h.as_ref().map(|h| h.marks.len()).map_err(|e| e.kind());
            let refused = ok == Err(std::io::ErrorKind::QuotaExceeded);
            if n > most || (what == "proven" && ok.is_err()) || (what == "refused" && !refused) {
                wrong.push(format!("{what}, {who}: {n} conversions, {ok:?}"));
            }
        };
        oracle::take_conversions();
        let h = hl.highlights_within(&a, PositionGaps::Collapse, value, true, &budget);
        check("a highlighter".to_string(), h, oracle::take_conversions());
        for round in 0..2 {
            oracle::take_conversions();
            let h = fh.highlights_within(value, true, &budget);
            check(format!("a field highlighter, call {round}"), h, oracle::take_conversions());
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
