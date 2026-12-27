//! The merge that ends a build (`BuildMerge`): the bytes of `Merge::as_one_build` for the same runs, in
//! a budget, with files that fail and a host that interrupts.

use std::io::{Cursor, Seek, SeekFrom, Write};

use bitbm25::oracle::{random_rows, Row, Site, BUILD_MERGE_HELD, BUILD_MERGE_PASSES, BUILD_MERGE_SITE, IGNORED};
use bitbm25::{BuildMerge, PositionGaps, Scratch, ScratchFile};

use super::*;

/// What a merge's files did.
#[derive(Default)]
pub(super) struct Counts {
    /// Files not yet deleted, all files made, and bytes written.
    pub(super) live: AtomicUsize,
    pub(super) made: AtomicUsize,
    bytes: AtomicU64,
    /// Calls that can fail (a file made, written or mapped) so far; the one that does (0: none), and
    /// whether that write writes half of its bytes first.
    pub(super) calls: AtomicU64,
    pub(super) fail: AtomicU64,
    short: AtomicBool,
    /// Whether a file is mapped at half of its length.
    cut: AtomicBool,
    /// Files mapped so far, and the one of which a byte changes before that (0: none).
    pub(super) maps: AtomicU64,
    pub(super) damage: AtomicU64,
}

impl Counts {
    fn call(&self) -> io::Result<()> {
        match self.calls.fetch_add(1, Relaxed) + 1 == self.fail.load(Relaxed) {
            true => Err(io::Error::new(io::ErrorKind::StorageFull, "the disk is full")),
            false => Ok(()),
        }
    }
}

/// Temporary files in a directory of their own, deleted as soon as nothing uses them.
pub(super) struct Files {
    dir: PathBuf,
    pub(super) counts: Arc<Counts>,
}

impl Files {
    pub(super) fn new(name: &str) -> Files {
        Files { dir: scratch(name), counts: Arc::default() }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct TempFile {
    f: std::fs::File,
    path: PathBuf,
    counts: Arc<Counts>,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).unwrap();
        self.counts.live.fetch_sub(1, Relaxed);
    }
}

struct Mapped {
    bytes: Arc<dyn AsRef<[u8]> + Send + Sync>,
    _file: TempFile,
}

impl AsRef<[u8]> for Mapped {
    fn as_ref(&self) -> &[u8] {
        (*self.bytes).as_ref()
    }
}

impl Scratch for Files {
    fn create(&self) -> io::Result<Box<dyn ScratchFile>> {
        let _s = Site::enter(IGNORED);
        self.counts.call()?;
        let path = self.dir.join(self.counts.made.fetch_add(1, Relaxed).to_string());
        let f = std::fs::File::options().read(true).write(true).create_new(true).open(&path)?;
        self.counts.live.fetch_add(1, Relaxed);
        Ok(Box::new(TempFile { f, path, counts: self.counts.clone() }))
    }
}

impl Write for TempFile {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if let Err(e) = self.counts.call() {
            if self.counts.short.load(Relaxed) && b.len() > 1 {
                self.f.write_all(&b[..b.len() / 2])?;
            }
            return Err(e);
        }
        self.counts.bytes.fetch_add(b.len() as u64, Relaxed);
        self.f.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.f.flush()
    }
}

impl Seek for TempFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.f.seek(to)
    }
}

impl ScratchFile for TempFile {
    fn name(&self) -> String {
        let _s = Site::enter(IGNORED);
        self.path.display().to_string()
    }

    fn map(self: Box<Self>) -> io::Result<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        let _s = Site::enter(IGNORED);
        self.counts.call()?;
        if self.counts.cut.load(Relaxed) {
            self.f.set_len(self.f.metadata()?.len() / 2 / 8 * 8)?;
        }
        if self.counts.maps.fetch_add(1, Relaxed) + 1 == self.counts.damage.load(Relaxed) {
            use std::os::unix::fs::FileExt;
            let at = self.f.metadata()?.len() * 2 / 3;
            let mut b = [0];
            self.f.read_exact_at(&mut b, at)?;
            self.f.write_all_at(&[b[0] ^ 4], at)?;
        }
        Ok(Arc::new(Mapped { bytes: Segment::map_file(&self.f)?, _file: *self }))
    }
}

/// Bytes at an address aligned for a segment.
struct Aligned(Vec<u64>, usize);

impl AsRef<[u8]> for Aligned {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the words are initialised, and hold this many bytes.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.1) }
    }
}

type Run = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// The files a build would have written its runs to.
fn runs(parts: &[Part]) -> Vec<Run> {
    parts
        .iter()
        .map(|p| {
            let mut b = Vec::new();
            p.segment.write_to(&mut b).unwrap();
            let n = b.len();
            b.resize(n.next_multiple_of(8), 0);
            Arc::new(Aligned(b.chunks(8).map(|w| u64::from_ne_bytes(w.try_into().unwrap())).collect(), n)) as Run
        })
        .collect()
}

/// The merge of `c`'s parts as the runs of one build, whose tuning is the first one's that a field orders.
/// (A builder that isn't a build's calls rows without text `order=added`.)
fn build_merge(c: &MCase) -> BuildMerge {
    let infos: Vec<_> = c.parts.iter().map(|p| p.segment.info()).collect();
    let lead = infos.iter().find(|i| i.order_field.is_some()).or(infos.first());
    BuildMerge::new(c.schema.clone(), runs(&c.parts)).tuning(lead.map_or("", |i| i.tuning.as_str())).unwrap()
}

