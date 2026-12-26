//! A run of a build (`Builder::write_run`): the segment that the builder writes otherwise, and a scan
//! that stays within its memory.

use std::io::Cursor;

use bitbm25::oracle::{random_rows, Row, Site, IGNORED};
use bitbm25::{PositionGaps, Scratch};

use super::build::{assert_same, everything, filled, forms, plain_tags, Files};
use super::*;

/// Rows whose runs have every form of every section: (name, schema, tuning, rows).
fn run_cases() -> Vec<(String, Schema, &'static str, Vec<Row>)> {
    let row = |id: u64, (texts, values): (Vec<Option<String>>, Vec<Value<'static>>)| Row { id, texts: texts.into_iter().map(|t| t.map(|t| vec![t])).collect(), values, excluded: false };
    let mut all = Vec::new();
    for order in [Some(1), Some(2), None] {
        let s = everything(order);
        for n in [0, 1, 64, 5_000] {
            all.push((format!("{n} rows of everything by {order:?}"), s.clone(), "", random_rows(71, &s, n)));
        }
        all.push((format!("added, {order:?}"), s.clone(), "order=added", random_rows(72, &s, 900)));
    }
    let (text, mut r) = (one_field(true), Rng(9));
    all.push(("forms".into(), text.clone(), "", (0..30_000).map(|id| row(id, forms(id, &mut r))).collect()));
    all.push(("forms without positions".into(), one_field(false), "", (0..30_000).map(|id| row(id, forms(id, &mut r))).collect()));
    // ids out of order and past 32 bits, a length past 16, and names past what a builder's blocks take
    let long = |id: u64| match id % 300 {
        7 => words(70_000, |k| format!("d{}", k % 900)),
        8 => format!("{} {}", "l".repeat(1_500 + id as usize), "m".repeat(40_000)),
        _ => format!("d{} e", id % 60),
    };
    all.push(("wide".into(), text, "", (0..900).map(|i| (i * 7919 % 900, i)).map(|(id, i)| row(id << 30 | i, (vec![Some(long(id))], vec![]))).collect()));
    let mut s = Schema::new(SchemaId { base: 4400, paths: 0 }, vec![], vec![ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Keyword, true), ColumnSpec::new(ColumnKind::Int, true)]);
    s.order_field = None;
    let word = |s: String| Value::Keyword(s.into_bytes().into());
    let values = |id: u64| vec![word(format!("{:0>200x}", id.wrapping_mul(0x9e37_79b9_7f4a_7c15))), if id % 9 == 0 { Value::Null } else { word(format!("k{}", id % 30)) }, plain_tags(id, 3_000, 5_000), Value::Multi((0..id % 4).map(|k| Value::Int((id * k) as i64)).collect::<Vec<_>>().into())];
    all.push(("keywords".into(), s.clone(), "", (0..3_000).map(|i| i * 7919 % 3_000).map(|id| row(id, (vec![], values(id)))).collect()));
    all.push(("keywords as added".into(), s, "order=added", (0..700).map(|id| row(id, (vec![], values(id)))).collect()));
    all
}

/// A run is the segment its builder writes otherwise, whatever memory it is given, and leaves no file.
#[test]
fn a_run_is_the_builders_segment() {
    let _g = serial();
    let mut most = 0;
    for (name, s, tuning, rows) in run_cases() {
        for set in [Builder::as_one_build as fn(Builder) -> Builder, |b| b] {
            let mut want = Vec::new();
            let info = filled(set, &s, tuning, &rows).write_to(&mut want).unwrap();
            let mut made = [0; 2];
            for (memory, made) in [1 << 30, 0].into_iter().zip(&mut made) {
                let (files, mut out) = (Files::new("run"), Cursor::new(Vec::new()));
                let got = filled(set, &s, tuning, &rows).write_run(memory, &files, &mut out).unwrap();
                assert_same(&format!("{name} in {memory}"), out.get_ref(), &want);
                assert_eq!(got, info, "{name} in {memory}");
                assert_eq!(files.counts.live.load(Relaxed), 0, "{name} in {memory}: files left");
                *made = files.counts.made.load(Relaxed);
            }
            assert_eq!(made[0], 0, "{name}: files where there is memory");
            most = most.max(made[1]);
        }
    }
    assert!(most > 20, "{most} files at most");
}