/// What it is to write: the output of the merge that holds everything.
fn one_build(c: &MCase) -> Vec<u8> {
    let mut v = Vec::new();
    merge_of(c, 1).as_one_build().write_to(&mut v).unwrap();
    v
}

/// The merge's output in `memory` bytes, with its info checked and no file left.
fn streamed(c: &MCase, memory: usize) -> Vec<u8> {
    let files = Files::new("streamed");
    let mut out = Cursor::new(Vec::new());
    let info = build_merge(c).memory(memory).write_to(&files, &mut out).unwrap_or_else(|e| panic!("{} in {memory}: {e}", c.name));
    assert_eq!(files.counts.live.load(Relaxed), 0, "{} in {memory}: files left", c.name);
    assert_eq!(info, merge_of(c, 1).as_one_build().finish().unwrap().info(), "{} in {memory}", c.name);
    out.into_inner()
}

/// The first section where two segments differ, for a message: the outputs are megabytes.
fn difference(got: &[u8], want: &[u8]) -> String {
    let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
    let u = |b: &[u8], at: usize, n: usize| b.get(at..at + n).map_or(0, |x| x.iter().rev().fold(0u64, |v, &b| v << 8 | b as u64));
    let table = 64 + 64 * u(want, 52, 2) as usize + 8 * u(want, 54, 2) as usize;
    let sections: Vec<String> = (0..u(want, 12, 4) as usize)
        .filter(|i| {
            let e = table + 32 * i;
            got.get(e..e + 32) != want.get(e..e + 32)
        })
        .map(|i| {
            let e = table + 32 * i;
            format!("kind {} of {}: {} bytes at {}, not {} at {}", u(want, e, 2), u(want, e + 2, 2), u(got, e + 16, 8), u(got, e + 8, 8), u(want, e + 16, 8), u(want, e + 8, 8))
        })
        .take(4)
        .collect();
    format!("{} bytes, not {}; the first difference is at {at}; sections: {}", got.len(), want.len(), sections.join("; "))
}

pub(super) fn assert_same(what: &str, got: &[u8], want: &[u8]) {
    assert!(got == want, "{what}: {}", difference(got, want));
}

/// How each run keeps column `c`'s values: the tag of their section (1: plain).
fn encodings(parts: &[Part], c: u16) -> Vec<u16> {
    runs(parts)
        .iter()
        .map(|run| {
            let b: &[u8] = (**run).as_ref();
            let u = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
            let table = 64 + 64 * u(52) as usize + 8 * u(54) as usize;
            let e = (0..u(12) as usize).map(|i| table + 32 * i).find(|&e| (u(e), u(e + 2)) == (13, c)).expect("a column has its values' section");
            u(e + 4)
        })
        .collect()
}

/// An array of a few keywords, which a run keeps plain where one row (`id % each == 9`) has so many
/// that they take more bytes than the whole column does as codes.
pub(super) fn plain_tags(id: u64, each: u64, wide: usize) -> Value<'static> {
    let n = if id % each == 9 { wide } else { (id % 5) as usize };
    let tag = |i: usize| match (id as usize + i) % 11 {
        10 => Value::Null,
        k => Value::Keyword(format!("tag-name-{}", k % 3).into_bytes().into()),
    };
    if id % 13 == 0 { Value::Null } else { Value::Multi((0..n).map(tag).collect::<Vec<_>>().into()) }
}

/// Rows of `s` in a build's runs, `at(i)` saying which one row `i` is in.
fn split(s: &Schema, rows: &[Row], k: usize, at: impl FnMut(usize) -> usize) -> Vec<Part> {
    split_with(Builder::as_one_build, s, rows, k, at)
}

/// `split` with the builders that `set` makes.
fn split_with(set: fn(Builder) -> Builder, s: &Schema, rows: &[Row], k: usize, mut at: impl FnMut(usize) -> usize) -> Vec<Part> {
    let mut to: Vec<Vec<&Row>> = vec![Vec::new(); k];
    rows.iter().enumerate().for_each(|(i, r)| to[at(i)].push(r));
    to.into_iter().map(|rows| Part::new(filled(set, s, "", rows).finish().unwrap(), None)).collect()
}

/// A builder of `s`, tuned so, that `set` makes, holding `rows`.
pub(super) fn filled<'r>(set: fn(Builder) -> Builder, s: &Schema, tuning: &str, rows: impl IntoIterator<Item = &'r Row>) -> Builder {
    let mut o = BuildOptions::default();
    (o.schema, o.tuning) = (Some(s.clone()), tuning.into());
    let mut b = set(Builder::new(o).unwrap());
    for r in rows {
        let texts: Vec<Option<Vec<&str>>> = r.texts.iter().map(|t| t.as_ref().map(|t| t.iter().map(String::as_str).collect())).collect();
        let texts: Vec<Option<TextValue>> = texts.iter().map(|t| t.as_ref().map(|t| TextValue::Many(t))).collect();
        b.add_row(r.id, &texts, &r.values).unwrap();
    }
    b
}

/// Three fields (positions, positions with gaps, none) and a column of every kind, plain and array.
pub(super) fn everything(order_field: Option<u16>) -> Schema {
    use ColumnKind as K;
    let mut gaps = field();
    gaps.gaps = PositionGaps::Preserve;
    gaps.analyzer = "whitespace stoplist=t0%20t1".parse().unwrap();
    let kinds = [K::Int, K::Float, K::Numeric { scale: 3 }, K::NumericAny, K::Bool, K::Uuid, K::Date, K::Timestamp, K::TimestampTz, K::Keyword, K::Range(Box::new(K::Int)), K::Range(Box::new(K::Numeric { scale: 3 }))];
    let columns = kinds.iter().flat_map(|k| [ColumnSpec::new(k.clone(), false), ColumnSpec::new(k.clone(), true)]).collect();
    let mut s = Schema::new(SchemaId { base: 4001, paths: 0 }, vec![field(), gaps, plain_field()], columns);
    s.order_field = order_field;
    s
}