/// What ends a run early is an error, at whatever call of the files, the output or the host's stop, and
/// no file is left.
#[test]
fn a_run_fails_cleanly() {
    let _g = serial();
    let s = everything(None);
    let rows = random_rows(5, &s, 2_500);
    let run = |fail: u64, damage: u64, stop: u64| {
        let files = Files::new("run");
        files.counts.fail.store(fail, Relaxed);
        files.counts.damage.store(damage, Relaxed);
        let stops = Arc::new(AtomicU64::new(0));
        let mine = stops.clone();
        // (the rows are added before the calls count)
        let b = filled(Builder::as_one_build, &s, "", &rows).interrupt(move || mine.fetch_add(1, Relaxed) + 1 == stop);
        let r = b.write_run(0, &files, &mut Cursor::new(Vec::new()));
        assert_eq!(files.counts.live.load(Relaxed), 0, "files left");
        (r.map(drop), files.counts.calls.load(Relaxed), files.counts.maps.load(Relaxed), stops.load(Relaxed))
    };
    let (r, calls, maps, stops) = run(0, 0, 0);
    r.unwrap();
    assert!(calls > 20 && maps > 5 && stops > 5, "{calls} calls, {maps} maps, {stops} stops");
    for n in 1..=calls {
        assert_eq!(run(n, 0, 0).0.unwrap_err().kind(), io::ErrorKind::StorageFull, "call {n} of {calls}");
    }
    for n in 1..=maps {
        assert_eq!(run(0, n, 0).0.unwrap_err().kind(), io::ErrorKind::InvalidData, "file {n} of {maps}, changed");
    }
    for n in 1..=stops {
        assert_eq!(run(0, 0, n).0.unwrap_err().kind(), io::ErrorKind::Interrupted, "stop {n} of {stops}");
    }
}

fn word(s: String) -> Value<'static> {
    Value::Keyword(s.into_bytes().into())
}