/// Runs as builds leave them that the tables of W0 and R14 have none of.
fn build_cases() -> Vec<MCase> {
    let mut all = vec![wide_plain_numeric(), dict_keyword_row(), dict_big_entries(), range_array_row(), wide_plain_fields()];
    let mut whole = all_sites();
    whole.parts.iter_mut().for_each(|p| p.exclusion = None);
    all.push(whole);
    for order in [Some(0), Some(1), Some(2), None] {
        let s = everything(order);
        let rows = random_rows(71 + order.unwrap_or(9) as u64, &s, 5_000);
        let mut r = Rng(5);
        // one scan's runs, a parallel scan's (stretches of pages dealt out), and rows anywhere
        all.push(mcase(&format!("serial {order:?}"), split(&s, &rows, 5, |i| i / 1_000), Some(s.clone())));
        let to: Vec<usize> = (0..200).map(|_| r.next() as usize % 4).collect();
        all.push(mcase(&format!("dealt {order:?}"), split(&s, &rows, 4, |i| to[i / 25]), Some(s.clone())));
        all.push(mcase(&format!("scattered {order:?}"), split(&s, &rows, 7, |_| r.next() as usize % 7), Some(s.clone())));
        // the last runs of a table a block long, or empty
        all.push(mcase(&format!("small {order:?}"), split(&s, &rows[..131], 4, |i| [0, 0, 0, 2][i % 4]), Some(s)));
    }
    // jsonb columns alone: the schema names no order field, and each run picked its own. Paths that
    // later runs found, in the last fields, which the first runs lack
    for (name, lens) in [("paths apart", [[9, 3], [3, 9], [2, 12]]), ("paths alike", [[5, 5], [5, 5], [5, 5]])] {
        for late in [false, true] {
            let fields = |n: usize| {
                let mut s = Schema::new(SchemaId { base: 4002, paths: n as u32 }, (0..n).map(|_| field()).collect(), vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
                s.order_field = None;
                s
            };
            let mut r = Rng(17);
            let parts = lens
                .iter()
                .enumerate()
                .map(|(k, len)| {
                    let s = fields(if late && k == 0 { 1 } else { 2 });
                    let text = |most: u64, r: &mut Rng| (r.next() % 7 != 0).then(|| (0..r.next() % (2 * most)).map(|_| format!("w{}", r.next() % 40)).collect::<Vec<_>>().join(" "));
                    let from = (r.next() % 2) * 100_000; // a parallel build's: ids of two scans, not in the runs' order
                    let ids = from + k as u64 * 3_000..from + k as u64 * 3_000 + 2_000;
                    input(Some(&s), ids, 3 + k as u64, |id, r| ((0..s.fields.len()).map(|f| text(len[f], r)).collect(), vec![Value::Keyword(format!("k{}", id % 300).into_bytes().into())])).part
                })
                .collect();
            all.push(mcase(&format!("{name}, late {late}"), parts, Some(fields(2))));
        }
    }
    // no text field: rows by id, out of order between the runs
    let mut s = Schema::new(SchemaId { base: 4003, paths: 0 }, vec![], vec![ColumnSpec::new(ColumnKind::Int, false), ColumnSpec::new(ColumnKind::Keyword, false)]);
    s.order_field = None;
    let rows = random_rows(88, &s, 3_000);
    all.push(mcase("no text", split(&s, &rows, 3, |i| i / 90 % 3), Some(s)));
    // rows as added
    let added = |ids: std::ops::Range<u64>| added(ids, |id| format!("a{} b{} c", id % 7, id % 300));
    all.push(mcase("as added", vec![added(500..900), added(0..450), added(900..901)], None));
    all.push(mcase("one run", vec![added(0..450)], None));
    // ids past 32 bits in one run only, and a length past 16 in another
    let long = |id: u64, _: &mut Rng| (vec![Some(if id == 7 { words(70_000, |k| format!("d{}", k % 900)) } else { format!("d{} e", id % 60) })], vec![]);
    all.push(mcase("one wide run", vec![input(None, 0..300, 1, long).part, input(None, (1 << 40)..(1 << 40) + 300, 1, |id, _| (vec![Some(format!("d{}", id % 9))], vec![])).part], None));
    // terms in every form, their rows and tfs in runs of one another
    all.push(mcase("forms", (0..3).map(|k| input(None, k * 20_000..(k + 1) * 20_000, 40 + k, forms).part).collect(), None));
    all
}

/// A row whose terms are in from one row in ten thousand to all of them, with tfs from 1 past 255.
pub(super) fn forms(id: u64, r: &mut Rng) -> (Vec<Option<String>>, Vec<Value<'static>>) {
    let mut t = String::from("all");
    for (k, one_in) in [2u64, 3, 5, 9, 17, 40, 100, 400, 2_000, 10_000].into_iter().enumerate() {
        if r.next() % one_in == 0 {
            let tf = match r.next() % 40 {
                0 => 4 + r.next() % 20,
                1 if k % 2 == 0 => 250 + r.next() % 20,
                x if x < 9 => 2 + x % 2,
                _ => 1,
            };
            (0..tf).for_each(|i| t.push_str(&format!(" f{k}{}", if i % 3 == 2 { " x" } else { "" })));
        }
    }
    // stretches of rows a term has all to itself
    if id / 500 % 7 == 3 {
        t.push_str(" stretch stretch");
    }
    (vec![Some(t)], vec![])
}

/// The frozen cases without exclusions, and the builds'.
fn all_cases() -> Vec<MCase> {
    w0_cases().into_iter().chain(r14_cases()).filter(|c| c.parts.iter().all(|p| p.exclusion.is_none())).chain(build_cases()).collect()
}

/// The least a merge of `c` holds, whatever its budget, as `BuildMerge::memory` documents it. The
/// longest term is `term` bytes long.
fn floor(c: &MCase, term: usize) -> usize {
    let runs = runs(&c.parts);
    let mut tables: Vec<usize> = runs.iter().map(|r| Segment::metadata_bytes((**r).as_ref()).unwrap() as usize).collect();
    tables.sort_unstable_by(|a, b| b.cmp(a));
    let keywords = c.schema.as_ref().is_some_and(|s| s.columns.iter().any(|c| c.kind == ColumnKind::Keyword));
    // the header: 64 bytes, 64 a field, 8 a column and 32 a section, which its first count says
    let want = one_build(c);
    let u = |at: usize, n: usize| want[at..at + n].iter().rev().fold(0usize, |v, &b| v << 8 | b as usize);
    let header = 64 + 64 * u(52, 2) + 8 * u(54, 2) + 32 * u(12, 4) + 8;
    (256 << 10) + 3 * header + tables.iter().take(2).map(|t| t + 2 * term.max(4 << 10) + (4 << 10)).sum::<usize>() + (256 << 10) * keywords as usize
}

/// Merges `c` in `memory` and returns the output, the most heap the merge held as the allocator
/// counts it, and how many merges came before the last. The output is a file, not the heap's.
fn measured(c: &MCase, memory: usize) -> (Vec<u8>, usize, usize) {
    let files = Files::new("measured");
    let merge = build_merge(c).memory(memory);
    let mut out = files.create().unwrap();
    let b = base();
    merge.write_to(&files, &mut out).unwrap_or_else(|e| panic!("{} in {memory}: {e}", c.name));
    let peak = peaks(&b).total;
    // what it charged is what it held, but for the allocations a line can't size: errors, boxes, a
    // section's few words
    let held = BUILD_MERGE_HELD.load(Relaxed);
    assert!(peak <= held + (8 << 10), "{} in {memory}: held {peak}, charged {held}", c.name);
    let got = (*out.map().unwrap()).as_ref().to_vec();
    (got, peak, BUILD_MERGE_PASSES.load(Relaxed))
}

#[test]
fn streamed_merge_is_w0() {
    let _g = serial();
    for c in all_cases() {
        let want = one_build(&c);
        for memory in [64 << 20, 1 << 20, 0] {
            assert_same(&format!("{} in {memory}", c.name), &streamed(&c, memory), &want);
        }
    }
}

/// A build's rows go by length and id, and without a text field by id, whoever built its runs: one whose
/// builder wasn't asked for that (`Builder::as_one_build`) has equal lengths, or all rows, as they were
/// added. Here ids come out of order, as from a table's reused pages.
#[test]
fn runs_of_any_builder_merge_by_id() {
    let _g = serial();
    let mut no_text = Schema::new(SchemaId { base: 4004, paths: 0 }, vec![], vec![ColumnSpec::new(ColumnKind::Int, false)]);
    no_text.order_field = None;
    for (name, s) in [("text", everything(Some(0))), ("no order field", everything(None)), ("no text", no_text)] {
        let mut rows = random_rows(35, &s, 3_000);
        rows.sort_by_key(|r| r.id * 7_919 % 10_007);
        let runs_of = |set: fn(Builder) -> Builder| split_with(set, &s, &rows, 3, |i| i / 40 % 3);
        let (asked, plain) = (mcase(name, runs_of(Builder::as_one_build), Some(s.clone())), mcase(name, runs_of(|b| b), Some(s.clone())));
        assert!(runs(&asked.parts).iter().zip(&runs(&plain.parts)).all(|(a, b)| (**a).as_ref() != (**b).as_ref()), "{name}: the runs' rows go otherwise");
        let want = one_build(&asked);
        for memory in [0, usize::MAX] {
            assert_same(&format!("{name} in {memory}, a build's runs"), &streamed(&asked, memory), &want);
            let mut out = Cursor::new(Vec::new());
            BuildMerge::new(plain.schema.clone(), runs(&plain.parts)).memory(memory).write_to(&Files::new("plain"), &mut out).unwrap();
            assert_same(&format!("{name} in {memory}, any runs"), &out.into_inner(), &want);
        }
    }
}

/// `n` rows of one field without positions, two words each.
fn short_rows(n: u64) -> MCase {
    let row = |id: u64, r: &mut Rng| (vec![Some(format!("s{} s{}", r.next() % 900, id % 7))], vec![]);
    mcase("short rows", (0..4).map(|k| input(None, k * n / 4..(k + 1) * n / 4, 90 + k, row).part).collect(), None)
}

/// Runs whose merge takes more than any budget here, each in its own way.
fn large_cases() -> Vec<MCase> {
    let mut all = Vec::new();
    let one = |columns: Vec<ColumnSpec>| {
        let mut s = Schema::new(SchemaId { base: 4100, paths: 0 }, vec![plain_field()], columns);
        s.order_field = Some(0);
        s
    };
    let four = |s: Option<&Schema>, n: u64, row: &dyn Fn(u64, &mut Rng) -> (Vec<Option<String>>, Vec<Value<'static>>)| -> Vec<Part> { (0..4).map(|k| input(s, k * n / 4..(k + 1) * n / 4, 80 + k, row).part).collect() };
    all.push(short_rows(600_000));
    // a term in every row, with positions
    all.push(mcase("one term everywhere", four(None, 200_000, &|id, _| (vec![Some(words(1 + (id % 9) as usize, |_| "all".into()))], vec![])), None));
    // eight fields with positions
    let mut s = Schema::new(SchemaId { base: 4101, paths: 0 }, (0..8).map(|_| field()).collect(), vec![]);
    s.order_field = Some(3);
    all.push(mcase("eight fields", four(Some(&s), 30_000, &|_, r| ((0..8).map(|f| Some(text(r, 3_000, ["a", "b", "c", "d", "e", "f", "g", "h"][f]))).collect(), vec![])), Some(s.clone())));
    // keywords all different, which runs keep plain, and keywords in a dictionary as large
    let keyword = |multi: bool| ColumnSpec::new(ColumnKind::Keyword, multi);
    let s = one(vec![keyword(false), keyword(false), keyword(true)]);
    let word = |s: String| Value::Keyword(s.into_bytes().into());
    all.push(mcase("keywords", four(Some(&s), 150_000, &move |id, r| {
        let x = r.next();
        (vec![Some("k".into())], vec![word(format!("{x:016x}/{id}")), word(format!("customer/{:07}", x % 60_000)), Value::Multi((0..x % 4).map(|i| word(format!("tag{}", (x >> (9 * i)) % 50_000))).collect::<Vec<_>>().into())])
    }), Some(s)));
    // keywords runs keep plain, 160,000 of them each
    let s = one(vec![keyword(true)]);
    all.push(mcase("plain keywords", four(Some(&s), 240_000, &|id, _| (vec![Some("p".into())], vec![plain_tags(id, 60_000, 50_000)])), Some(s)));
    assert_eq!(encodings(&all[all.len() - 1].parts, 0), [1; 4]);
    // 200 columns
    let s = one((0..200).map(|c| ColumnSpec::new([ColumnKind::Int, ColumnKind::Float, ColumnKind::Bool, ColumnKind::Keyword][c % 4].clone(), c % 8 > 3)).collect());
    all.push(mcase("200 columns", four(Some(&s), 20_000, &|id, r| {
        let one = |c: usize, x: u64| match c % 4 {
            0 => Value::Int(x as i64),
            1 => Value::Float(x as f64 / 8.0),
            2 => Value::Bool(x % 2 == 0),
            _ => Value::Keyword(format!("v{}", x % 5_000).into_bytes().into()),
        };
        (vec![Some(format!("c{}", id % 50))], (0..200).map(|c| if c % 8 > 3 { Value::Multi((0..r.next() % 3).map(|_| one(c, r.next() % 100_000)).collect::<Vec<_>>().into()) } else { one(c, r.next() % 100_000) }).collect())
    }), Some(s)));
    // jsonb columns alone, whose runs disagree on the field that orders them
    let s = |paths| Schema::new(SchemaId { base: 4102, paths }, (0..2).map(|_| field()).collect(), vec![]);
    let parts = (0..4u64).map(|k| input(Some(&s(2)), k * 40_000..(k + 1) * 40_000, 95 + k, |_, r| {
        let mut t = |n: u64, p: &str| Some((0..r.next() % n).map(|_| format!("{p}{}", r.next() % 60)).collect::<Vec<_>>().join(" "));
        let (a, b) = if k == 1 { (24, 2) } else { (2, 12) };
        (vec![t(a, "a"), t(b, "b")], vec![])
    }).part).collect();
    all.push(mcase("orders apart", parts, Some(s(2))));
    all
}

/// The merge stays inside its budget, or its floor, and spills what doesn't fit; its output is
/// still the same bytes.
#[test]
fn streamed_merge_heap_within_budget() {
    let _g = serial();
    for c in large_cases() {
        let want = one_build(&c);
        for memory in [0, 512 << 10, 1 << 20, 4 << 20, 32 << 20] {
            let (got, peak, _) = measured(&c, memory);
            assert_same(&format!("{} in {memory}", c.name), &got, &want);
            let floor = floor(&c, 1 << 10);
            assert!(peak <= memory.max(floor), "{}: held {peak} bytes of {memory}, floor {floor}", c.name);
        }
    }
}

/// The frozen and the small cases hold no more than their budget or floor either, whatever their
/// terms, rows and keywords.
#[test]
fn streamed_merge_floor() {
    let _g = serial();
    for c in all_cases() {
        let floor = floor(&c, if c.name == "long_key_max" { 66 << 10 } else { 1 << 10 });
        for memory in [0, 512 << 10, 2 << 20] {
            let (_, peak, _) = measured(&c, memory);
            assert!(peak <= memory.max(floor), "{}: held {peak} bytes of {memory}, floor {floor}", c.name);
        }
    }
}

/// One row's positions of one term are no part of the floor: a text that repeats a word, whose
/// positions alone pass the budget, beside rows whose arrays fill it; and words in one row or two of
/// all, whose positions are in the lexicon, for which a run's longest term isn't mistaken.
#[test]
fn streamed_merge_of_long_texts() {
    let _g = serial();
    for (rows, word, times, budgets) in [(80, "z", 300_000, &[0, 1 << 20][..]), (80, "rare", 300_000, &[0, 1 << 20]), (1_000_000, "z", 14_000_000, &[64 << 20])] {
        let row = |id: u64| if id % (rows / 2) == 2 { format!("{word} ").repeat(times) } else { "z y".into() };
        let c = mcase(&format!("{rows} rows, {word} {times} times in two"), vec![added(0..rows / 2, row), added(rows / 2..rows, row)], None);
        let (want, floor) = (one_build(&c), floor(&c, 1 << 10));
        for &memory in budgets {
            let (got, peak, _) = measured(&c, memory);
            assert_same(&c.name, &got, &want);
            assert!(peak <= memory.max(floor), "{}: held {peak} bytes of {memory}, floor {floor}", c.name);
        }
    }
}

/// Runs whose headers alone take what a budget has leave the write buffers no more than the floor's 256
/// KiB: 40 fields with a long list of stopwords each, twice, which every run's settings hold, and one more
/// that no run has, whose text goes to the output without being held.
#[test]
fn streamed_merge_of_long_settings() {
    let _g = serial();
    let words: Vec<String> = (0..7_000).map(|i| format!("s{i}")).collect();
    let mut f = plain_field();
    f.analyzer = format!("whitespace stoplist={}", words.join("%20")).parse().unwrap();
    f.search_analyzer = Some(f.analyzer.clone());
    let schema = |n: usize| {
        let mut s = Schema::new(SchemaId { base: 4400, paths: n as u32 }, vec![f.clone(); n], vec![]);
        s.order_field = Some(0);
        s
    };
    let row = |id: u64, _: &mut Rng| ((0..40).map(|f| (f == 0).then(|| format!("w{} w{}", id % 700, id % 11))).collect(), vec![]);
    let c = mcase("long settings", (0..2).map(|k| input(Some(&schema(40)), k * 9_000..(k + 1) * 9_000, 3 + k, row).part).collect(), Some(schema(41)));
    let (want, floor) = (one_build(&c), floor(&c, 1 << 10));
    assert!(floor > 4 << 20, "{floor} bytes of settings and the rest");
    for memory in [0, floor - (64 << 10), floor + (64 << 10), 2 * floor] {
        let (got, peak, _) = measured(&c, memory);
        assert_same(&format!("long settings in {memory}"), &got, &want);
        assert!(peak <= memory.max(floor), "held {peak} bytes of {memory}, floor {floor}");
    }
}

/// More runs than the budget opens at once are merged in passes, neighbours first, into the same
/// bytes; the files of each pass are gone once they are merged.
#[test]
fn streamed_merge_in_passes() {
    let _g = serial();
    let s = everything(Some(0));
    let rows = random_rows(33, &s, 6_000);
    let mut r = Rng(8);
    let to: Vec<usize> = (0..1_200).map(|_| r.next() as usize % 300).collect();
    let c = mcase("300 runs", split(&s, &rows, 300, |i| to[i / 5]), Some(s));
    let want = one_build(&c);
    let mut last = 0;
    for memory in [usize::MAX, 32 << 20, 1 << 20, 0] {
        let (got, peak, passes) = measured(&c, memory);
        assert_same(&format!("300 runs in {memory}"), &got, &want);
        assert!(peak <= memory.max(floor(&c, 1 << 10)), "held {peak} bytes of {memory}, floor {}", floor(&c, 1 << 10));
        assert!(passes >= last, "{passes} merges before the last one in {memory}, {last} in more");
        last = passes;
    }
    assert_eq!(last, 298, "two runs at a time");
    // rows as added, which only their runs' order numbers
    let c = mcase("40 runs as added", (0..40).map(|k| added(k * 30..(k + 1) * 30, |id| format!("a{} b", id % 7))).collect(), None);
    let (got, _, passes) = measured(&c, 0);
    assert_same("40 runs as added", &got, &one_build(&c));
    assert_eq!(passes, 38);
    // eight at a time: a run takes this much
    let short = |id: u64, _: &mut Rng| (vec![Some(format!("p{} q", id % 90))], vec![]);
    let c = mcase("500 runs", (0..500).map(|k| input(None, k * 20..(k + 1) * 20, k, short).part).collect(), None);
    let each = Segment::metadata_bytes((*runs(&c.parts)[0]).as_ref()).unwrap() as usize + (4 << 10);
    let budget = (2 * 9 * each).max((256 << 10) + 9 * each);
    let (got, peak, passes) = measured(&c, budget);
    assert_same("500 runs", &got, &one_build(&c));
    assert!(peak <= budget, "held {peak} bytes of {budget}");
    assert!((70..=90).contains(&passes), "{passes} merges before the last one: 500 runs, 8 or 9 at a time, take 62 and then 8");
}

/// A merge whose every kind of working file is used, given little memory: runs in another field's
/// order, a term in most rows, keywords runs keep plain, NULL arrays, and more runs than two.
fn spilling() -> MCase {
    let mut s = Schema::new(SchemaId { base: 4300, paths: 0 }, vec![field(), field()], vec![ColumnSpec::new(ColumnKind::Keyword, false), ColumnSpec::new(ColumnKind::Keyword, true), ColumnSpec::new(ColumnKind::Float, true)]);
    s.order_field = None;
    let parts = (0..3u64).map(|k| input(Some(&s), k * 6_000..(k + 1) * 6_000, 60 + k, |id, r| {
        let mut t = |n: u64| (r.next() % 9 > 0).then(|| (0..r.next() % n).map(|i| if i == 0 { "most".into() } else { format!("u{}", r.next() % 500) }).collect::<Vec<_>>().join(" "));
        let (a, b) = if k == 1 { (9, 4) } else { (4, 9) };
        let texts = vec![t(a), t(b)];
        let word = |s: String| Value::Keyword(s.into_bytes().into());
        let tags = plain_tags(id, 6_000, 5_000);
        (texts, vec![word(format!("{:x}", id.wrapping_mul(0x9e37_79b9_7f4a_7c15))), tags, Value::Multi(vec![Value::Float((id % 1_000) as f64 / 4.0)].into())])
    }).part).collect();
    let c = mcase("spilling", parts, Some(s));
    assert_eq!(encodings(&c.parts, 1), [1; 3]);
    c
}

/// Every file call of a merge that spills, failing: an error each time, and no file left.
#[test]
fn scratch_failure_is_an_error() {
    let _g = serial();
    let c = spilling();
    for (short, cut) in [(false, false), (true, false), (false, true)] {
        let files = Files::new("failing");
        files.counts.short.store(short, Relaxed);
        let run = |n: u64| {
            files.counts.calls.store(0, Relaxed);
            files.counts.fail.store(n, Relaxed);
            let r = build_merge(&c).memory(0).write_to(&files, &mut Cursor::new(Vec::new()));
            assert_eq!(files.counts.live.load(Relaxed), 0, "call {n}: files left");
            r
        };
        run(0).unwrap();
        let calls = files.counts.calls.load(Relaxed);
        assert!(files.counts.made.load(Relaxed) > 40 && calls > 150, "{calls} calls for {} files", files.counts.made.load(Relaxed));
        if cut {
            files.counts.cut.store(true, Relaxed);
            assert_eq!(run(0).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            continue;
        }
        // (half a write differs from none only in the file it leaves)
        for n in (1..=calls).step_by(if short { 9 } else { 1 }) {
            let e = run(n).expect_err("a call failed");
            assert_eq!(e.kind(), io::ErrorKind::StorageFull, "call {n} of {calls}: {e}");
        }
        // the output's own file fails the same way
        struct Full(u64);
        impl Write for Full {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                let n = (b.len() as u64).min(self.0);
                self.0 -= n;
                Ok(n as usize)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Seek for Full {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                Ok(0)
            }
        }
        for room in [0, 1, 100_000] {
            assert_eq!(build_merge(&c).memory(0).write_to(&files, &mut Full(room)).unwrap_err().kind(), io::ErrorKind::WriteZero);
        }
        assert_eq!(files.counts.live.load(Relaxed), 0);
    }
}

/// A byte that changes in any working file, a merged segment's of a pass too, or in any section of a
/// run, between its writing and its reading: an error, never a segment, and no file left.
#[test]
fn damaged_file_is_an_error() {
    let _g = serial();
    let c = spilling();
    let files = Files::new("damaged");
    let run = |n: u64| {
        files.counts.maps.store(0, Relaxed);
        files.counts.damage.store(n, Relaxed);
        let r = build_merge(&c).memory(0).write_to(&files, &mut Cursor::new(Vec::new()));
        assert_eq!(files.counts.live.load(Relaxed), 0, "file {n}: files left");
        r
    };
    run(0).unwrap();
    let maps = files.counts.maps.load(Relaxed);
    assert!(maps > 30, "{maps} files");
    let dir = files.dir.display().to_string();
    let missed: Vec<u64> = (1..=maps).filter(|&n| !run(n).is_err_and(|e| e.kind() == io::ErrorKind::InvalidData && e.to_string().contains(&dir))).collect();
    assert!(missed.is_empty(), "of {maps} files, a changed byte of these went unseen, or without the file's name: {missed:?}");
    files.counts.damage.store(0, Relaxed);
    let whole = runs(&c.parts);
    let b: &[u8] = (*whole[1]).as_ref();
    let u = |at: usize, n: usize| b[at..at + n].iter().rev().fold(0usize, |v, &b| v << 8 | b as usize);
    let table = 64 + 64 * u(52, 2) + 8 * u(54, 2);
    let damaged_run = |merge: BuildMerge, what: &str| {
        let r = merge.names((0..).map(|i| format!("<{i}>")).take(c.parts.len())).memory(0).write_to(&files, &mut Cursor::new(Vec::new()));
        let e = r.unwrap_err();
        assert!(e.kind() == io::ErrorKind::InvalidData && e.to_string().contains("<1>"), "{what}: {e}");
    };
    for e in (0..u(12, 4)).map(|i| table + 32 * i).filter(|&e| u(e + 16, 8) > 0) {
        let mut words: Vec<u64> = b.chunks(8).map(|w| u64::from_ne_bytes(w.try_into().unwrap())).collect();
        words[(u(e + 8, 8) + u(e + 16, 8) / 2) / 8] ^= 1 << (8 * ((u(e + 8, 8) + u(e + 16, 8) / 2) % 8));
        let mut runs = runs(&c.parts);
        runs[1] = Arc::new(Aligned(words, b.len()));
        damaged_run(BuildMerge::new(c.schema.clone(), runs), &format!("a changed byte in the section of kind {}", u(e, 2)));
    }
    let mut head: Vec<u64> = b.chunks(8).map(|w| u64::from_ne_bytes(w.try_into().unwrap())).collect();
    head[5] ^= 4;
    let mut runs = runs(&c.parts);
    runs[1] = Arc::new(Aligned(head, b.len()));
    damaged_run(BuildMerge::new(c.schema.clone(), runs), "a changed byte in the header");
}

/// The host's stop, at every one of its calls: `Interrupted`, and no file left; nor where the host
/// raises its own error through the merge, as Postgres does. And it is called often enough.
#[test]
fn streamed_merge_interrupts() {
    let _g = serial();
    let s = everything(None);
    let c = mcase("interrupted", split(&s, &random_rows(3, &s, 900), 3, |i| i % 3), Some(s));
    for memory in [0, usize::MAX] {
        let run = |c: &MCase, stop_at: u64| {
            let files = Files::new("interrupted");
            let calls = Arc::new(AtomicU64::new(0));
            let mine = calls.clone();
            let r = build_merge(c).memory(memory).interrupt(move || mine.fetch_add(1, Relaxed) + 1 == stop_at).write_to(&files, &mut Cursor::new(Vec::new()));
            assert_eq!(files.counts.live.load(Relaxed), 0);
            (r, calls.load(Relaxed))
        };
        let (r, calls) = run(&c, 0);
        r.unwrap();
        for n in 1..=calls {
            assert_eq!(run(&c, n).0.unwrap_err().kind(), io::ErrorKind::Interrupted, "stopped at call {n} of {calls}");
            if n % 7 == 0 {
                let files = Files::new("raised");
                let left = AtomicU64::new(n);
                let merge = build_merge(&c).memory(memory).interrupt(move || {
                    if left.fetch_sub(1, Relaxed) == 1 {
                        std::panic::resume_unwind(Box::new("canceled"));
                    }
                    false
                });
                let raised = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| merge.write_to(&files, &mut Cursor::new(Vec::new()))));
                assert_eq!(raised.unwrap_err().downcast_ref(), Some(&"canceled"));
                assert_eq!(files.counts.live.load(Relaxed), 0, "raised at call {n}: files left");
            }
        }
        // a million rows of two terms: read, mapped, numbered and encoded in several passes each
        let long = short_rows(400_000);
        let (r, calls) = run(&long, 0);
        r.unwrap();
        assert!(calls > 12 * 400_000 / 65_536, "{calls} calls");
    }
}

/// Every array of a merge refused by the allocator, one at a time: an error, and no file left.
#[test]
fn refused_memory_is_an_error() {
    let _g = serial();
    let mut c = all_sites();
    c.parts.iter_mut().for_each(|p| p.exclusion = None);
    for memory in [0, usize::MAX] {
        let mut n = 0;
        loop {
            n += 1;
            let files = Files::new("refused");
            let merge = build_merge(&c).memory(memory);
            let mut out = files.create().unwrap();
            REFUSE_MIN.store(1, Relaxed);
            REFUSE_NTH.store(n, Relaxed);
            REFUSE_SEEN.store(0, Relaxed);
            REFUSED.store(false, Relaxed);
            REFUSE_SITE.store(BUILD_MERGE_SITE as usize, Relaxed);
            let r = merge.write_to(&files, &mut out);
            REFUSE_SITE.store(0, Relaxed);
            drop(out);
            assert_eq!(files.counts.live.load(Relaxed), 0, "refused {n}: files left");
            if !REFUSED.load(Relaxed) {
                r.unwrap();
                break;
            }
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::OutOfMemory, "refused allocation {n}");
        }
        assert!(n > 50, "{n} arrays");
    }
}