/// Distinct 16-digit numbers.
fn hex(i: u64) -> String {
    format!("{:016x}", i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

type Make = fn(u64, &mut Rng) -> (Vec<Option<String>>, Vec<Value<'static>>);

/// The rows of builds that hold most of what each part of a builder and of a run takes: (name, schema, row).
fn scans() -> Vec<(&'static str, Schema, Make)> {
    use ColumnKind as K;
    let schema = |fields: Vec<FieldSpec>, columns: Vec<ColumnSpec>| {
        let mut s = Schema::new(SchemaId { base: 4500, paths: 0 }, fields, columns);
        s.order_field = None;
        s
    };
    let one = |k: K| ColumnSpec::new(k, false);
    /// Words as text has them: a few in most rows, and always new ones.
    fn text(n: u64, r: &mut Rng) -> String {
        let some: Vec<String> = (0..n).map(|_| format!("w{}", (400_000f64).powf((r.next() % 10_000) as f64 / 10_000.0) as u64)).collect();
        some.join(" ")
    }
    vec![
        ("short texts", schema(vec![plain_field()], vec![]), |_, r| (vec![Some(text(8, r))], vec![])),
        ("short texts with positions", schema(vec![field()], vec![]), |_, r| (vec![Some(text(8, r))], vec![])),
        ("long texts", schema(vec![plain_field()], vec![]), |_, r| (vec![Some(text(900, r))], vec![])),
        ("long texts with positions", schema(vec![field()], vec![]), |_, r| (vec![Some(text(900, r))], vec![])),
        ("new words", schema(vec![plain_field()], vec![]), |i, _| (vec![Some(words(4, |k| hex(4 * i + k as u64)))], vec![])),
        // (dropped words leave gaps, first in a late row: positions then pass a row's length)
        ("late gaps", schema(vec![{
            let mut f = field();
            (f.gaps, f.analyzer) = (PositionGaps::Preserve, "whitespace stoplist=the".parse().unwrap());
            f
        }], vec![]), |i, r| (vec![Some(format!("{}{}", text(2, r), if i > 1_200 { " the end" } else { "" }))], vec![])),
        // one term in most rows, another at most positions: the arrays that hold a term are each at its longest
        ("lopsided terms", schema(vec![field()], vec![]), |i, _| (vec![Some(if i.is_multiple_of(40) { "many ".repeat(600) } else { "most".into() })], vec![])),
        // the arrays that hold a term are at their longest for the first field, and stay for the second
        ("a word without positions before it has them", schema(vec![plain_field(), field()], vec![]), |_, _| (vec![Some("the".into()), Some("the the the the the the".into())], vec![])),
        ("one word", schema(vec![field()], vec![]), |_, _| (vec![Some("the the the the".into())], vec![])),
        ("20 fields", schema((0..20).map(|f| if f % 3 == 0 { field() } else { plain_field() }).collect(), vec![one(K::Keyword); 20]), |i, r| {
            let texts: Vec<Option<String>> = (0..20).map(|f| (r.next() % 4 > 0).then(|| if f % 7 == 0 { hex(20 * i + f) } else { text(1 + f % 4, r) })).collect();
            let values = texts.iter().map(|t| t.clone().map_or(Value::Null, word)).collect();
            (texts, values)
        }),
        ("an int", schema(vec![], vec![one(K::Int)]), |i, _| (vec![], vec![Value::Int(i as i64)])),
        ("a long keyword", schema(vec![], vec![one(K::Keyword)]), |i, _| (vec![], vec![word(hex(i).repeat(12))])),
        ("a short keyword", schema(vec![], vec![one(K::Keyword)]), |i, _| (vec![], vec![word(hex(i)[..8].into())])),
        ("few keywords", schema(vec![], vec![one(K::Keyword); 3]), |i, _| (vec![], (0..3).map(|k| if i % 9 == 0 { Value::Null } else { word(format!("k{}", (i >> k) % 50)) }).collect())),
        ("arrays", schema(vec![], vec![ColumnSpec::new(K::Keyword, true), ColumnSpec::new(K::Int, true), one(K::Range(Box::new(K::Int)))]), |i, r| {
            let range = RangeValue { lower: Value::Int(i as i64), upper: Value::Null, flags: RangeFlags { upper_inf: true, ..Default::default() } };
            let tags = (0..r.next() % 5).map(|k| word(hex(5 * i + k)[..10].into())).collect::<Vec<_>>();
            (vec![], vec![Value::Multi(tags.into()), Value::Multi((0..r.next() % 6).map(|k| Value::Int(k as i64)).collect::<Vec<_>>().into()), Value::Range(Box::new(range))])
        }),
    ]
}

/// Adds rows as a scan does until `cuts` runs are written, in `memory`: a run each time a row doesn't fit.
/// The most heap that took, with what an allocator adds, and the rows.
fn scan(s: &Schema, make: Make, id: impl Fn(u64) -> u64, memory: usize, cuts: usize) -> (usize, u64) {
    let new = || {
        let mut o = BuildOptions::default();
        o.schema = Some(s.clone());
        Builder::new(o).unwrap().as_one_build()
    };
    let files = Files::new("scan");
    let mut r = Rng(11);
    let b0 = base();
    let mut b = new();
    let (mut i, mut done) = (0, 0);
    loop {
        let ignored = Site::enter(IGNORED); // the host's row
        let (texts, values) = make(i, &mut r);
        let views: Vec<Option<TextValue>> = texts.iter().map(|t| t.as_deref().map(TextValue::One)).collect();
        drop(ignored);
        let mut fits = b.add_row_within(memory, 0, id(i), &views, &values).unwrap();
        while !fits {
            assert!(b.rows() > 0, "a row of a few words doesn't fit an empty builder");
            let (mut out, rows) = (files.create().unwrap(), b.rows() as u64);
            let mut next = new();
            next.take_refused(&mut b);
            assert_eq!(b.write_run(memory - next.memory_bytes(), &files, &mut out).unwrap().rows, rows);
            b = next;
            fits = b.add_refused(Some((memory, 0)), id(i), &views, &values).unwrap();
            done += 1;
        }
        if done == cuts {
            return (real_peak(&b0), i);
        }
        i += 1;
    }
}

/// A scan takes no more than the memory it is given, down to the least that the extension gives one,
/// whatever its rows hold, and more than half of it.
#[test]
fn a_scan_stays_within_its_memory() {
    let _g = serial();
    let mut wrong = Vec::new();
    for (name, s, make) in scans() {
        let empty = filled(Builder::as_one_build, &s, "", &[]);
        let least = (256 << 10) + empty.memory_bytes() + empty.run_bytes();
        drop(empty);
        for memory in [least, 1 << 20, 6 << 20] {
            // (rows out of order by id are sorted by it first)
            for (order, id) in [("in order", (|i| i) as fn(u64) -> u64), ("out of order", |i| i ^ 1)] {
                let (peak, rows) = scan(&s, make, id, memory, 2);
                let share = 100 * peak / memory;
                println!("{name}, {order}: {peak} of {memory}, {share}%, {rows} rows in 2 runs");
                if peak > memory || share < 50 {
                    wrong.push(format!("{name}, {order}: {peak} of {memory}, {share}%, {rows} rows"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A row that a builder refused is the same row in the next one, whatever that one held before, and in the
/// one that refused it.
#[test]
fn a_refused_row_goes_on() {
    let _g = serial();
    let s = everything(None);
    let rows = random_rows(6, &s, 40);
    let new = |rows: &[Row]| filled(Builder::as_one_build, &s, "", rows);
    let bytes = |b: Builder| {
        let mut out = Vec::new();
        b.write_to(&mut out).unwrap();
        out
    };
    for (i, row) in rows.iter().enumerate() {
        let texts: Vec<Vec<&str>> = row.texts.iter().map(|t| t.iter().flatten().map(String::as_str).collect()).collect();
        let views: Vec<Option<TextValue>> = row.texts.iter().zip(&texts).map(|(t, of)| t.as_ref().map(|_| if of.len() == 1 { TextValue::One(of[0]) } else { TextValue::Many(of) })).collect();
        let (mut first, mut next) = (new(&rows[..i]), new(&rows[..i / 2]));
        assert!(!first.add_row_within(0, 0, row.id, &views, &row.values).unwrap());
        assert!(!first.add_refused(Some((0, 0)), row.id, &views, &row.values).unwrap());
        next.take_refused(&mut first);
        assert!(next.add_refused(None, row.id, &views, &row.values).unwrap());
        assert!(bytes(first) == bytes(new(&rows[..i])), "row {i}: what refused it");
        let want: Vec<Row> = rows[..i / 2].iter().chain([row]).cloned().collect();
        assert!(bytes(next) == bytes(new(&want)), "row {i}: what took it");
        let mut same = new(&rows[..i]);
        assert!(!same.add_row_within(0, 0, row.id, &views, &row.values).unwrap());
        assert!(same.add_refused(None, row.id, &views, &row.values).unwrap());
        assert!(bytes(same) == bytes(new(&rows[..=i])), "row {i}: in the builder that refused it");
    }
}

/// A row that takes more than all the memory by itself is taken once there is nothing else, and written
/// before the next one.
#[test]
fn a_row_past_the_memory_is_a_run() {
    let _g = serial();
    let s = one_field(true);
    let mut b = filled(Builder::as_one_build, &s, "", &[]);
    let memory = (256 << 10) + b.memory_bytes() + b.run_bytes();
    let large = words(200_000, |k| hex(k as u64));
    let row = |t: &'static str| [Some(TextValue::One(t))];
    assert!(b.add_row_within(memory, 0, 1, &row("a b"), &[]).unwrap());
    let texts = [Some(TextValue::One(&large))];
    assert!(!b.add_row_within(memory, 0, 2, &texts, &[]).unwrap());
    assert_eq!(b.rows(), 1, "a row that doesn't fit changes nothing");
    let mut empty = filled(Builder::as_one_build, &s, "", &[]);
    assert!(!empty.add_row_within(memory, 0, 2, &texts, &[]).unwrap());
    empty.add_row(2, &texts, &[]).unwrap();
    assert!(!empty.add_row_within(memory, 0, 3, &row("c"), &[]).unwrap(), "the next row waits");
    let (files, mut out, mut want) = (Files::new("large"), Cursor::new(Vec::new()), Vec::new());
    empty.write_run(memory, &files, &mut out).unwrap();
    let mut alone = filled(Builder::as_one_build, &s, "", &[]);
    alone.add_row(2, &texts, &[]).unwrap();
    alone.write_to(&mut want).unwrap();
    assert_same("a large row", out.get_ref(), &want);
    // what another builder must keep free counts as its own run does
    let mut b = filled(Builder::as_one_build, &s, "", &[]);
    let spare = memory - b.memory_bytes();
    assert!(!b.add_row_within(memory, spare, 4, &row("d"), &[]).unwrap() && b.add_row_within(memory, 0, 4, &row("d"), &[]).unwrap());
}