/// What `Merge::write_to` refuses, this merge does; and a run that goes by length in a build that keeps its
/// rows as they came, and a tuning that isn't one.
#[test]
fn streamed_merge_refuses_what_w0_does() {
    let _g = serial();
    let one = |f: &dyn Fn(&mut Schema)| {
        let mut s = schema(4200, 0, 1, columns("i".chars()));
        f(&mut s);
        input(Some(&s), 0..10, 1, |id, _| (vec![Some("a".into())], vec![if s.columns[0].kind == ColumnKind::Int { Value::Int(id as i64) } else { Value::Null }])).part
    };
    let s = schema(4200, 0, 1, columns("i".chars()));
    let a = || one(&|_| {});
    let cases: Vec<(&str, Vec<Part>)> = vec![
        ("k1", vec![a(), one(&|s| s.fields[0].params.k1 = 2.0)]),
        ("positions", vec![a(), one(&|s| s.fields[0].positions = false)]),
        ("a column's kind", vec![a(), one(&|s| s.columns = columns("k".chars()))]),
        ("another schema", vec![a(), one(&|s| s.id.base = 9)]),
    ];
    for (name, parts) in cases {
        let want = Merge::in_schema(Arc::new(s.clone()), parts.clone()).and_then(|m| m.write_to(&mut Vec::new())).unwrap_err();
        let got = BuildMerge::new(Some(Arc::new(s.clone())), runs(&parts)).write_to(&Files::new("refusing"), &mut Cursor::new(Vec::new())).unwrap_err();
        assert_eq!((got.kind(), refusal(&got), got.to_string()), (want.kind(), refusal(&want), want.to_string()), "{name}");
    }
    let merge = || BuildMerge::new(Some(Arc::new(s.clone())), runs(&[a()]));
    let e = merge().tuning("order=added").unwrap().write_to(&Files::new("by length"), &mut Cursor::new(Vec::new())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
    assert!(merge().tuning("order=other").is_err());
    let e = BuildMerge::new(None, vec![Arc::new(Aligned(vec![7; 64], 512))]).write_to(&Files::new("garbage"), &mut Cursor::new(Vec::new())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
}

/// A build of no rows, and runs of none, are the schema's segment.
#[test]
fn merge_of_no_rows_is_w0() {
    let _g = serial();
    let s = everything(None);
    for k in [0, 1, 3] {
        let c = mcase(&format!("{k} empty runs"), split(&s, &[], k, |_| 0), Some(s.clone()));
        assert_same(&c.name, &streamed(&c, usize::MAX), &one_build(&c));
    }
}
