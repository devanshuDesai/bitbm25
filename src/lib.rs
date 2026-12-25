//! bitbm25: exact BM25 top-k, match counts and unscored match sets over immutable segments.
//!
//! A segment (`seg`) groups its rows into 64-row blocks and stores each term's rows in one of four
//! forms: one or two rows inline in the lexicon, Elias-Fano, a bitmap word per block, or two levels
//! of bytes. Term frequencies and row lengths are exact. Scores are computed at query time from them
//! and the current collection statistics (row count, document frequency, average length), so
//! nothing stored goes stale when those change.
//!
//! Segments order their rows by length by default, so the most a term can score in a block follows
//! from the largest tf it has there and the length of the block's shortest row. Terms in a quarter
//! of the blocks or more also store that bound, a byte per block; other Elias-Fano terms a byte per
//! stretch of their rows (see `seg`).
//!
//! Queries (`scan`) sum those bounds per block, skip blocks that can't reach the current k-th score,
//! and inside the others score only the rows whose own bound can. AND is `&` on row masks, OR is `|`,
//! a count is a popcount. Results are exact: equal to scoring every match.
//!
//! On disk a segment is its arrays as they are in memory, after a header (see the comment above
//! `seg::TABLE_AT`), so opening one maps the file (or takes any byte buffer the host holds) and reads
//! nothing else.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::{ControlFlow, Deref, RangeInclusive};
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

mod agg;
mod analysis;
mod analyzed;
mod analyzer;
mod bits;
mod collection;
mod column;
mod exclusion;
mod explain;
mod heap_bound;
mod highlight;
#[doc(hidden)]
#[cfg(feature = "lab")]
pub mod lab;
#[cfg(any(test, feature = "oracle"))]
pub mod oracle;
/// Negative controls (R30; feature `negative_control`, tests only): a named charge or term left out
/// of a prepared merge's production estimate, so a test sees its check fail without it.
#[cfg(feature = "negative_control")]
pub mod negative {
    use std::cell::RefCell;

    thread_local! {
        static DROPPED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    /// Leaves `name` out of every estimate computed on this thread from now: a charge's name as
    /// `estimate_terms` lists it ("E7 columns", "E13 sizing"), or a term's ("E7 payload").
    pub fn drop(name: &'static str) {
        DROPPED.with(|d| d.borrow_mut().push(name));
    }

    /// Nothing left out.
    pub fn clear() {
        DROPPED.with(|d| d.borrow_mut().clear());
    }

    pub(crate) fn kept(name: &str) -> bool {
        DROPPED.with(|d| !d.borrow().contains(&name))
    }
}

/// Whether the estimate keeps `name` (always, without `negative_control`).
#[inline(always)]
pub(crate) fn kept(name: &str) -> bool {
    #[cfg(feature = "negative_control")]
    return negative::kept(name);
    #[cfg(not(feature = "negative_control"))]
    {
        let _ = name;
        true
    }
}
mod merge_search;
mod pred;
mod prepared;
mod msm;
mod query;
mod regexes;
mod rescore;
mod tin;
mod scan;
mod seg;
mod span;
mod synonym;
mod value;
mod walk;
pub use agg::{agg_fits, key_fits, set_percentile_fma, Agg, AggOutput, AggState, BigSum, Group, GroupKey, IntWidth, Sum, TruncUnit};
#[cfg(any(test, feature = "oracle"))]
pub use agg::agg_reference_by;
#[cfg(any(test, feature = "oracle"))]
pub use column::force_plain_columns;
pub use analysis::lang::analysis_language;
/// An analyzer text-form value (`regex=`, `stoplist=`) percent-encoded, for hosts that write text forms.
pub use analysis::form::pct_encode as encode_analyzer_value;
pub use analyzed::{decode_analyzed, AnalyzedSink, BoundedBuf, CheckOnly, RowAnalyzer, RowScratch};
pub use analyzer::{field_terms, row_limits, try_field_tokens, Analyzer, ANALYSIS_VERSION};
pub use collection::Collection;
pub use exclusion::Exclusion;
pub use explain::{explain, label, quote_term, render, ExplainNode, Expansion, Explained, TermInfo};
pub use heap_bound::{table_heap, Budget, Downstream};
pub use highlight::{best_fragment, fragment_html, fragments, highlight, highlights, mark_scores, merge_touching, placed_tokens, render_tags, snippet, top_fragments, FieldHighlighter, Fragment, Highlighter, Highlights, Mark};
pub use merge_search::{MergeSearch, RunMember, Tried};
pub use pred::{ArrayOp, CmpOp, Filter, Pred, RangeOp, RangeTest, SharedThreshold, SortKey, SortTuple, SortValue, Weighting};
pub use query::{Matcher, Query};
pub use rescore::{check_params, LeafExplain, Policy, Rescore, ScoreExplain, TermEdit, TermExplain};
pub use span::{PosFilter, Span};
pub use tin::outline::{outline, Outline, OutlineNode, Word as OutlineWord};
pub use tin::TinqlOptions;
pub use prepared::{Assembled, PreparedMerge, Sized, COPY_CHUNK, MERGE_FIXED};
pub use seg::{BuildOptions, Builder, Segment, SegmentInfo};
/// The most bytes this process's scratch files held at once since the last call: a merge's
/// temporary files, counted as they are written (feature `measure`, a host's measurement builds).
#[cfg(feature = "measure")]
#[doc(hidden)]
pub use seg::take_scratch_peak;
/// Installs the function told every change in the bytes scratch files hold (feature `measure`): `f(delta)`,
/// positive as a file grows and negative as a directory's count is released, prepared and W0 merges
/// alike, on whatever thread makes the change. Once per process; a host's server-wide meter sums it.
#[cfg(feature = "measure")]
#[doc(hidden)]
pub use seg::set_scratch_observer;
pub use synonym::{check_synonym_rule, expand_synonyms, SynonymMode};
pub use value::{ColumnKind, ColumnSpec, Decimal, Diagnostic, FieldSpec, PositionGaps, RangeFlags, RangeValue, Schema, SchemaId, TextValue, Truth, Value};
pub(crate) use seg::{Index, Order};

use scan::{QTerm, Seg, Sink};
#[cfg(test)]
use seg::SHIFT;

/// BM25's k1 and b. Chosen per index when it is built and written in each segment; every segment a
/// query reads must share them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    pub k1: f64,
    pub b: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params { k1: 1.2, b: 0.75 }
    }
}

impl Params {
    /// k1 in [0, 1000], b in [0, 1]: the range BM25 is used in, with room to spare.
    fn valid(self) -> bool {
        (0.0..=1000.0).contains(&self.k1) && (0.0..=1.0).contains(&self.b)
    }
}

// Files hold arrays in native layout, which is little-endian with a 64-bit usize everywhere this
// is meant to run; anything else would need byte swapping on load.
const _: () = assert!(cfg!(target_endian = "little") && usize::BITS == 64);

/// Collection statistics and the values derived from them. Queries over several segments use
/// statistics over all of them; postings never change.
#[derive(Clone)]
struct Stats {
    total_len: u64,
    n: f64,
    params: Params,
    k1p1: f32, // k1 + 1
    c0: f32,   // k1 * (1 - b)
    c1: f32,   // k1 * b / avgdl
    avgdl: f64,
}

impl Stats {
    fn new(n: usize, total_len: u64, p: Params) -> Self {
        let avgdl = (total_len as f64 / n.max(1) as f64).max(f64::MIN_POSITIVE);
        let (k1p1, c0, c1) = ((p.k1 + 1.0) as f32, (p.k1 * (1.0 - p.b)) as f32, (p.k1 * p.b / avgdl) as f32);
        Stats { total_len, n: n as f64, params: p, k1p1, c0, c1, avgdl }
    }

    fn idf(&self, df: usize) -> f32 {
        let df = df as f64;
        (1.0 + (self.n - df + 0.5) / (df + 0.5)).ln() as f32
    }
}

/// Types whose every bit pattern is a valid value, so a file's bytes can be read as them.
/// # Safety
/// Implement only for such types.
unsafe trait Plain: Copy {}
unsafe impl Plain for u8 {}
unsafe impl Plain for u16 {}
unsafe impl Plain for u32 {}
unsafe impl Plain for u64 {}

fn as_bytes<T: Plain>(a: &[T]) -> &[u8] {
    // SAFETY: a Plain slice is initialised memory of exactly this many bytes.
    unsafe { std::slice::from_raw_parts(a.as_ptr().cast(), std::mem::size_of_val(a)) }
}

/// A read-only array: an owned Vec, or a view into a host's buffer (a mapped file, a cache, any
/// bytes). Holding the pointer directly keeps indexing as cheap as a plain slice.
struct Arr<T> {
    ptr: *const T,
    len: usize,
    _owner: Owner<T>,
}

enum Owner<T> {
    Vec(#[allow(dead_code)] Vec<T>), // moving a Vec never moves its buffer, so `ptr` stays valid
    Bytes(#[allow(dead_code)] Buf), // a shared buffer's memory never moves while it is shared
}

// SAFETY: an Arr is never written through, and its owner keeps the memory alive.
unsafe impl<T: Sync> Send for Arr<T> {}
unsafe impl<T: Sync> Sync for Arr<T> {}

impl<T> From<Vec<T>> for Arr<T> {
    fn from(v: Vec<T>) -> Self {
        Arr { ptr: v.as_ptr(), len: v.len(), _owner: Owner::Vec(v) }
    }
}

impl<T> Deref for Arr<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: `ptr` is aligned and valid for `len` elements for as long as `_owner` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

/// Where `replace_file` or `publish` failed: before the rename, which leaves `path` as it was, or
/// after it, with the new file in place but the rename perhaps not durable.
enum Replace {
    Unchanged(io::Error),
    Unsynced(io::Error),
}

impl From<Replace> for io::Error {
    fn from(r: Replace) -> io::Error {
        match r {
            Replace::Unchanged(e) | Replace::Unsynced(e) => e,
        }
    }
}

/// Replaces `path` with what `write` writes, atomically: it goes to `path.tmp`, is synced, then
/// renamed, so a crash leaves the old file or the new one. `path.tmp` is created, so whatever
/// is already there (a link included) is neither followed nor overwritten, and the call fails.
/// A failure before the rename removes the `path.tmp` it created.
fn replace_file(path: &Path, write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>) -> Result<(), Replace> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = Path::new(&tmp);
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(tmp).map_err(|e| {
        Replace::Unchanged(match e.kind() {
            io::ErrorKind::AlreadyExists => io::Error::new(e.kind(), format!("{} exists and is not replaced; remove it if a crash left it", tmp.display())),
            _ => e,
        })
    })?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    let written = write(&mut w).and_then(|()| w.into_inner().map_err(|e| e.into_error()));
    let r = written.map_err(Replace::Unchanged).and_then(|f| publish(f, tmp, path));
    if let Err(Replace::Unchanged(_)) = r {
        let _ = std::fs::remove_file(tmp); // made above; if it stays, the next replace fails naming it
    }
    r
}

/// Makes `file`, written at `tmp`, durable as `path`: it is synced, renamed, and the rename synced.
fn publish(file: File, tmp: &Path, path: &Path) -> Result<(), Replace> {
    file.sync_all().map_err(Replace::Unchanged)?;
    #[cfg(test)]
    seam::check(seam::Step::Rename, path).map_err(Replace::Unchanged)?;
    std::fs::rename(tmp, path).map_err(Replace::Unchanged)?;
    sync_parent(path).map_err(Replace::Unsynced)
}

/// Makes `path`'s directory entry (a rename into place, say) durable by syncing its directory.
fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    seam::check(seam::Step::Sync, path)?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => File::open(".")?.sync_all(),
    }
}

/// Test seam: makes the next rename into a path, or the next sync of its directory entry, fail
/// on this thread; and names the files this thread made durable (`publish`, `sync_parent`).
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::RefCell;
    use std::io;
    use std::path::{Path, PathBuf};

    #[derive(Clone, Copy, PartialEq, Debug)]
    pub(crate) enum Step {
        Rename,
        Sync,
    }

    thread_local! {
        static ARMED: RefCell<Option<(Step, PathBuf)>> = const { RefCell::new(None) };
        static REACHED: RefCell<Vec<(Step, PathBuf)>> = const { RefCell::new(Vec::new()) };
    }

    /// The steps this thread reached while `f` ran.
    pub(crate) fn reached(f: impl FnOnce()) -> Vec<(Step, PathBuf)> {
        REACHED.take();
        f();
        REACHED.take()
    }

    pub(crate) fn fail_next(step: Step, path: &Path) {
        ARMED.with(|a| *a.borrow_mut() = Some((step, path.to_path_buf())));
    }

    /// Fails, once, where `fail_next` asked.
    pub(crate) fn check(step: Step, path: &Path) -> io::Result<()> {
        REACHED.with(|r| r.borrow_mut().push((step, path.to_path_buf())));
        match ARMED.with(|a| a.borrow_mut().take_if(|(s, p)| *s == step && p == path)) {
            Some(_) => Err(io::Error::other(format!("injected {step:?} failure for {}", path.display()))),
            None => Ok(()),
        }
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    refused(io::ErrorKind::InvalidData, "index-corrupt", msg, None)
}

/// Work the host stopped (its interrupt check said so).
fn interrupted() -> io::Error {
    refused(io::ErrorKind::Interrupted, "interrupted", "interrupted", None)
}

/// A construct a later parity piece adds (`Unsupported`).
fn not_yet(msg: impl Into<String>) -> io::Error {
    refused(io::ErrorKind::Unsupported, "not-supported-yet", msg, None)
}

fn bad_input(msg: impl Into<String>) -> io::Error {
    refuse("invalid-input", msg)
}

/// A refusal of the host's input (`InvalidInput`) with its stable id.
pub(crate) fn refuse(id: &'static str, msg: impl Into<String>) -> io::Error {
    refused(io::ErrorKind::InvalidInput, id, msg, None)
}

/// An error of `kind` carrying `Diagnostic::Refused`: the id, the construct (also the message),
/// and where in the query text it is.
pub(crate) fn refused(kind: io::ErrorKind, id: &'static str, msg: impl Into<String>, span: Option<std::ops::Range<usize>>) -> io::Error {
    io::Error::new(kind, Diagnostic::Refused { id, construct: msg.into(), span, values: Vec::new() })
}

/// The structured payload of an engine error, for a host filling its own error fields: the
/// stable id, the construct and its span, or the formats of an `Incompatible` segment.
pub fn diagnostic(e: &io::Error) -> Option<&Diagnostic> {
    e.get_ref().and_then(|e| e.downcast_ref())
}

/// A segment's bytes as a host holds them.
type Buf = Arc<dyn AsRef<[u8]> + Send + Sync>;

impl<T: Plain> Arr<T> {
    /// The `bytes` bytes at `off` in `map`, which must be in bounds, aligned and whole elements.
    fn mapped(buf: &Buf, off: u64, bytes: u64) -> io::Result<Self> {
        let map: &[u8] = (**buf).as_ref();
        let (off, bytes) = (off as usize, bytes as usize);
        let size = std::mem::size_of::<T>();
        if off.checked_add(bytes).is_none_or(|end| end > map.len())
            || !(map.as_ptr() as usize + off).is_multiple_of(std::mem::align_of::<T>())
            || bytes % size != 0
        {
            return Err(invalid("section out of bounds or misaligned"));
        }
        // SAFETY: checked above, on this very slice, that the range is inside it and its address is
        // aligned; T is Plain. The owner keeps that memory alive and unchanged (it's only ever
        // borrowed shared).
        let ptr = unsafe { map.as_ptr().add(off) }.cast();
        Ok(Arr { ptr, len: bytes / size, _owner: Owner::Bytes(buf.clone()) })
    }
}

/// A segment as a query sees it, inside the crate: its index, and the rows to leave out as one
/// bit per row (empty if none).
pub(crate) type SegView<'a> = (&'a Index, &'a [u64]);

/// Never stops a scan: for the crate's own callers, which have no interrupt.
const NEVER: &dyn Fn() -> bool = &|| false;

/// Refuses a query the one-leaf paths can't run (spans, unscored patterns, `*`): those run
/// through `Search`, whose general path drives every plan term.
#[cfg(any(test, feature = "lab"))]
fn one_leaf(q: &Query) -> io::Result<()> {
    match q.leaf_path() {
        true => Ok(()),
        false => Err(not_yet("spans, unscored patterns and `*` run through `Search`, not the one-leaf entry points")),
    }
}

/// Exact BM25 top-k over `segs`, the crate's own entry point (`Search::top_k` for hosts).
#[cfg(any(test, feature = "lab"))]
pub(crate) fn top_k(segs: &[SegView], q: &Query, k: usize) -> io::Result<Vec<(u64, f32)>> {
    one_leaf(q)?;
    let q = expand(segs, q)?;
    search(segs, 0, &q, &[], k, true, None, folded(&q.positive_weighted()).as_deref(), NEVER, None, None)
}

/// `top_k` scoring every match instead of stopping early: the same answer, slowly. For checking.
#[cfg(any(test, feature = "lab"))]
pub(crate) fn top_k_exhaustive(segs: &[SegView], q: &Query, k: usize) -> io::Result<Vec<(u64, f32)>> {
    one_leaf(q)?;
    let q = expand(segs, q)?;
    search(segs, 0, &q, &[], k, false, None, folded(&q.positive_weighted()).as_deref(), NEVER, None, None)
}

/// The score every match of `plan` has, when it is one: 0 when no leaf scores (every one BM25
/// with no scoring term), or `c` for one constant leaf (`^=c`) that every match holds (the whole
/// tree, or a top-level AND of it and filters): the oracle's sum of one `c`, rounded once. With
/// whether that one leaf is TRUE on every match.
fn uniform_score(plan: &pred::PredPlan) -> Option<(f32, bool)> {
    if plan.leaves.iter().all(|l| l.weight == Weighting::Bm25 && l.positive.is_empty()) {
        return Some((0.0, false));
    }
    let [pred::LeafPlan { weight: Weighting::Constant(c), .. }] = plan.leaves.as_slice() else { return None };
    let top = match &plan.root {
        pred::PNode::And(kids) => kids.as_slice(),
        root => std::slice::from_ref(root),
    };
    let held = top.iter().any(|n| matches!(n, pred::PNode::Leaf(0))) && top.iter().all(|n| matches!(n, pred::PNode::Leaf(0) | pred::PNode::Filter(_)));
    held.then_some(((0.0 + *c as f64) as f32, true))
}

/// The terms' weights (`positive_weighted`) to fold into idf, in plan order; None when every one is 1.
fn folded(w: &[(&str, f64)]) -> Option<Vec<f32>> {
    w.iter().any(|&(_, w)| w != 1.0).then(|| w.iter().map(|&(_, w)| w as f32).collect())
}

/// Exact number of matching rows.
#[cfg(any(test, feature = "lab"))]
pub(crate) fn count(segs: &[SegView], q: &Query) -> io::Result<u64> {
    one_leaf(q)?;
    count_with(segs, 0, &*expand(segs, q)?, &[], NEVER, None)
}

fn count_with(segs: &[SegView], field: u16, q: &Query, filters: &[Filter], stop: &dyn Fn() -> bool, counters: Option<&scan::Cells>) -> io::Result<u64> {
    let Some((plan, st, sps)) = prepare(segs, field, q, None)? else { return Ok(0) };
    let mut n = 0;
    for (&(idx, del), sp) in segs.iter().zip(&sps).filter(|(_, sp)| sp.live) {
        let placed = scan::SegFilters::new(idx, filters);
        let keep = |b: u32, rows: u64| placed.all_true(idx, b, rows);
        let Some(keep) = scan::segment_keep(idx, filters, &keep) else {
            scan::tally(counters, |c| _ = c.segments_pruned.fetch_add(1, Relaxed));
            continue; // no row passes
        };
        scan::tally(counters, |c| _ = c.segments.fetch_add(1, Relaxed));
        match (&plan.shape, &sp.terms[..]) {
            (Shape::Any, [Some(t)]) if del.is_empty() && keep.is_none() => n += t.p.df as u64, // one term, nothing left out
            _ => scan::run(&Seg { idx, del, st: &st, terms: &sp.terms, n_pos: plan.n_pos, field, keep, stop, multi: None, counters, locs: None }, &plan.shape, &mut Sink::Count(&mut n)),
        }
    }
    Ok(n)
}

/// Calls `f(id)` for every matching row, unscored: segment by segment, in row order.
#[cfg(test)]
pub(crate) fn for_each_match(segs: &[SegView], q: &Query, mut f: impl FnMut(u64)) -> io::Result<()> {
    one_leaf(q)?;
    visit(segs, 0, &*expand(segs, q)?, &[], &mut Sink::Each(&mut f), NEVER, None)
}

/// Runs `sink` over every live segment's matches of `q` (already expanded).
fn visit(segs: &[SegView], field: u16, q: &Query, filters: &[Filter], sink: &mut Sink, stop: &dyn Fn() -> bool, counters: Option<&scan::Cells>) -> io::Result<()> {
    let Some((plan, st, sps)) = prepare(segs, field, q, None)? else { return Ok(()) };
    for (&(idx, del), sp) in segs.iter().zip(&sps).filter(|(_, sp)| sp.live) {
        if stop() {
            break;
        }
        let placed = scan::SegFilters::new(idx, filters);
        let keep = |b: u32, rows: u64| placed.all_true(idx, b, rows);
        let Some(keep) = scan::segment_keep(idx, filters, &keep) else {
            scan::tally(counters, |c| _ = c.segments_pruned.fetch_add(1, Relaxed));
            continue; // no row passes
        };
        scan::tally(counters, |c| _ = c.segments.fetch_add(1, Relaxed));
        scan::run(&Seg { idx, del, st: &st, terms: &sp.terms, n_pos: plan.n_pos, field, keep, stop, multi: None, counters, locs: None }, &plan.shape, sink);
    }
    Ok(())
}

/// One part of what a search reads: a segment, and the rows of it to leave out.
#[non_exhaustive]
#[derive(Clone)]
pub struct Part {
    pub segment: Segment,
    pub exclusion: Option<Exclusion>,
}

impl Part {
    pub fn new(segment: Segment, exclusion: Option<Exclusion>) -> Part {
        Part { segment, exclusion }
    }
}

type Interrupt = Arc<dyn Fn() -> bool + Send + Sync>;

/// A query over a list of parts: what a host searches. It owns what it reads (segments are cheap
/// to clone), so it and its cursor can live in the host's own state. `Clone`, `Send + Sync`.
///
/// Every search follows the contract's scoring rules: statistics (N, each term's df, the average
/// length) count every row of every part, excluded rows included; a row scores the sum over the
/// distinct positive terms it holds of `idf * tf * (k1 + 1) / (tf + k1 * (1 - b + b * len / avglen))`,
/// with `idf = ln(1 + (N - df + 0.5) / (df + 0.5))`; ties go to the lower id; pruning never changes
/// an answer. An id may stand in several parts but must be unexcluded in at most one.
/// Empty lists a search shares instead of allocating its own (`Search` builds one per query).
static NO_FILTERS: std::sync::LazyLock<Arc<[Filter]>> = std::sync::LazyLock::new(|| Arc::new([]));
static NO_KEYS: std::sync::LazyLock<Arc<[SortKey]>> = std::sync::LazyLock::new(|| Arc::new([]));
static NO_COLUMNS: std::sync::LazyLock<Arc<[ColumnSpec]>> = std::sync::LazyLock::new(|| Arc::new([]));

/// `v` as a shared list: `empty`'s when it is empty.
fn shared<T>(v: Vec<T>, empty: &Arc<[T]>) -> Arc<[T]> {
    if v.is_empty() { empty.clone() } else { v.into() }
}

/// A search's general-path plan (`Search::alt`): the tree's own, or for a one-leaf search built
/// when first wanted, so a search that only takes the fast path never plans it.
enum Alt {
    Ready(Arc<pred::PredPlan>),
    /// `pred` None: the one leaf `Search::q` on `Search::field`, as it stands.
    Lazy { pred: Option<Pred>, upper: f64, plan: std::sync::OnceLock<pred::PredPlan> },
}

#[derive(Clone)]
pub struct Search {
    parts: Arc<[Part]>,
    q: Arc<Query>, // its patterns expanded against the parts' terms, once
    field: u16,    // the text field it searches
    tree: Option<Arc<pred::PredPlan>>, // a `Pred` other than one BM25 leaf: the general path
    weights: Option<Arc<[f32]>>,       // the one leaf's boosts, per positive term, folded into idf
    filters: Arc<[Filter]>,            // column filters ANDed with the one leaf (fused)
    collapsed: pred::Collapsed,        // the one leaf stands for several (`pred::collapse`)
    alt: Arc<Alt>,                     // the general path's plan of the same `Pred`, for orders and bounded cursors
    keys: Arc<[SortKey]>,              // the order (empty: score, then id)
    columns: Arc<[ColumnSpec]>,        // the schema's columns, which `order` checks keys against
    stop: Option<Interrupt>,
    ext: Option<Arc<CollectionStats>>, // statistics from outside (`with_stats`)
    contributions: bool,               // a cursor keeps each row's per-leaf contributions (`with_contributions`)
    counters: Option<Arc<scan::Cells>>, // with `with_counters`: shared with its cursor
    rows: bool,                         // its cursor keeps where each hit stands (`with_rows`)
}

/// Where a row stands among a search's parts (`Search::with_rows`, `Search::for_each_at`): its
/// part and its row there, for reading its covered values (`Search::values_at`) or rescoring it
/// from the index (`Rescore::score_at`). Good only with that search, or a clone of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowAt {
    pub(crate) part: u32,
    pub(crate) row: u32,
}

impl RowAt {
    /// This row's place among more parts: a search over the parts from part `first` of them on
    /// (a host searching a collection one part at a time, as a parallel scan's participant does)
    /// placed it; this is where the search over them all places it, for reading or rescoring it
    /// through that search.
    pub fn among(self, first: u32) -> RowAt {
        RowAt { part: first + self.part, row: self.row }
    }
}

/// What a search read, for a host explaining a slow query (`Search::with_counters`): counted per
/// segment and per block, never per row. A block counts once per pass that reads it: scored
/// (its matching rows went to a ranking, a count or a visit; `rows_scored` adds them), skipped by a
/// bound (it held a scoring term, and no row of it could reach the threshold or the sort limit),
/// or skipped by a filter (the column filters left none of its candidate rows). A block with no
/// match counts in none of them.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanCounters {
    /// Segment visits: a pass reading 3 segments adds 3.
    pub segments: u64,
    /// Segments skipped whole because their column filters settle FALSE or UNKNOWN there.
    pub segments_pruned: u64,
    pub blocks_scored: u64,
    pub blocks_skipped_by_bound: u64,
    pub blocks_skipped_by_filter: u64,
    pub rows_scored: u64,
    /// Ranked passes: a cursor's refills; 1 for a count, an aggregate or a visit.
    pub searches: u64,
}

/// A covered column's values over one segment (`Segment::column_bounds`): what a host needs to
/// find which key range a segment holds, and what a search settles whole segments by.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnBounds {
    /// The least and greatest non-NULL value in Postgres's order (NaN greatest, keywords by their
    /// bytes; of every element, for an array column). None when no row holds one, and for a
    /// range column, whose summaries hold no order.
    pub min_max: Option<(Value<'static>, Value<'static>)>,
    /// Whether some row is NULL.
    pub nulls: bool,
}

/// `ColumnBounds` borrowed from the segment's bytes (`Segment::column_bounds_in_place`).
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnBoundsRef<'a> {
    pub min_max: Option<(Value<'a>, Value<'a>)>,
    pub nulls: bool,
}

impl Segment {
    /// The bytes this segment was opened from (a mapped file's), shared: they outlive it, for a host
    /// that lets its header go and opens it again. None for a segment built in memory.
    pub fn mapped(&self) -> Option<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        self.index().held()
    }

    /// `column_bounds`, borrowed: read from the block summaries at each call, nothing copied or
    /// kept, for a host that bounds its memory (a keyword can be megabytes long). `stop` is called
    /// every 4,096 blocks: `Interrupted` as soon as it returns true.
    pub fn column_bounds_in_place(&self, col: u16, stop: &dyn Fn() -> bool) -> std::io::Result<ColumnBoundsRef<'_>> {
        let Some(c) = self.index().columns.get(col as usize) else { return Ok(ColumnBoundsRef { min_max: None, nulls: true }) };
        let b = c.bounds_in_place(stop)?;
        Ok(ColumnBoundsRef { min_max: b.min_max, nulls: b.nulls != 0 })
    }

    /// Column `col`'s bounds over this segment, from its block summaries: read on first use and
    /// kept, nothing at open. A column the segment lacks (built before it existed) is NULL in
    /// every row: `{ min_max: None, nulls: true }`.
    pub fn column_bounds(&self, col: u16) -> ColumnBounds {
        match self.index().columns.get(col as usize) {
            None => ColumnBounds { min_max: None, nulls: true },
            Some(c) => {
                let b = c.column_bounds();
                ColumnBounds { min_max: b.min_max.clone(), nulls: b.nulls != 0 }
            }
        }
    }

    /// Filter `f` over every row of this segment, judged from its column's bounds as a search
    /// settles whole segments: `Some(false)` if no row holds it TRUE (a search skips the segment),
    /// `Some(true)` if every row does, `None` if only its blocks can tell. For a host's estimate
    /// of the segments a search reads.
    pub fn filter_truth(&self, f: &Filter) -> Option<bool> {
        scan::segment_truth(self.index(), f)
    }
}

impl Search {
    /// Checks the query and the parts and expands the query's patterns into the parts' terms.
    /// Fails (`InvalidInput`) on a query that fails `Query::check`, patterns past their limits,
    /// parts with different k1/b, or an exclusion of another segment; `Unsupported` for a phrase
    /// over parts without positions.
    ///
    /// Takes a `Pred` (contract v2) or a `Query`, which is `Pred::Leaf` on field 0 scored by BM25.
    pub fn new(parts: Vec<Part>, pred: impl Into<Pred>) -> io::Result<Search> {
        let id = parts.first().map(|p| p.segment.index().meta.schema);
        if let Some(p) = parts.iter().find(|p| Some(p.segment.index().meta.schema) != id) {
            let other = p.segment.index().meta.schema;
            return Err(refuse("schema-mismatch", format!("parts of two schemas ({id:?} and {other:?}) need the index's current one: Search::in_schema")));
        }
        let fields = parts.iter().map(|p| p.segment.index().fields.len()).max().unwrap_or(1);
        let columns: Vec<ColumnSpec> = parts.iter().map(|p| p.segment.index()).max_by_key(|i| i.columns.len()).map_or_else(Vec::new, |i| i.columns.iter().map(|c| c.spec.clone()).collect());
        Search::build(parts, pred.into(), fields, &columns)
    }

    fn build(parts: Vec<Part>, pred: Pred, fields: usize, columns: &[ColumnSpec]) -> io::Result<Search> {
        // before anything walks it: a tree past the limits is refused, and dropped without recursion
        if pred::too_deep(&pred, pred::MAX_PRED_DEPTH) {
            pred::dispose(pred);
            return Err(refuse("query-too-deep", format!("a predicate nested deeper than {} (or a leaf's query deeper than {})", pred::MAX_PRED_DEPTH, crate::query::MAX_DEPTH)));
        }
        if let Some(p) = parts.iter().find(|p| p.exclusion.as_ref().is_some_and(|e| !e.belongs_to(p.segment.index()))) {
            return Err(refuse("exclusion-foreign", format!("a part's exclusion belongs to another segment than its own ({} rows)", p.segment.index().rows())));
        }
        let views = views(&parts);
        let rows: usize = views.iter().map(|(s, _)| s.rows()).sum();
        // a field's k1 + 1, the most a term's tf part scores
        let k1p1 = |f: u16| views.iter().find_map(|(s, _)| s.fields.get(f as usize)).map_or(2.2, |fd| fd.stats.params.k1 + 1.0);
        let original = pred::simplify(pred);
        // leaves on one field under one AND or OR: one leaf, the fast path, when that is exact
        // (only an AND or OR can fold: anything else goes on as it is, not copied)
        let (simple, collapsed, original) = match original {
            Pred::And(_) | Pred::Or(_) => match pred::collapse(original.clone()) {
                // folded one level deeper than the limit: run it unfolded
                (Pred::Leaf { query, .. }, c) if c != pred::Collapsed::No && query.check().is_err() => (original, pred::Collapsed::No, None),
                (folded, pred::Collapsed::No) => (folded, pred::Collapsed::No, None),
                (folded, c) => (folded, c, Some(original)),
            },
            p => (p, pred::Collapsed::No, None),
        };
        let original = || original.clone().expect("kept where it folded");
        // one BM25 leaf ANDed with column filters: the leaf's path, the filters fused in
        let (simple, filters): (Pred, Vec<Filter>) = match simple {
            Pred::And(ps) if ps.iter().filter(|p| matches!(p, Pred::Leaf { weight: Weighting::Bm25, .. })).count() == 1 && ps.iter().all(|p| matches!(p, Pred::Leaf { weight: Weighting::Bm25, .. } | Pred::Filter(_))) => {
                let (leaf, fs): (Vec<Pred>, Vec<Pred>) = ps.into_iter().partition(|p| matches!(p, Pred::Leaf { .. }));
                let Pred::And(fs) = planned(&views, Pred::And(fs), fields, columns)? else { unreachable!("an AND stays one") }; // the filters' checks
                let fs = fs.into_iter().map(|p| match p { Pred::Filter(f) => f, _ => unreachable!("partitioned") }).collect();
                (leaf.into_iter().next().expect("one leaf"), fs)
            }
            p => (p, Vec::new()),
        };
        let tree = match simple {
            // one BM25 leaf whose boosts (if any) fold into idf: today's path
            Pred::Leaf { field, query, weight: Weighting::Bm25 } if (field as usize) < fields && query.leaf_path() => {
                // an error names its leaf: the only one, or (several folded into one) the one the
                // general path's planning finds
                let leaf_err = |e: io::Error| match collapsed {
                    pred::Collapsed::No => in_leaf(e, 0),
                    _ => planned(&views, original(), fields, columns).err().unwrap_or(e),
                };
                let q = expand_in(&views, field, &query).map_err(leaf_err)?.into_owned();
                let w = q.positive_weighted();
                if !w.is_empty() && w.iter().all(|&(_, w)| (2f64.powi(-20)..=2f64.powi(20)).contains(&w)) {
                    let weights = folded(&w).map(Arc::from);
                    let (hi, lo) = leaf_range(&w, score_idf(rows) * k1p1(field));
                    let upper = range_ok(hi, lo)?.0; // filters add nothing to it
                    drop(w);
                    // the boosts are in `weights`; the plan's shape sees what they boost
                    let (inner, boosted) = match q {
                        Query::Boost(..) => {
                            let mut inner = &q;
                            while let Query::Boost(b, _) = inner {
                                inner = b;
                            }
                            (inner.clone(), Some(q))
                        }
                        q => (q, None),
                    };
                    validate(&views, field, &inner).map_err(leaf_err)?;
                    // the general path's plan (built when first wanted): of the tree as given, whose
                    // leaves `Cursor::leaves` numbers; None: the leaf as it stands
                    let leaf = |q: Query| Pred::Leaf { field, query: q, weight: Weighting::Bm25 };
                    let (leaf, upper) = match (collapsed, boosted, filters.is_empty()) {
                        (pred::Collapsed::No, None, true) => (None, upper),
                        (pred::Collapsed::No, boosted, _) => {
                            let leaf = leaf(boosted.unwrap_or_else(|| inner.clone()));
                            (Some(if filters.is_empty() { leaf } else { Pred::And(std::iter::once(leaf).chain(filters.iter().cloned().map(Pred::Filter)).collect()) }), upper)
                        }
                        _ => {
                            let tree = planned(&views, original(), fields, columns)?;
                            let upper = score_range(&tree, rows, &k1p1)?.0;
                            (Some(tree), upper)
                        }
                    };
                    let alt = Alt::Lazy { pred: leaf, upper, plan: std::sync::OnceLock::new() };
                    return Ok(Search { parts: parts.into(), q: Arc::new(inner), field, tree: None, weights, filters: shared(filters, &NO_FILTERS), collapsed, alt: Arc::new(alt), keys: NO_KEYS.clone(), columns: shared(columns.to_vec(), &NO_COLUMNS), stop: None, ext: None, contributions: false, counters: None, rows: false });
                }
                let leaf = if collapsed == pred::Collapsed::No { Pred::Leaf { field, query, weight: Weighting::Bm25 } } else { original() };
                if filters.is_empty() { leaf } else { Pred::And(std::iter::once(leaf).chain(filters.iter().cloned().map(Pred::Filter)).collect()) }
            }
            tree if filters.is_empty() => tree,
            tree => Pred::And(std::iter::once(tree).chain(filters.iter().cloned().map(Pred::Filter)).collect()),
        };
        // the general path: every leaf's patterns expanded against its field, every filter
        // checked against its column, the score range checked
        let tree = planned(&views, tree, fields, columns)?;
        let (upper, _) = score_range(&tree, rows, &k1p1)?;
        let mut plan = pred::PredPlan::new(&tree);
        plan.upper = upper;
        let plan = Arc::new(plan);
        Ok(Search { parts: parts.into(), q: Arc::new(Query::Or(vec![])), field: 0, tree: Some(plan.clone()), weights: None, filters: NO_FILTERS.clone(), collapsed: pred::Collapsed::No, alt: Arc::new(Alt::Ready(plan)), keys: NO_KEYS.clone(), columns: shared(columns.to_vec(), &NO_COLUMNS), stop: None, ext: None, contributions: false, counters: None, rows: false })
    }


    /// The general path's plan of this search's `Pred` (built on first use for a one-leaf search).
    fn alt(&self) -> &pred::PredPlan {
        match &*self.alt {
            Alt::Ready(plan) => plan,
            Alt::Lazy { pred, upper, plan } => plan.get_or_init(|| {
                let leaf = || Pred::Leaf { field: self.field, query: (*self.q).clone(), weight: Weighting::Bm25 };
                let mut p = pred::PredPlan::new(pred.as_ref().unwrap_or(&leaf()));
                p.upper = *upper;
                p
            }),
        }
    }

    /// Calls `f` between bounded pieces of work in every call on this search and its cursor, which
    /// then fail with `Interrupted` (returning nothing partial) as soon as it returns true.
    pub fn interrupt(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Search {
        self.stop = Some(Arc::new(f));
        self
    }

    /// This search's statistics (see `CollectionStats`): its parts' rows and total length, and the
    /// df of each term its query scores with, patterns expanded. Excluded rows count, as in every
    /// search.
    pub fn stats(&self) -> io::Result<CollectionStats> {
        let segs = views(&self.parts);
        // (field, its scoring terms) for every leaf that scores by BM25
        let scored: Vec<(u16, Vec<String>)> = match &self.tree {
            None => vec![(self.field, self.q.positive_terms().iter().map(|t| t.to_string()).collect())],
            Some(plan) => plan.leaves.iter().filter(|l| l.weight == Weighting::Bm25).map(|l| (l.field, l.positive.iter().map(|&(j, _)| plan.terms[j].1.clone()).collect())).collect(),
        };
        let mut out = CollectionStats::default();
        for (f, terms) in scored {
            let fs = || segs.iter().filter_map(|(s, _)| s.fields.get(f as usize));
            let st = out.fields.entry(f).or_insert_with(|| FieldStats { rows: fs().map(|f| f.stats.n as u64).sum(), total_len: fs().map(|f| f.stats.total_len).sum(), ..Default::default() });
            for t in terms {
                let df = segs.iter().map(|(s, _)| s.lookup_in(f, t.as_bytes()).map_or(0, |m| m.df as u64)).sum();
                st.df.insert(t, df);
            }
        }
        Ok(out)
    }

    /// Scores with `st` instead of the parts' own statistics: `st` must cover the parts and hold
    /// every term `stats` reports for them (a search fails otherwise).
    pub fn with_stats(mut self, st: CollectionStats) -> Search {
        self.ext = Some(Arc::new(st));
        self
    }

    /// Count what this search and its cursor read (`counters`). Off by default; on, each block
    /// adds to shared counters, and answers are unchanged.
    pub fn with_counters(mut self) -> Search {
        self.counters = Some(Arc::default());
        self
    }

    /// What this search (and its cursor, which shares the counters) has read so far; all zero
    /// without `with_counters`.
    pub fn counters(&self) -> ScanCounters {
        self.counters.as_ref().map_or_else(ScanCounters::default, |c| c.read())
    }

    /// The covered values of the row at `at` in columns `cols`, as they were added; a column the
    /// row's part lacks reads NULL. `at` must come from this search (or a clone of it).
    pub fn values_at(&self, at: RowAt, cols: &[u16]) -> io::Result<Vec<Value<'static>>> {
        let idx = match self.parts.get(at.part as usize) {
            Some(p) if (at.row as usize) < p.segment.index().rows() => p.segment.index(),
            _ => return Err(bad_input(format!("{at:?} is no row of this search's {} parts", self.parts.len()))),
        };
        cols.iter()
            .map(|&c| match c as usize {
                c if c >= self.columns.len() => Err(bad_input(format!("column {c} of a schema of {} columns", self.columns.len()))),
                c => Ok(idx.columns.get(c).map_or(Value::Null, |col| col.value(at.row as usize))),
            })
            .collect()
    }

    /// One ranked pass, count, aggregate or visit begins.
    fn searched(&self) {
        scan::tally(self.counters.as_deref(), |c| {
            c.searches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
    }

    /// Keep, for each row a cursor yields, every contribution of each `Pred::Leaf` in the order
    /// the engine adds them (`Cursor::contributions`), so a host can replay a score across
    /// searches in the oracle's order. Off by default; a search with it ranks on the general path
    /// (query-shape ruling 7).
    pub fn with_contributions(mut self) -> Search {
        self.contributions = true;
        self
    }

    /// Keep, for each row a cursor yields, where it stands among the parts (`Cursor::row`), so a
    /// host can read its covered values (`Cursor::values`) or rescore it from the index
    /// (`Rescore::score_at`). Off by default; on, answers are unchanged, on every ranking path.
    pub fn with_rows(mut self) -> Search {
        self.rows = true;
        self
    }

    /// The same matches, with every term `drop(field, term)` holds weighted 0 in every BM25 leaf
    /// and every bound recomputed, so pruning stays exact (piece 4's elision: `dense_ratio`,
    /// `score_stop_words`). The general path's plan of the search's whole predicate (leaves
    /// numbered as `Cursor::leaves` numbers them); with nothing to drop, the search as it is.
    pub fn without_scoring(self, drop: impl Fn(u16, &str) -> bool) -> Search {
        let base = self.alt();
        let drops = |l: &pred::LeafPlan| l.weight == Weighting::Bm25 && l.positive.iter().any(|&(j, w)| w != 0.0 && drop(l.field, &base.terms[j].1));
        if !base.leaves.iter().any(drops) {
            return self;
        }
        let mut plan = base.clone();
        for l in plan.leaves.iter_mut().filter(|l| l.weight == Weighting::Bm25) {
            for (j, w) in &mut l.positive {
                if drop(l.field, &plan.terms[*j].1) {
                    *w = 0.0;
                }
            }
        }
        let views = views(&self.parts);
        let rows: usize = views.iter().map(|(s, _)| s.rows()).sum();
        let k1p1 = |f: u16| views.iter().find_map(|(s, _)| s.fields.get(f as usize)).map_or(2.2, |fd| fd.stats.params.k1 + 1.0);
        plan.upper = plan_range(&plan.root, &plan, score_idf(rows), &k1p1).0;
        let plan = Arc::new(plan);
        Search { tree: Some(plan.clone()), alt: Arc::new(Alt::Ready(plan)), q: Arc::new(Query::Or(vec![])), field: 0, weights: None, filters: NO_FILTERS.clone(), collapsed: pred::Collapsed::No, ..self }
    }

    fn interrupted(&self) -> bool {
        self.stop.as_ref().is_some_and(|f| f())
    }

    /// The host's interrupt for one call, latched: once it has said true, the call stops and fails,
    /// even if the host's flag goes back to false (an edge-triggered flag), so nothing partial is
    /// ever returned as if whole.
    fn latch(&self) -> Latch<'_> {
        Latch { s: self, hit: std::cell::Cell::new(false) }
    }

    /// The best `k` matches as (id, score): score descending, ties to the lower id.
    pub fn top_k(&self, k: usize) -> io::Result<Vec<(u64, f32)>> {
        self.searched();
        self.ranked(k, true, None, None)
    }

    /// `top_k`, pruned or not, with each hit's leaf results into `truths` (the general path) and
    /// where each row that entered the top k stands into `locs`.
    fn ranked(&self, k: usize, prune: bool, truths: Option<&mut HashMap<u64, Vec<Truth>>>, locs: Option<&mut HashMap<u64, RowAt>>) -> io::Result<Vec<(u64, f32)>> {
        if let Some(ext) = &self.ext {
            check_ext(ext, self.alt(), &views(&self.parts))?;
        }
        if !self.keys.is_empty() {
            return Ok(self.ranked_tuples(k, prune, None, None, truths, None, locs, false)?.into_iter().map(|(t, s)| (t.id, s)).collect());
        }
        let latch = self.latch();
        latch.check()?;
        let stop = || latch.stopped();
        let views = views(&self.parts);
        // the scan records into a cell for the pass, put back after
        let cell = locs.map(|m| (std::cell::RefCell::new(std::mem::take(m)), m));
        let locs = cell.as_ref().map(|(c, _)| c);
        let hits = match &self.tree {
            None => search(&views, self.field, &self.q, &self.filters, k, prune, self.ext.as_deref(), self.weights.as_deref(), &stop, self.counters.as_deref(), locs)?,
            // Every match scores alike (no leaf scores: every one is BM25 with no scoring term,
            // patterns, ranges, `*`; or one constant leaf every match holds), so the best k are
            // the k lowest ids: the matches as counted, the lowest k kept, instead of ranking
            // every block of every expansion term.
            Some(plan) if uniform_score(plan).is_some_and(|(_, held)| held || truths.is_none()) => {
                let (score, _) = uniform_score(plan).expect("checked");
                let mut ids = match locs {
                    None => lowest_ids::<false>(&views, plan, k, &stop, self.counters.as_deref(), None),
                    Some(_) => lowest_ids::<true>(&views, plan, k, &stop, self.counters.as_deref(), locs),
                };
                ids.sort_unstable();
                // (the one constant leaf is TRUE on every match)
                if let Some(t) = truths {
                    t.extend(ids.iter().map(|&id| (id, vec![Truth::True])));
                }
                ids.into_iter().map(|id| (id, score)).collect()
            }
            Some(plan) => {
                let mut top = TopK { k, heap: BinaryHeap::with_capacity(k.saturating_add(1).min(1 << 16)) };
                if k > 0 {
                    search_tree(&views, plan, prune, self.ext.as_deref(), truths, &stop, self.counters.as_deref(), locs, &mut |seg, plan, fields, prune, truths| scan::rank_tree(seg, plan, fields, scan::Ranker::Score(&mut top), prune, truths, None))?;
                }
                top.into_sorted()
            }
        };
        if let Some((c, m)) = cell {
            *m = c.into_inner();
        }
        latch.after().map(|_| hits)
    }

    /// Every match, best first, for as long as the caller reads (a host that drops rows after the
    /// index can't know k up front). It owns its search. Its first refill ranks the best 10.
    pub fn cursor(self) -> Cursor {
        self.cursor_from(10)
    }

    /// `cursor` whose first refill ranks the best `first` rows (at least 1), for a host that
    /// expects to read that many: a LIMIT's k, or `usize::MAX` for every match (one ranking
    /// pass instead of one per refill from 10 up).
    pub fn cursor_from(self, first: usize) -> Cursor {
        let first = first.max(1);
        // contributions are recorded on the general path, which refills by tuple
        let by_tuple = !self.keys.is_empty() || matches!(self.collapsed, pred::Collapsed::Or(_)) || self.contributions;
        Cursor { by_tuple, first, k: if by_tuple { first } else { 0 }, passes: 0, s: self, hits: Vec::new(), pos: 0, done: false, err: None, truths: HashMap::new(), contribs: HashMap::new(), rows: HashMap::new(), last: None, tuples: Vec::new(), last_tuple: None, shared: None, exhausted: false }
    }

    /// `new` under the index's current schema: parts with another base fingerprint or more
    /// discovered paths are refused, and fields and columns a part lacks read as NULL. (`new` uses
    /// the parts' own schema, which must be one.) Every check runs here, at construction.
    pub fn in_schema(schema: Arc<Schema>, parts: Vec<Part>, pred: impl Into<Pred>) -> io::Result<Search> {
        check_schema(&schema, parts.iter().map(|p| p.segment.index()))?;
        Search::build(parts, pred.into(), schema.fields.len(), &schema.columns)
    }

    /// This search in the order of `keys` (at most three), then id ascending, instead of score
    /// descending then id ascending.
    pub fn order(mut self, keys: Vec<SortKey>) -> io::Result<Search> {
        if keys.len() > 3 {
            return Err(refuse("order-too-many-keys", format!("a search sorts by at most 3 keys (then id), not {}", keys.len())));
        }
        let mut seen = BTreeSet::new();
        for k in &keys {
            if let SortKey::Column { col, .. } = *k {
                let spec = self.columns.get(col as usize).ok_or_else(|| refuse("order-unsupported-column", format!("sort column {col} of a schema of {} columns", self.columns.len())))?;
                if spec.multi {
                    return Err(refuse("order-unsupported-column", format!("column {col} ({:?}[]) has no order to sort by", spec.kind)));
                }
                if !seen.insert(col) {
                    return Err(refuse("order-unsupported-column", format!("column {col} is a sort key twice")));
                }
            }
        }
        self.keys = match keys[..] {
            [] | [SortKey::Score] => Arc::new([]),
            _ => keys.into(),
        };
        Ok(self)
    }

    /// Every match in order, for a `LIMIT` of at most `k` rows (LIMIT + OFFSET, or more: the first
    /// refill, as `cursor_from`'s): rows whose best possible sort tuple sorts strictly after
    /// `shared`'s may be skipped. Rows equal to it never are.
    pub fn bounded(self, k: usize, shared: Arc<dyn SharedThreshold>) -> Cursor {
        let mut c = self.cursor();
        (c.k, c.shared, c.by_tuple, c.done) = (k, Some(shared), true, k == 0); // LIMIT 0: nothing
        c
    }

    /// The sort keys rows are ranked by: the order, or score alone.
    fn sort_keys(&self) -> Arc<[SortKey]> {
        if self.keys.is_empty() { Arc::new([SortKey::Score]) } else { self.keys.clone() }
    }

    /// The best `k` rows by full sort tuple, strictly after `after` and none strictly after
    /// `floor`, with their scores (and the general path's leaf results into `truths`, where each
    /// row that entered stands into `locs`).
    #[allow(clippy::too_many_arguments)]
    fn ranked_tuples(&self, k: usize, prune: bool, after: Option<&SortTuple>, floor: Option<&SortTuple>, truths: Option<&mut HashMap<u64, Vec<Truth>>>, mut contribs: Option<&mut HashMap<u64, Vec<Vec<f64>>>>, locs: Option<&mut HashMap<u64, RowAt>>, group: bool) -> io::Result<Vec<(SortTuple, f32)>> {
        if let Some(ext) = &self.ext {
            check_ext(ext, self.alt(), &views(&self.parts))?;
        }
        if k == 0 {
            return Ok(Vec::new());
        }
        let latch = self.latch();
        latch.check()?;
        let mut top = if group { TupleTop::grouped(self.sort_keys(), k) } else { TupleTop::new(self.sort_keys(), k) };
        let cell = locs.map(|m| (std::cell::RefCell::new(std::mem::take(m)), m));
        let views = views(&self.parts);
        search_tree(&views, self.alt(), prune, self.ext.as_deref(), truths, &|| latch.stopped(), self.counters.as_deref(), cell.as_ref().map(|(c, _)| c), &mut |seg, plan, fields, prune, truths| {
            scan::rank_tree(seg, plan, fields, scan::Ranker::Tuples { top: &mut top, after, floor }, prune, truths, contribs.as_deref_mut())
        })?;
        if let Some((c, m)) = cell {
            *m = c.into_inner();
        }
        latch.after()?;
        Ok(top.into_sorted())
    }

    /// Aggregates over the matching, unexcluded rows that `vis` says are visible, grouped by the
    /// values of the `group_by` columns: `aggregate_by` with column keys and no budget.
    pub fn aggregate(&self, aggs: &[Agg], group_by: &[u16], vis: &mut impl Visibility) -> io::Result<AggOutput> {
        let keys: Vec<GroupKey> = group_by.iter().map(|&c| GroupKey::Column(c)).collect();
        self.aggregate_by(aggs, &keys, usize::MAX, vis)
    }

    /// Aggregates over the matching, unexcluded rows that `vis` says are visible, grouped by
    /// `keys` (any number; NULLs group together), every group and state charged against
    /// `budget_bytes`: past it, `agg-memory-exceeded` (`OutOfMemory`) and no output. Rows in
    /// ranges `vis.all_visible` approves use the segment's values; every other candidate goes
    /// through `vis.visible`. Keys are computed only for visible rows, so an expression's error
    /// (`pushed-expression-error`) comes only from a row Postgres would see.
    pub fn aggregate_by(&self, aggs: &[Agg], keys: &[GroupKey], budget_bytes: usize, vis: &mut impl Visibility) -> io::Result<AggOutput> {
        self.searched();
        // before anything walks them: wrappers and FILTER predicates past their limits are refused
        const MAX_WRAP: usize = 64;
        if aggs.iter().any(|a| agg::agg_depth(a) > MAX_WRAP) || keys.iter().any(|k| agg::key_depth(k) > MAX_WRAP) {
            return Err(refuse("query-too-deep", format!("FILTERs or coalesce nested deeper than {MAX_WRAP}")));
        }
        for a in aggs {
            let mut at = a;
            while let Agg::Filtered(inner, p) = at {
                if pred::too_deep(p, pred::MAX_PRED_DEPTH) {
                    return Err(refuse("query-too-deep", format!("a FILTER predicate nested deeper than {}", pred::MAX_PRED_DEPTH)));
                }
                at = inner;
            }
        }
        let spec = |c: u16| self.columns.get(c as usize).ok_or_else(|| bad_input(format!("column {c} of a schema of {} columns", self.columns.len())));
        for a in aggs {
            for c in agg::order_columns(a) {
                if spec(c)?.multi {
                    return Err(not_yet(format!("{a:?} orders by an array column, which runs in the host")));
                }
            }
            if let Some(c) = agg::input(a) {
                let sp = spec(c)?;
                if !agg::agg_fits(a, sp) {
                    return Err(not_yet(format!("{a:?} over column {c} ({:?}{}) runs in the host", sp.kind, if sp.multi { "[]" } else { "" })));
                }
            }
        }
        for k in keys {
            let sp = spec(k.col())?;
            if !agg::key_fits(k, sp) {
                return Err(refuse("group-key-unsupported", format!("group key {k:?} doesn't fit column {}, which is {:?}{}", k.col(), sp.kind, if sp.multi { "[]" } else { "" })));
            }
        }
        let mut groups = agg::Groups::new(aggs.to_vec(), &|c| agg::sum_scale(&self.columns[c as usize].kind), !keys.is_empty(), budget_bytes);
        let views = views(&self.parts);
        let seg_of = |idx: &Index| views.iter().position(|(s, _)| std::ptr::eq(*s, idx)).expect("one of the parts");
        // FILTER predicates: each one's TRUE rows, a bit per row per part, charged to the budget
        let mut preds: Vec<&Pred> = Vec::new();
        let per_agg: Vec<Vec<usize>> = aggs.iter().map(|a| agg::filters(a).into_iter().map(|p| preds.iter().position(|q| *q == p).unwrap_or_else(|| { preds.push(p); preds.len() - 1 })).collect()).collect();
        let mut masks: Vec<Vec<Vec<u64>>> = Vec::with_capacity(preds.len());
        for p in &preds {
            let bytes = views.iter().map(|(s, _)| s.rows().div_ceil(64) * 8).sum::<usize>();
            groups.charge(bytes)?;
            let mut f = Search::build(self.parts.to_vec(), (*p).clone(), u16::MAX as usize + 1, &self.columns)?;
            f.stop = self.stop.clone();
            let mut m: Vec<Vec<u64>> = views.iter().map(|(s, _)| vec![0u64; s.rows().div_ceil(64)]).collect();
            let fl = f.latch();
            f.visit(&views, &mut Sink::Blocks(&mut |idx, b, rows| m[seg_of(idx)][b as usize] |= rows), &|| fl.stopped())?;
            fl.after()?;
            masks.push(m);
        }
        // scores, for a collect ordered by them: one exhaustive ranking of every match
        let mut scores: HashMap<u64, f32> = HashMap::new();
        if aggs.iter().any(|a| agg::orders_by_score(a)) {
            let n = self.count_rows(&mut AllVisible)? as usize;
            groups.charge(n.saturating_mul(32))?;
            scores = self.ranked(n, false, None, None)?.into_iter().collect();
        }
        let failed: std::cell::RefCell<Option<io::Error>> = Default::default();
        let key_buf: std::cell::RefCell<Vec<Value<'static>>> = std::cell::RefCell::new(Vec::with_capacity(keys.len()));
        // keys whose equal values are one value (no -0.0, 1.0 vs 1.00, ...): their canonical bytes
        // stand for them, a dictionary-coded keyword's taken from its code (memoized per part)
        let exact = keys.iter().all(|k| matches!(k, GroupKey::Column(c) if !self.columns[*c as usize].multi && matches!(self.columns[*c as usize].kind, ColumnKind::Int | ColumnKind::Bool | ColumnKind::Uuid | ColumnKind::Date | ColumnKind::Timestamp | ColumnKind::TimestampTz | ColumnKind::Keyword)));
        let dict_keys: Vec<bool> = views.iter().map(|(idx, _)| exact && keys.iter().any(|k| idx.columns.get(k.col() as usize).is_some_and(column::ColumnData::is_dict))).collect(); // per part
        let memo: std::cell::RefCell<Vec<Option<Vec<Option<Box<[u8]>>>>>> = std::cell::RefCell::new(vec![None; views.len() * keys.len()]);
        let key_bytes: std::cell::RefCell<Vec<u8>> = Default::default();
        // encoded scalar columns the aggregates and keys read: each block's codes unpacked at once
        // (its header read once, not per row), `value` reading its rows' codes from them
        let mut coded: Vec<u16> = aggs.iter().filter_map(agg::input).chain(keys.iter().map(GroupKey::col)).collect();
        coded.sort_unstable();
        coded.dedup();
        let unpack = |blk: &mut Vec<(u16, u64, [u64; 64])>, buf: &mut [u64; 64], idx: &Index, b: u32, m: u64| {
            blk.clear();
            for &c in &coded {
                if let Some(ok) = idx.columns.get(c as usize).and_then(|col| col.block_codes(b, m, buf)) {
                    blk.push((c, ok, *buf));
                }
            }
        };
        let (mut blk, mut buf) = (Vec::new(), [0u64; 64]);
        let add = |groups: &mut agg::Groups, idx: &Index, part: usize, row: usize, blk: &[(u16, u64, [u64; 64])]| {
            if failed.borrow().is_some() {
                return;
            }
            let value = |c: u16| match blk.iter().find(|x| x.0 == c) {
                // a row of a block `unpack` read: its code, or NULL
                Some((_, ok, codes)) => match ok >> (row & 63) & 1 {
                    1 => idx.columns[c as usize].code_value(codes[row & 63]),
                    _ => Value::Null,
                },
                None => idx.columns.get(c as usize).map_or(Value::Null, |col| col.value(row)),
            };
            let pass = |i: usize| per_agg[i].iter().all(|&f| masks[f][part][row >> 6] >> (row & 63) & 1 == 1);
            let score = |id: u64| scores.get(&id).copied().unwrap_or(0.0);
            let codes = |c: u16, f: &mut dyn FnMut(Option<u64>)| idx.columns.get(c as usize).and_then(|col| col.dict_codes(row, f));
            let r = if dict_keys[part] {
                let mut bytes = key_bytes.borrow_mut();
                bytes.clear();
                let mut memo = memo.borrow_mut();
                let mut charge = 0usize;
                for (i, k) in keys.iter().enumerate() {
                    let at = bytes.len();
                    if keys.len() > 1 {
                        bytes.extend([0; 4]);
                    }
                    let col = idx.columns.get(k.col() as usize);
                    let mut code = None;
                    let dict = col.is_some_and(column::ColumnData::is_dict) && col.and_then(|c| c.dict_codes(row, &mut |x| code = x)).is_some();
                    match (dict, code) {
                        (true, Some(x)) => {
                            let slot = memo[part * keys.len() + i].get_or_insert_with(Vec::new);
                            if slot.len() <= x as usize {
                                slot.resize(x as usize + 1, None);
                            }
                            let entry = slot[x as usize].get_or_insert_with(|| {
                                let mut b = Vec::new();
                                if !col.expect("a dictionary column").dict_canon(x, &mut b) {
                                    Value::Null.encode(&mut b);
                                }
                                charge += b.len() + 32;
                                b.into_boxed_slice()
                            });
                            bytes.extend_from_slice(entry);
                        }
                        _ => agg::canon_into(&value(k.col()), &mut bytes),
                    }
                    if keys.len() > 1 {
                        let n = (bytes.len() - at - 4) as u32;
                        bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
                    }
                }
                drop(memo);
                let make = || keys.iter().map(|k| value(k.col())).collect::<Vec<_>>();
                groups.charge(charge).and_then(|_| groups.add(idx.id(row), part as u32, agg::KeyIn::Bytes(&bytes, &make), &value, &pass, &score, &codes))
            } else {
                let mut key = key_buf.borrow_mut();
                keys.iter().try_for_each(|k| agg::key_value(k, &value).map(|v| key.push(v))).and_then(|_| groups.add(idx.id(row), part as u32, agg::KeyIn::Values(&mut key), &value, &pass, &score, &codes))
            };
            if let Err(e) = r {
                *failed.borrow_mut() = Some(e);
            }
        };
        let decode = |part: u32, col: u16, k: u64| views.get(part as usize).and_then(|v| v.0.columns.get(col as usize)).map_or(Value::Null, |c| c.dict_value(k));
        let latch = self.latch();
        latch.check()?;
        let stop = || latch.stopped() || failed.borrow().is_some();
        let rows_of = |b: u32, mut m: u64, f: &mut dyn FnMut(usize)| {
            while m != 0 {
                f((b << seg::SHIFT | m.trailing_zeros()) as usize);
                m &= m - 1;
            }
        };
        let done = |groups: agg::Groups| match failed.borrow_mut().take() {
            Some(e) => Err(e),
            None => groups.finish(&decode),
        };
        if vis.sees_everything() {
            self.visit(
                &views,
                &mut Sink::Blocks(&mut |idx, b, m| {
                    let part = seg_of(idx);
                    unpack(&mut blk, &mut buf, idx, b, m);
                    rows_of(b, m, &mut |r| add(&mut groups, idx, part, r, &blk))
                }),
                &stop,
            )?;
            if let Some(e) = failed.borrow_mut().take() {
                return Err(e);
            }
            latch.after()?;
            return done(groups);
        }
        // As `count`: each block with matches is asked about once, over its matching rows' ids;
        // the rows of blocks said true to are used from the segment. Then every other row not in a
        // range said true to goes to `visible`, a bounded chunk at a time, ids ascending.
        let (mut ranges, mut pending) = (Vec::new(), Vec::new());
        self.visit(
            &views,
            &mut Sink::Blocks(&mut |idx, b, m| {
                let (mut lo, mut hi) = (u64::MAX, 0);
                rows_of(b, m, &mut |r| {
                    let id = idx.id(r);
                    (lo, hi) = (lo.min(id), hi.max(id));
                });
                // what is kept for later is charged too (16 bytes a range, 24 a pending block)
                let yes = vis.all_visible(lo..=hi);
                if let Err(e) = groups.charge(if yes { 16 } else { 24 }) {
                    *failed.borrow_mut() = Some(e);
                    return;
                }
                if yes {
                    ranges.push((lo, hi));
                    let part = seg_of(idx);
                    unpack(&mut blk, &mut buf, idx, b, m);
                    rows_of(b, m, &mut |r| add(&mut groups, idx, part, r, &blk));
                } else {
                    pending.push((seg_of(idx), b, m));
                }
            }),
            &stop,
        )?;
        if let Some(e) = failed.borrow_mut().take() {
            return Err(e);
        }
        latch.after()?;
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (lo, hi) in ranges {
            match merged.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        let covered = |id: u64| merged.get(merged.partition_point(|r| r.1 < id)).is_some_and(|r| r.0 <= id);
        // the rows left to ask about, (id, part, row): charged whole, then given their room at once,
        // since a list grown row by row holds up to three times its rows while it is copied
        let left: usize = pending.iter().map(|&(_, _, m)| m.count_ones() as usize).sum();
        groups.charge(24 * left)?;
        let mut rest: Vec<(u64, usize, usize)> = Vec::with_capacity(left);
        for &(s, b, m) in &pending {
            let idx = views[s].0;
            rows_of(b, m, &mut |r| {
                let id = idx.id(r);
                if covered(id) {
                    add(&mut groups, idx, s, r, &[]);
                } else {
                    rest.push((id, s, r));
                }
            });
            if let Some(e) = failed.borrow_mut().take() {
                return Err(e);
            }
        }
        rest.sort_unstable();
        let (mut ids, mut answers) = (Vec::new(), Vec::new());
        for chunk in rest.chunks(1 << 16) {
            latch.check()?;
            ids.clear();
            ids.extend(chunk.iter().map(|x| x.0));
            vis.visible(&ids, &mut answers)?;
            if answers.len() != ids.len() {
                return Err(bad_input("Visibility::visible answered for another number of rows than it was asked"));
            }
            for (&(_, s, r), &yes) in chunk.iter().zip(&answers) {
                if yes {
                    add(&mut groups, views[s].0, s, r, &[]);
                }
            }
            if failed.borrow().is_some() {
                break;
            }
        }
        done(groups)
    }

    /// The matching, unexcluded rows that `vis` says are visible. A matching row whose id lies in
    /// any range `vis.all_visible` said true to during this count is counted without being passed
    /// to `count_visible`; every other one is passed to `count_visible` exactly once, ids ascending
    /// within each call. How rows are grouped into ranges is the engine's business.
    pub fn count(&self, vis: &mut impl Visibility) -> io::Result<u64> {
        self.searched();
        self.count_rows(vis)
    }

    /// `count`, as one part of another call (no search of its own in the counters).
    fn count_rows<V: Visibility>(&self, vis: &mut V) -> io::Result<u64> {
        let latch = self.latch();
        latch.check()?;
        let stop = || latch.stopped();
        let views = views(&self.parts);
        if vis.sees_everything() {
            let n = match &self.tree {
                None => count_with(&views, self.field, &self.q, &self.filters, &stop, self.counters.as_deref())?,
                Some(plan) => {
                    let mut n = 0;
                    visit_tree(&views, plan, &mut Sink::Count(&mut n), &stop, self.counters.as_deref());
                    n
                }
            };
            return latch.after().map(|_| n);
        }
        // First pass: each block with matches is asked about once, over the ids of its matching
        // rows; the rows of blocks said true are counted.
        let ids_of = |idx: &Index, b: u32, mut m: u64, out: &mut Vec<u64>| {
            while m != 0 {
                out.push(idx.id((b << seg::SHIFT | m.trailing_zeros()) as usize));
                m &= m - 1;
            }
        };
        let (mut sure, mut ranges, mut answers, mut ids) = (0u64, Vec::new(), Vec::new(), Vec::new());
        self.visit(
            &views,
            &mut Sink::Blocks(&mut |idx, b, rows| {
                ids.clear();
                ids_of(idx, b, rows, &mut ids);
                let (lo, hi) = ids.iter().fold((u64::MAX, 0), |(lo, hi), &id| (lo.min(id), hi.max(id)));
                let yes = vis.all_visible(lo..=hi);
                if yes {
                    sure += ids.len() as u64;
                    ranges.push((lo, hi));
                }
                answers.push(yes);
            }),
            &stop,
        )?;
        latch.after()?;
        // A row of a block said false to may lie in another block's range said true to: it is
        // counted from that answer, not passed on.
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (lo, hi) in ranges {
            match merged.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        let covered = |id: u64| merged.get(merged.partition_point(|r| r.1 < id)).is_some_and(|r| r.0 <= id);
        // Second pass, over the same blocks in the same order. A block's rows can span the heap, so
        // one page of it can have had the block said false to: each row is asked about alone, for as
        // long as, past the first block, one in four is said true to (that saves the row's place in
        // the sort, and an ask costs less than a quarter of it). The others go to the host a bounded
        // chunk at a time, ids ascending within each.
        const CHUNK: usize = 1 << 16;
        let (mut at, mut rest, mut failed) = (0, Vec::with_capacity(CHUNK), None);
        let (mut asked, mut known) = (0, 0); // rows asked about alone, and those said true to
        let bad = std::cell::Cell::new(false); // `failed` is set: the scan can stop
        let flush = |vis: &mut V, rest: &mut Vec<u64>, sure: &mut u64| -> io::Result<()> {
            rest.sort_unstable();
            *sure += vis.count_visible(rest)?;
            rest.clear();
            Ok(())
        };
        self.visit(
            &views,
            &mut Sink::Blocks(&mut |idx, b, rows| {
                let asked_yes = answers[at];
                at += 1;
                if asked_yes || failed.is_some() {
                    return;
                }
                ids.clear();
                ids_of(idx, b, rows, &mut ids);
                if asked < 64 + 4 * known {
                    let n = ids.len();
                    ids.retain(|&id| !vis.all_visible(id..=id));
                    asked += n;
                    known += n - ids.len();
                }
                for &id in &ids {
                    if covered(id) {
                        sure += 1;
                    } else {
                        rest.push(id);
                    }
                }
                if rest.len() >= CHUNK - 64 && !latch.stopped() {
                    failed = flush(vis, &mut rest, &mut sure).err();
                    bad.set(failed.is_some());
                }
            }),
            &|| bad.get() || stop(),
        )?;
        if let Some(e) = failed {
            return Err(e);
        }
        latch.after()?;
        if !rest.is_empty() {
            flush(vis, &mut rest, &mut sure)?;
        }
        Ok(sure + known as u64)
    }

    /// Calls `f` with every matching, unexcluded row's id, in no promised order, until it returns
    /// `Break`.
    pub fn for_each(&self, mut f: impl FnMut(u64) -> ControlFlow<()>) -> io::Result<()> {
        self.searched();
        let latch = self.latch();
        latch.check()?;
        let done = std::cell::Cell::new(false);
        let stop = || done.get() || latch.stopped();
        self.visit(
            &views(&self.parts),
            &mut Sink::Each(&mut |id| {
                if !done.get() && f(id).is_break() {
                    done.set(true);
                }
            }),
            &stop,
        )?;
        latch.after()
    }

    /// `for_each`, with where each row stands (for `values_at`).
    pub fn for_each_at(&self, mut f: impl FnMut(u64, RowAt) -> ControlFlow<()>) -> io::Result<()> {
        self.searched();
        let latch = self.latch();
        latch.check()?;
        let done = std::cell::Cell::new(false);
        let stop = || done.get() || latch.stopped();
        let views = views(&self.parts);
        self.visit(
            &views,
            &mut Sink::Blocks(&mut |idx, b, mut rows| {
                let part = views.iter().position(|(s, _)| std::ptr::eq(*s, idx)).expect("one of the parts") as u32;
                while rows != 0 && !done.get() {
                    let row = b << seg::SHIFT | rows.trailing_zeros();
                    rows &= rows - 1;
                    if f(idx.id(row as usize), RowAt { part, row }).is_break() {
                        done.set(true);
                    }
                }
            }),
            &stop,
        )?;
        latch.after()
    }

    /// Runs `sink` over every live segment's matches.
    fn visit(&self, views: &[SegView], sink: &mut Sink, stop: &dyn Fn() -> bool) -> io::Result<()> {
        match &self.tree {
            None => visit(views, self.field, &self.q, &self.filters, sink, stop, self.counters.as_deref()),
            Some(plan) => {
                visit_tree(views, plan, sink, stop, self.counters.as_deref());
                Ok(())
            }
        }
    }

    /// Which path the search runs: `"leaf"` (one BM25 leaf, today's code) or `"tree"`.
    #[doc(hidden)]
    pub fn plan_kind(&self) -> &'static str {
        if self.tree.is_some() { "tree" } else { "leaf" }
    }

    // the oracle, the Python host and `Collection::top_k_exhaustive`
    pub(crate) fn exhaustive(&self, k: usize) -> io::Result<Vec<(u64, f32)>> {
        self.ranked(k, false, None, None)
    }
}

/// Collection statistics for one query, per text field it scores: the field's non-NULL rows,
/// their total length, and the document frequency of each term the query scores with on it
/// (patterns expanded). Each part of a collection reports its own with `Search::stats`; added up
/// they are the whole collection's, and `Search::with_stats` scores any part with them exactly as
/// one index of the whole would. So a distributed search runs in two phases: gather and add every
/// part's statistics, then search each part with the sum and keep the best k of the parts'
/// results. Ties break on the lower id, so ids must be unique across the parts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CollectionStats {
    pub fields: BTreeMap<u16, FieldStats>,
}

/// One field's share of `CollectionStats`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FieldStats {
    pub rows: u64,
    pub total_len: u64,
    pub df: BTreeMap<String, u64>,
}

impl CollectionStats {
    pub fn add(&mut self, o: &CollectionStats) {
        for (&f, o) in &o.fields {
            let st = self.fields.entry(f).or_default();
            st.rows += o.rows;
            st.total_len += o.total_len;
            for (t, &d) in &o.df {
                *st.df.entry(t.clone()).or_default() += d;
            }
        }
    }

    /// Little-endian u64s: the field count, then per field its number, rows, total_len and term
    /// count, then per term its length, its bytes and its df. For hosts that pass statistics
    /// between processes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend((self.fields.len() as u64).to_le_bytes());
        for (&f, st) in &self.fields {
            for v in [f as u64, st.rows, st.total_len, st.df.len() as u64] {
                b.extend(v.to_le_bytes());
            }
            for (t, d) in &st.df {
                b.extend((t.len() as u64).to_le_bytes());
                b.extend(t.as_bytes());
                b.extend(d.to_le_bytes());
            }
        }
        b
    }

    pub fn from_bytes(mut b: &[u8]) -> io::Result<CollectionStats> {
        let bad = || bad_input("malformed collection statistics");
        let u64 = |b: &mut &[u8]| -> io::Result<u64> {
            let (v, rest) = b.split_first_chunk::<8>().ok_or_else(bad)?;
            *b = rest;
            Ok(u64::from_le_bytes(*v))
        };
        let mut out = CollectionStats::default();
        for _ in 0..u64(&mut b)? {
            let f = u16::try_from(u64(&mut b)?).map_err(|_| bad())?;
            let (rows, total_len, n) = (u64(&mut b)?, u64(&mut b)?, u64(&mut b)?);
            let mut df = BTreeMap::new();
            for _ in 0..n {
                let len = usize::try_from(u64(&mut b)?).map_err(|_| bad())?;
                let t = b.get(..len).ok_or_else(bad)?;
                let t = String::from_utf8(t.to_vec()).map_err(|_| bad())?;
                b = &b[len..];
                df.insert(t, u64(&mut b)?);
            }
            if out.fields.insert(f, FieldStats { rows, total_len, df }).is_some() {
                return Err(bad());
            }
        }
        if !b.is_empty() {
            return Err(bad());
        }
        Ok(out)
    }
}

/// The best `k` rows of a `Pred` tree over `segs`: statistics per field its BM25 leaves score
/// (from the parts, or `ext`), each segment ranked by `scan::rank_tree`, but for those its
/// top-level filters leave no row of (`scan::tree_skips`), which are skipped after their
/// statistics are counted.
#[allow(clippy::type_complexity)]
fn search_tree(
    segs: &[SegView],
    plan: &pred::PredPlan,
    prune: bool,
    ext: Option<&CollectionStats>,
    mut truths: Option<&mut HashMap<u64, Vec<Truth>>>,
    stop: &dyn Fn() -> bool,
    counters: Option<&scan::Cells>,
    locs: Option<&scan::Locs>,
    rank: &mut dyn FnMut(&Seg, &pred::PredPlan, &[Option<scan::FieldScan>], bool, Option<&mut HashMap<u64, Vec<Truth>>>),
) -> io::Result<()> {
    let nf = plan.leaves.iter().map(|l| l.field as usize + 1).max().unwrap_or(0);
    // each scored field's statistics, and each scoring term's idf
    let mut stats: Vec<Option<Stats>> = vec![None; nf];
    let mut idf = vec![0f32; plan.terms.len()];
    for leaf in plan.leaves.iter().filter(|l| l.weight == Weighting::Bm25) {
        let f = leaf.field;
        let fs = || segs.iter().filter_map(|(s, _)| s.fields.get(f as usize));
        let Some(params) = fs().next().map(|fd| fd.stats.params) else { continue };
        let st = match ext {
            None => stats[f as usize].get_or_insert_with(|| Stats::new(fs().map(|f| f.stats.n as usize).sum(), fs().map(|f| f.stats.total_len).sum(), params)),
            Some(ext) => {
                let e = ext.fields.get(&f).ok_or_else(|| refuse("stats-missing-term", format!("the collection statistics lack field {f}")))?;
                stats[f as usize].get_or_insert_with(|| Stats::new(e.rows as usize, e.total_len, params))
            }
        };
        for &(j, _) in &leaf.positive {
            let term = &plan.terms[j].1;
            let df = match ext {
                None => segs.iter().map(|(s, _)| s.lookup_in(f, term.as_bytes()).map_or(0, |m| m.df as usize)).sum(),
                Some(ext) => *ext.fields[&f].df.get(term).ok_or_else(|| refuse("stats-missing-term", "the collection statistics lack a term of the query"))? as usize,
            };
            idf[j] = st.idf(df);
        }
    }
    // no row can score above 0: nothing to prune against
    // rank_tree prunes by score only against a positive threshold, by columns against summaries
    let none = Stats::new(1, 1, Params::default());
    for (part, &(idx, del)) in segs.iter().enumerate() {
        if stop() {
            break;
        }
        if scan::tree_skips(idx, plan) {
            scan::tally(counters, |c| _ = c.segments_pruned.fetch_add(1, Relaxed));
            continue;
        }
        let terms: Vec<Option<QTerm>> = plan.terms.iter().enumerate().map(|(j, (f, t))| idx.lookup_in(*f, t.as_bytes()).map(|m| QTerm { p: idx.postings(&m), idf: idf[j] })).collect();
        let fields: Vec<Option<scan::FieldScan>> = (0..nf).map(|f| Some(scan::FieldScan::new(stats[f].as_ref()?, idx.fields.get(f)?))).collect();
        scan::tally(counters, |c| _ = c.segments.fetch_add(1, Relaxed));
        let locs = locs.map(|l| (part as u32, l));
        rank(&Seg { idx, del, st: &none, terms: &terms, n_pos: 0, field: 0, keep: None, stop, multi: None, counters, locs }, plan, &fields, prune, truths.as_deref_mut());
    }
    Ok(())
}

/// The best `k` rows by full sort tuple (`cmp_tuples`). With `group`, a cursor's batch: also
/// every other row whose first key equals the k-th's, and the first row after those, so a host
/// sorting groups of the first key (Postgres's Incremental Sort) finds its first group whole, and
/// knows it ended, in one pass. Either way the rows are a prefix of the order.
pub(crate) struct TupleTop {
    pub(crate) keys: Arc<[SortKey]>,
    k: usize,
    heap: BinaryHeap<Ranked>, // the worst on top
    group: bool,
    tied: Vec<Ranked>,    // with `group`: rows not in `heap` whose first key is the k-th's
    next: Option<Ranked>, // with `group`: the best row whose first key comes after the k-th's
}

struct Ranked(SortTuple, f32, Arc<[SortKey]>);

impl PartialEq for Ranked {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> Ordering {
        cmp_tuples(&self.2, &self.0, &o.0)
    }
}

impl TupleTop {
    fn new(keys: Arc<[SortKey]>, k: usize) -> TupleTop {
        TupleTop { keys, k, heap: BinaryHeap::new(), group: false, tied: Vec::new(), next: None }
    }

    /// `new` for a cursor's batch (see `group`).
    fn grouped(keys: Arc<[SortKey]>, k: usize) -> TupleTop {
        TupleTop { group: true, ..TupleTop::new(keys, k) }
    }

    /// The tuple no row strictly after (by its first key) can enter: the k-th, once there are k
    /// (with `group`, the first row after the k-th's group, once there is one).
    pub(crate) fn kth(&self) -> Option<&SortTuple> {
        match self.group {
            false => self.heap.peek().filter(|_| self.heap.len() == self.k).map(|r| &r.0),
            true => self.next.as_ref().map(|r| &r.0),
        }
    }

    /// Whether `a` and `b` have the same first key.
    fn same_first(&self, a: &Ranked, b: &Ranked) -> bool {
        self.keys.first().zip(a.0.keys.first().zip(b.0.keys.first())).is_some_and(|(k, (x, y))| cmp_key(k, x, y).is_eq())
    }

    pub(crate) fn push(&mut self, t: SortTuple, score: f32) {
        if self.k == 0 {
            return;
        }
        let r = Ranked(t, score, self.keys.clone());
        if self.heap.len() < self.k {
            self.heap.push(r);
            return;
        }
        let worst = self.heap.peek().expect("k rows");
        if r < *worst {
            let out = self.heap.pop().expect("k rows");
            self.heap.push(r);
            if !self.group {
                return;
            }
            let kth = self.heap.peek().expect("k rows");
            if self.same_first(&out, kth) {
                self.tied.push(out);
            } else {
                // the k-th's first key moved up: the old group now lies after it, and its best
                // row comes before any row after that group
                let best = self.tied.drain(..).chain([out]).min().expect("one at least");
                self.next = Some(best);
            }
        } else if self.group {
            if self.same_first(&r, worst) {
                self.tied.push(r);
            } else if self.next.as_ref().is_none_or(|n| r < *n) {
                self.next = Some(r);
            }
        }
    }

    fn into_sorted(self) -> Vec<(SortTuple, f32)> {
        let mut all = self.heap.into_vec();
        all.extend(self.tied);
        all.extend(self.next);
        all.sort_unstable();
        all.into_iter().map(|Ranked(t, s, _)| (t, s)).collect()
    }
}

/// `a` against `b` under one column key: Less sorts first. NULLs first or last as the key says;
/// values in Postgres's order, reversed when descending.
pub(crate) fn cmp_values(a: &Value, b: &Value, desc: bool, nulls_first: bool) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => if nulls_first { Ordering::Less } else { Ordering::Greater },
        (_, Value::Null) => if nulls_first { Ordering::Greater } else { Ordering::Less },
        (a, b) => {
            let o = value::pg_cmp(a, b).unwrap_or(Ordering::Equal);
            if desc { o.reverse() } else { o }
        }
    }
}

impl SortTuple {
    /// This row's place against `other`'s in a search's order under `keys` (`Search::order`'s; none:
    /// score): each key in turn, score descending, then id ascending. Less sorts first. For a host
    /// that merges cursors or keeps a threshold across processes.
    pub fn cmp_in(&self, keys: &[SortKey], other: &SortTuple) -> Ordering {
        cmp_tuples(if keys.is_empty() { &[SortKey::Score] } else { keys }, self, other)
    }
}

/// Two rows' places under `keys`: each key in turn (score descending), then id ascending. Less
/// sorts first.
pub(crate) fn cmp_tuples(keys: &[SortKey], a: &SortTuple, b: &SortTuple) -> Ordering {
    for (k, (x, y)) in keys.iter().zip(a.keys.iter().zip(&b.keys)) {
        let o = cmp_key(k, x, y);
        if o.is_ne() {
            return o;
        }
    }
    a.id.cmp(&b.id)
}

/// Two rows' values under one sort key: Less sorts first.
fn cmp_key(k: &SortKey, x: &SortValue, y: &SortValue) -> Ordering {
    match (k, x, y) {
        (SortKey::Score, SortValue::Score(x), SortValue::Score(y)) => y.total_cmp(x),
        (&SortKey::Column { desc, nulls_first, .. }, SortValue::Value(x), SortValue::Value(y)) => cmp_values(x, y, desc, nulls_first),
        _ => Ordering::Equal,
    }
}

/// The range of scores `p` can give, composed by the spec's bound rules in f64 over `rows` rows (a
/// term's idf is at most ln(1 + (rows + 0.5) / 0.5)): positive contributions bound it above,
/// negative ones below, a dis-max by its best child. Refused (`InvalidInput`) past f32's range.
/// The largest idf any term can have among `rows` rows (df 0).
fn score_idf(rows: usize) -> f64 {
    (1.0 + (rows as f64 + 0.5) / 0.5).ln()
}

/// A BM25 leaf's score range from its positive terms' weights, each term scoring at most `most`.
fn leaf_range(w: &[(&str, f64)], most: f64) -> (f64, f64) {
    // a weight or product that isn't finite (an overflow, times zero: NaN) is out of range
    w.iter().fold((0.0, 0.0), |(hi, lo), &(_, w)| match w * most {
        x if !x.is_finite() => (f64::INFINITY, f64::NEG_INFINITY),
        x => (hi + x.max(0.0), lo + x.min(0.0)),
    })
}

fn score_range(p: &Pred, rows: usize, k1p1: &dyn Fn(u16) -> f64) -> io::Result<(f64, f64)> {
    let idf = score_idf(rows);
    fn range(p: &Pred, idf: f64, k1p1: &dyn Fn(u16) -> f64) -> (f64, f64) {
        match p {
            Pred::Leaf { weight: Weighting::Constant(c), .. } => ((*c as f64).max(0.0), (*c as f64).min(0.0)),
            Pred::Leaf { field, query, .. } => leaf_range(&query.positive_weighted(), idf * k1p1(*field)),
            Pred::And(ps) | Pred::Or(ps) => ps.iter().map(|p| range(p, idf, k1p1)).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1)),
            Pred::Not(p) => range(p, idf, k1p1),
            Pred::DisMax(ps) => ps.iter().map(|p| range(p, idf, k1p1)).fold((0.0, 0.0), |a, b| (a.0.max(b.0), a.1.min(b.1))),
            _ => (0.0, 0.0),
        }
    }
    let (hi, lo) = range(p, idf, k1p1);
    range_ok(hi, lo)
}

fn range_ok(hi: f64, lo: f64) -> io::Result<(f64, f64)> {
    if !(hi <= f32::MAX as f64 && lo >= -(f32::MAX as f64)) {
        return Err(refuse("weight-out-of-range", format!("the query's weights take its scores past what an f32 holds ({lo:e} to {hi:e})")));
    }
    Ok((hi, lo))
}

/// Statistics from outside, checked before they score: per field, no df above its rows, no
/// length without rows; and the plan's score range under the rows they claim (a larger
/// collection raises idf) still within f32.
fn check_ext(ext: &CollectionStats, plan: &pred::PredPlan, segs: &[SegView]) -> io::Result<()> {
    for (f, st) in &ext.fields {
        if st.df.values().any(|&d| d > st.rows) || (st.rows == 0 && st.total_len != 0) {
            return Err(bad_input(format!("the collection statistics of field {f} contradict themselves: a df above its {} rows, or length without rows", st.rows)));
        }
    }
    let rows = ext.fields.values().map(|st| st.rows).max().unwrap_or(0) as f64;
    let idf = (1.0 + (rows + 0.5) / 0.5).ln();
    let k1p1 = |f: u16| segs.iter().find_map(|(s, _)| s.fields.get(f as usize)).map_or(2.2, |fd| fd.stats.params.k1 + 1.0);
    let (hi, lo) = plan_range(&plan.root, plan, idf, &k1p1);
    range_ok(hi, lo).map(drop)
}

/// A plan's score range under `n` (`score_range`'s composition over the plan's leaves), each term
/// scoring at most `idf` times its field's k1 + 1.
fn plan_range(n: &pred::PNode, plan: &pred::PredPlan, idf: f64, k1p1: &dyn Fn(u16) -> f64) -> (f64, f64) {
    match n {
        pred::PNode::Leaf(i) => {
            let leaf = &plan.leaves[*i];
            match leaf.weight {
                Weighting::Constant(c) => ((c as f64).max(0.0), (c as f64).min(0.0)),
                _ => leaf.positive.iter().fold((0.0, 0.0), |(hi, lo), &(_, w)| match w * idf * k1p1(leaf.field) {
                    x if !x.is_finite() => (f64::INFINITY, f64::NEG_INFINITY),
                    x => (hi + x.max(0.0), lo + x.min(0.0)),
                }),
            }
        }
        pred::PNode::And(ks) | pred::PNode::Or(ks) => ks.iter().map(|k| plan_range(k, plan, idf, k1p1)).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1)),
        pred::PNode::Not(k) => plan_range(k, plan, idf, k1p1),
        pred::PNode::DisMax(ks) => ks.iter().map(|k| plan_range(k, plan, idf, k1p1)).fold((0.0, 0.0), |a, b| (a.0.max(b.0), a.1.min(b.1))),
        _ => (0.0, 0.0),
    }
}

/// Runs a `Pred` tree's plan over every segment into an unscored sink, but for the segments its
/// top-level filters leave no row of (`scan::tree_skips`), each counted in `segments_pruned`.
/// They are settled here, before `visit_segs`'s loop: tested in that loop (once a segment), they
/// reshaped the per-block term loop inlined there, and pattern counts read about 1% more
/// instructions under detalloc.
fn visit_tree(segs: &[SegView], plan: &pred::PredPlan, sink: &mut Sink, stop: &dyn Fn() -> bool, counters: Option<&scan::Cells>) {
    let skips = |&(idx, _): &SegView| scan::tree_skips(idx, plan);
    match segs.iter().position(skips) {
        None => visit_segs(segs, plan, sink, stop, counters),
        Some(first) => {
            let mut kept = segs[..first].to_vec();
            kept.extend(segs[first + 1..].iter().filter(|&s| !skips(s)));
            scan::tally(counters, |c| _ = c.segments_pruned.fetch_add((segs.len() - kept.len()) as u64, Relaxed));
            visit_segs(&kept, plan, sink, stop, counters)
        }
    }
}

/// `visit_tree` over the segments it keeps.
fn visit_segs(segs: &[SegView], plan: &pred::PredPlan, sink: &mut Sink, stop: &dyn Fn() -> bool, counters: Option<&scan::Cells>) {
    // TRUE exactly where a row holds one of its terms (an OR of leaves that are ORs of terms)?
    fn any_term(n: &pred::PNode, plan: &pred::PredPlan) -> bool {
        fn node(n: &Node) -> bool {
            match n {
                Node::Term(_) => true,
                Node::Or(ks) => ks.iter().all(node),
                _ => false,
            }
        }
        match n {
            pred::PNode::Leaf(i) => node(&plan.leaves[*i].node),
            pred::PNode::Or(ks) => ks.iter().all(|k| any_term(k, plan)),
            _ => false,
        }
    }
    let union = any_term(&plan.root, plan);
    let none = Stats::new(1, 1, Params::default()); // nothing is scored
    for &(idx, del) in segs {
        if stop() {
            break;
        }
        let terms: Vec<Option<QTerm>> = plan.terms.iter().map(|(f, t)| idx.lookup_in(*f, t.as_bytes()).map(|m| QTerm { p: idx.postings(&m), idf: 0.0 })).collect();
        scan::tally(counters, |c| _ = c.segments.fetch_add(1, Relaxed));
        match union {
            // the union of the terms' rows, whatever their fields: a popcount a window, to count
            true => scan::run(&Seg { idx, del, st: &none, terms: &terms, n_pos: terms.len(), field: 0, keep: None, stop, multi: None, counters, locs: None }, &Shape::Any, sink),
            false => scan::run_tree(&Seg { idx, del, st: &none, terms: &terms, n_pos: 0, field: 0, keep: None, stop, multi: None, counters, locs: None }, plan, sink),
        }
    }
}

/// `p` with every leaf's patterns expanded against its field's terms, and every leaf and filter
/// checked against the schema (`fields` text fields, `columns`).
/// A leaf's errors (expansion limits, regex size, positions) carry `("leaf", n)`, its number
/// depth-first, so a host points at that leaf's query text.
fn planned(segs: &[SegView], p: Pred, fields: usize, columns: &[ColumnSpec]) -> io::Result<Pred> {
    planned_at(segs, p, fields, columns, &mut 0)
}

/// `e` carrying the number of the leaf it came from, if it is a refusal without one yet.
fn in_leaf(mut e: io::Error, n: usize) -> io::Error {
    if let Some(Diagnostic::Refused { values, .. }) = e.get_mut().and_then(|e| e.downcast_mut::<Diagnostic>()) {
        if !values.iter().any(|(k, _)| *k == "leaf") {
            values.push(("leaf", n.to_string()));
        }
    }
    e
}

fn planned_at(segs: &[SegView], p: Pred, fields: usize, columns: &[ColumnSpec], next: &mut usize) -> io::Result<Pred> {
    let kids = |ps: Vec<Pred>, next: &mut usize| ps.into_iter().map(|p| planned_at(segs, p, fields, columns, next)).collect::<io::Result<Vec<Pred>>>();
    Ok(match p {
        Pred::Leaf { field, query, weight } => {
            if field as usize >= fields {
                return Err(bad_input(format!("field {field} of a schema of {fields} text fields")));
            }
            if let Weighting::Constant(c) = weight {
                if !c.is_finite() {
                    return Err(refuse("weight-out-of-range", format!("a constant score must be finite, not {c}")));
                }
            }
            let n = *next;
            *next += 1;
            let query = expand_in(segs, field, &query).map_err(|e| in_leaf(e, n))?.into_owned();
            validate(segs, field, &query).map_err(|e| in_leaf(e, n))?;
            Pred::Leaf { field, query, weight }
        }
        Pred::Filter(f) => {
            let col = scan::filter_col(&f) as usize;
            let spec = columns.get(col).ok_or_else(|| bad_input(format!("column {col} of a schema of {} columns", columns.len())))?;
            let fits = |v: &Value| column::constant_fits(spec, v);
            let range = matches!(spec.kind, ColumnKind::Range(_)) && !spec.multi;
            // a range column compares with ranges (range_cmp); elements only under @>
            let whole = |v: &Value| !range || matches!(v, Value::Range(_) | Value::Null);
            let element = |v: &Value| !matches!(v, Value::Multi(_) | Value::Range(_)) && fits(v);
            let ok = match &f {
                Filter::Cmp { value, .. } => fits(value) && whole(value),
                Filter::In { values, .. } => values.iter().all(|v| fits(v) && whole(v)),
                Filter::Prefix { .. } => spec.kind == ColumnKind::Keyword,
                Filter::IsNull(_) => true,
                Filter::RangeOp { op, value, .. } => match (&spec.kind, spec.multi) {
                    (_, true) => *op == RangeOp::Overlaps && matches!(value, Value::Multi(_) | Value::Null) && fits(value),
                    (ColumnKind::Range(_), false) => fits(value) && (matches!(op, RangeOp::Overlaps | RangeOp::Contains | RangeOp::ContainedBy) || whole(value)),
                    _ => false,
                },
                Filter::ArrayAll { value, .. } => spec.multi && element(value),
                Filter::ArrayOp { values, .. } => spec.multi && values.iter().flatten().all(element),
                Filter::RangeBound { value, .. } => range && element(value),
                Filter::RangeTest { .. } => range,
            };
            if !ok {
                return Err(refuse("filter-type-mismatch", format!("{f:?} doesn't fit column {col}, which is {:?}{}", spec.kind, if spec.multi { "[]" } else { "" })));
            }
            Pred::Filter(f.kept())
        }
        Pred::And(ps) => Pred::And(kids(ps, next)?),
        Pred::Or(ps) => Pred::Or(kids(ps, next)?),
        Pred::DisMax(ps) => Pred::DisMax(kids(ps, next)?),
        Pred::Not(p) => Pred::Not(Box::new(planned_at(segs, *p, fields, columns, next)?)),
        Pred::True => Pred::True,
    })
}

/// Every one of `parts` belongs to `schema`: the same base fingerprint, and no more discovered
/// paths than it has (an older part reads the fields and columns it lacks as NULL).
fn check_schema<'a>(schema: &Schema, mut parts: impl Iterator<Item = &'a Index>) -> io::Result<()> {
    let want = schema.id;
    match parts.find(|p| p.meta.schema.base != want.base || p.meta.schema.paths > want.paths || p.fields.len() > schema.fields.len()) {
        Some(p) => Err(refuse("schema-mismatch", format!("a part built under schema {:?} with {} text fields is not of the index's current schema {want:?} with {}", p.meta.schema, p.fields.len(), schema.fields.len()))),
        None => Ok(()),
    }
}

/// A merge's inputs are at most what its walk can number (`Walk::MOST`): past that, a prepared
/// merge would leave out postings without a word.
fn check_inputs(n: usize) -> io::Result<()> {
    match n > walk::Walk::MOST {
        true => Err(refuse("builder-limit", format!("a merge takes at most {} segments, not {n}", walk::Walk::MOST))),
        false => Ok(()),
    }
}

/// One call's interrupt, latched (`Search::latch`).
struct Latch<'a> {
    s: &'a Search,
    hit: std::cell::Cell<bool>,
}

impl Latch<'_> {
    /// Asks the host's closure, unless it has already said true during this call.
    fn stopped(&self) -> bool {
        self.hit.get() || {
            let now = self.s.interrupted();
            self.hit.set(now);
            now
        }
    }

    /// `Interrupted` if the host's closure says true now.
    fn check(&self) -> io::Result<()> {
        match self.stopped() {
            true => Err(interrupted()),
            false => Ok(()),
        }
    }

    /// `Interrupted` if the closure has said true at any point of this call, or does now.
    fn after(&self) -> io::Result<()> {
        self.check()
    }
}

/// The `k` lowest ids of a search whose every match scores alike: a block's rows at a time, each id
/// compared with the k-th lowest kept so far. With `L`, where each id it keeps lies goes into
/// `locs` (compiled out without, so the visit's per-block call is as cheap as before).
fn lowest_ids<const L: bool>(views: &[SegView], plan: &pred::PredPlan, k: usize, stop: &dyn Fn() -> bool, counters: Option<&scan::Cells>, locs: Option<&scan::Locs>) -> Vec<u64> {
    if k == 0 {
        return Vec::new();
    }
    let mut lowest: BinaryHeap<u64> = BinaryHeap::with_capacity(k.saturating_add(1).min(1 << 16));
    let mut top = u64::MAX;
    let mut keep = |idx: &Index, b: u32, mut rows: u64| {
        if lowest.len() == k && idx.block_min_id(b) >= top {
            return;
        }
        while rows != 0 {
            let row = b << seg::SHIFT | rows.trailing_zeros();
            let id = idx.id(row as usize);
            rows &= rows - 1;
            if lowest.len() < k || id < top {
                lowest.push(id);
                if let (true, Some(l)) = (L, locs) {
                    let part = views.iter().position(|(s, _)| std::ptr::eq(*s, idx)).expect("one of the parts") as u32;
                    l.borrow_mut().insert(id, RowAt { part, row });
                }
                if lowest.len() > k {
                    lowest.pop();
                }
                if lowest.len() == k {
                    top = *lowest.peek().expect("k kept");
                }
            }
        }
    };
    visit_tree(views, plan, &mut Sink::Blocks(&mut keep), stop, counters);
    lowest.into_vec()
}

/// The parts as the scan reads them.
fn views(parts: &[Part]) -> Vec<SegView<'_>> {
    parts.iter().map(|p| (p.segment.index(), p.exclusion.as_ref().map_or(&[][..], |e| &e.bits[..]))).collect()
}

/// What a host says about which rows its reader can see (in Postgres, the heap under a snapshot).
pub trait Visibility {
    /// True only if every row with an id in `ids` is visible; may say false whenever unsure.
    /// Should cost about one host lookup per unit of visibility (a heap page) the range spans.
    fn all_visible(&mut self, ids: RangeInclusive<u64>) -> bool;
    /// How many of `ids` (ascending, distinct) are visible. May be expensive.
    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64>;
    /// Whether every row is visible, so a count needs no questions at all (`AllVisible`, or a
    /// host whose every unit of visibility is known visible).
    fn sees_everything(&self) -> bool {
        false
    }
    /// Whether each of `ids` (ascending, distinct) is visible, onto `out` (cleared first). The
    /// default asks `count_visible` one id at a time.
    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()> {
        out.clear();
        for &id in ids {
            out.push(self.count_visible(&[id])? == 1);
        }
        Ok(())
    }
}

/// Every row is visible: `Search::count` with it is a plain count of matches.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllVisible;

impl Visibility for AllVisible {
    fn all_visible(&mut self, _: RangeInclusive<u64>) -> bool {
        true
    }
    fn count_visible(&mut self, ids: &[u64]) -> io::Result<u64> {
        Ok(ids.len() as u64)
    }
    fn sees_everything(&self) -> bool {
        true
    }
    fn visible(&mut self, ids: &[u64], out: &mut Vec<bool>) -> io::Result<()> {
        out.clear();
        out.resize(ids.len(), true);
        Ok(())
    }
}

#[cfg(test)]
use query::MAX_PATTERNS;

/// Most terms a query's unscored patterns (TINQL's wildcards, ranges, `MATCHES`, fuzzy edits) may
/// stand for in all: they are read as row masks and positions only, never scored or bounded.
const MAX_UNSCORED_TERMS: usize = 1 << 16;

/// Most terms a query's patterns may stand for in all. A search looks every term under an AND or a
/// NOT up in each block of rows, so this many there cost about two seconds per million rows; a
/// query past it is refused, rather than left to run for minutes or to fill memory.
const MAX_TERMS: usize = 1 << 13;

/// `q` with each pattern (prefix, wildcard, fuzzy, regex) replaced by the OR of the terms of `segs`
/// it matches, in order: none, if nothing matches. The searches run this. The patterns right under
/// an OR join it as one set of terms, so that `a b* c*` stays a flat OR and holds each term once.
/// Borrows `q` if it holds no pattern.
///
/// Fails if `q` fails `Query::check` (which refuses more than 64 patterns), or its scored patterns
/// stand for more than 8,192 terms, or its unscored ones for more than 65,536 (a term that several
/// patterns of one OR match counts once). Each row of `segs`
/// matches what this returns as it matches `q`: a host re-checking many rows calls `Query::matches`
/// on this, which looks terms up, where on `q` it would build the patterns again for every row.
#[cfg(any(test, feature = "lab"))]
pub(crate) fn expand<'q>(segs: &[SegView], q: &'q Query) -> io::Result<Cow<'q, Query>> {
    expand_in(segs, 0, q)
}

/// `expand` against the terms of text field `field`.
pub(crate) fn expand_in<'q>(segs: &[SegView], field: u16, q: &'q Query) -> io::Result<Cow<'q, Query>> {
    /// The walk's state: how many more terms the patterns may stand for (scored ones, and
    /// unscored ones); the query's plain scoring terms; the terms a scoring pattern already stood
    /// for.
    struct Walk<'s> {
        segs: &'s [SegView<'s>],
        field: u16,
        scored: usize,
        unscored: usize,
        plain: HashSet<String>,
        seen: HashSet<String>,
    }
    /// Where the walk is: under `Unscored` (and that one's place in the query text) or not, and
    /// whether what it reaches scores (not under a NOT or a negated relation's excluded side).
    #[derive(Clone)]
    struct At {
        unscored: bool,
        src: Option<std::ops::Range<usize>>,
        scoring: bool,
    }
    /// The OR of `qs`, its patterns replaced by the terms they match. Each new term is charged as
    /// found to the budget every pattern of the query shares. A term a scoring pattern stands for
    /// weighs nothing (`Boost(term, 0)`) where the query names it plainly, or an earlier scoring
    /// pattern stood for it: patterns never add to a term's weight (foundation revision 5), and a
    /// term only patterns reach weighs as its first one does. Unscored patterns weigh nothing
    /// anyway.
    fn or(w: &mut Walk, qs: &[Query], at: &At) -> io::Result<Query> {
        let (mut kids, mut found, mut pats) = (Vec::new(), BTreeSet::new(), Vec::new());
        for q in qs {
            let Some(mut pattern) = q.pattern()? else {
                kids.push(walk(w, q, at)?);
                continue;
            };
            let mut matches = BTreeSet::new();
            for (idx, _) in w.segs.iter().filter(|(idx, _)| (w.field as usize) < idx.fields.len()) {
                // the lexicon is sorted, so the field's terms starting with the pattern's prefix
                // are a run of it, from where the first match could be
                let skip = if idx.multi() { 2 } else { 0 };
                let mut from = if idx.multi() { w.field.to_be_bytes().to_vec() } else { Vec::new() };
                let mut start = from.clone();
                from.extend_from_slice(pattern.prefix());
                start.extend_from_slice(pattern.seek());
                let mut terms = idx.terms_from(&start);
                // A term that shares `from`'s length with the term before starts with it as that one did.
                // So only these are compared: the walk's first term, which shares with a term that the
                // walk hasn't checked; a group's first, which shares nothing; and the one that ends the walk.
                let mut kept = usize::MAX;
                while let Some(shared) = terms.next_name() {
                    if shared < kept && !terms.term().starts_with(&from) {
                        break;
                    }
                    kept = from.len();
                    let term = &terms.term()[skip..];
                    match pattern.reach(term) {
                        // a term is UTF-8 unless the file is corrupt; each new one is charged as found,
                        // to the budget every pattern of the query shares
                        query::Reached::Match => {
                            if std::str::from_utf8(term).is_ok_and(|t| !found.contains(t) && matches.insert(t.to_string())) {
                                let room = if at.unscored { &mut w.unscored } else { &mut w.scored };
                                *room = room.checked_sub(1).ok_or_else(|| {
                                    let limit = if at.unscored { MAX_UNSCORED_TERMS } else { MAX_TERMS };
                                    refused(io::ErrorKind::InvalidInput, "query-too-many-terms", format!("{q:?} takes the query's patterns past {limit} terms"), at.src.clone())
                                })?;
                            }
                        }
                        query::Reached::Miss => {
                            if let Some(n) = pattern.dead() {
                                terms.skip_groups(n + skip);
                            }
                        }
                        query::Reached::Past => break,
                    }
                }
            }
            for t in matches {
                let weighs = at.unscored || !at.scoring || (!w.plain.contains(&t) && w.seen.insert(t.clone()));
                pats.push(if weighs { Query::Term(t.clone()) } else { Query::Boost(Box::new(Query::Term(t.clone())), 0.0) });
                found.insert(t);
            }
        }
        kids.extend(pats);
        Ok(Query::Or(kids))
    }
    fn walk(w: &mut Walk, q: &Query, at: &At) -> io::Result<Query> {
        let excluded = At { scoring: false, ..at.clone() }; // an excluded side scores nothing
        Ok(match q {
            Query::Term(_) | Query::Phrase(_) | Query::All | Query::AnyTerm => q.clone(),
            Query::And(qs) => Query::And(qs.iter().map(|q| walk(w, q, at)).collect::<io::Result<_>>()?),
            Query::Or(qs) => or(w, qs, at)?,
            Query::AtLeast { min, kids } => Query::AtLeast { min: *min, kids: kids.iter().map(|q| walk(w, q, at)).collect::<io::Result<_>>()? },
            Query::Not(q) => Query::Not(Box::new(walk(w, q, &excluded)?)),
            Query::Boost(q, b) => Query::Boost(Box::new(walk(w, q, at)?), *b),
            Query::Unscored { inner, src } => {
                let inside = At { unscored: true, src: src.clone().or_else(|| at.src.clone()), scoring: false };
                Query::Unscored { inner: Box::new(walk(w, inner, &inside)?), src: src.clone() }
            }
            Query::Span(sp) => Query::Span(Box::new(span(w, sp, at)?)),
            pattern => or(w, std::slice::from_ref(pattern), at)?,
        })
    }
    /// A span with each slot's patterns expanded.
    fn span(w: &mut Walk, s: &Span, at: &At) -> io::Result<Span> {
        let excluded = At { scoring: false, ..at.clone() };
        let b = |w: &mut Walk, s: &Span, at: &At| span(w, s, at).map(Box::new);
        Ok(match s {
            Span::Slot(q) => Span::Slot(walk(w, q, at)?),
            Span::AllAt(qs) => Span::AllAt(qs.iter().map(|q| walk(w, q, at)).collect::<io::Result<_>>()?),
            Span::Whole => Span::Whole,
            Span::Empty => Span::Empty,
            Span::Or(ks) => Span::Or(ks.iter().map(|k| span(w, k, at)).collect::<io::Result<_>>()?),
            Span::Ordered(ks) => Span::Ordered(ks.iter().map(|k| span(w, k, at)).collect::<io::Result<_>>()?),
            Span::Unordered(ks) => {
                let mut kids: Vec<Span> = ks.iter().map(|k| span(w, k, at)).collect::<io::Result<_>>()?;
                crate::span::keep_groups(ks, &mut kids)?;
                Span::Unordered(kids)
            }
            Span::Gaps { lo, hi, inner } => Span::Gaps { lo: *lo, hi: *hi, inner: b(w, inner, at)? },
            Span::MaxWidth(n, k) => Span::MaxWidth(*n, b(w, k, at)?),
            Span::Window(f, k) => Span::Window(*f, b(w, k, at)?),
            Span::Containing(x, y) => Span::Containing(b(w, x, at)?, b(w, y, at)?),
            Span::ContainedBy(x, y) => Span::ContainedBy(b(w, x, at)?, b(w, y, at)?),
            Span::NotContaining(x, y) => Span::NotContaining(b(w, x, at)?, b(w, y, &excluded)?),
            Span::NotContainedBy(x, y) => Span::NotContainedBy(b(w, x, at)?, b(w, y, &excluded)?),
            Span::Overlapping(x, y) => Span::Overlapping(b(w, x, at)?, b(w, y, at)?),
            Span::NonOverlapping(x, y) => Span::NonOverlapping(b(w, x, at)?, b(w, y, &excluded)?),
            Span::Before(x, y) => Span::Before(b(w, x, at)?, b(w, y, at)?),
            Span::After(x, y) => Span::After(b(w, x, at)?, b(w, y, at)?),
        })
    }
    // The walks recurse, which is safe once the depth is known to be bounded; they build each
    // pattern, refusing a bad one, so it is compiled once.
    q.check_shape()?;
    match q.pattern_count() {
        0 => Ok(Cow::Borrowed(q)),
        _ => {
            let plain = q.positive_terms().into_iter().map(str::to_string).collect();
            let mut w = Walk { segs, field, scored: MAX_TERMS, unscored: MAX_UNSCORED_TERMS, plain, seen: HashSet::new() };
            Ok(Cow::Owned(walk(&mut w, q, &At { unscored: false, src: None, scoring: true })?))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn search(segs: &[SegView], field: u16, q: &Query, filters: &[Filter], k: usize, prune: bool, ext: Option<&CollectionStats>, weights: Option<&[f32]>, stop: &dyn Fn() -> bool, counters: Option<&scan::Cells>, locs: Option<&scan::Locs>) -> io::Result<Vec<(u64, f32)>> {
    let Some((plan, st, mut sps)) = prepare(segs, field, q, ext)? else { return Ok(vec![]) };
    if let Some(w) = weights {
        // boosts fold into idf: every bound and score scales with them
        for sp in &mut sps {
            sp.terms.iter_mut().zip(w).for_each(|(t, w)| {
                if let Some(t) = t {
                    t.idf *= w;
                }
            });
        }
    }
    if k == 0 {
        return Ok(vec![]);
    }
    let mut top = TopK { k, heap: BinaryHeap::with_capacity(k.saturating_add(1).min(1 << 16)) };
    for (part, (&(idx, del), sp)) in segs.iter().zip(&sps).enumerate().filter(|(_, (_, sp))| sp.live) {
        // the k-th score carries over, so later segments prune more
        let placed = scan::SegFilters::new(idx, filters);
        let keep = |b: u32, rows: u64| placed.all_true(idx, b, rows);
        let Some(keep) = scan::segment_keep(idx, filters, &keep) else {
            scan::tally(counters, |c| _ = c.segments_pruned.fetch_add(1, Relaxed));
            continue; // no row passes
        };
        scan::tally(counters, |c| _ = c.segments.fetch_add(1, Relaxed));
        let locs = locs.map(|l| (part as u32, l));
        scan::run(&Seg { idx, del, st: &st, terms: &sp.terms, n_pos: plan.n_pos, field, keep, stop, multi: None, counters, locs }, &plan.shape, &mut Sink::Top { top: &mut top, prune });
    }
    Ok(top.into_sorted())
}

/// Matches best first, for as long as the caller asks (`Search::cursor`). When its hits run out it
/// reruns top-k with k doubled; ties break on the lower id, so the first k of top-2k are top-k and
/// the stream never repeats or skips a row. Reading n hits costs a top-k for each k up to about
/// 2n. A refill that fails (`Interrupted`, say) is yielded as an error, and the cursor then ends.
pub struct Cursor {
    s: Search,
    k: usize,
    first: usize, // the first refill's k
    passes: u32,  // ranking passes (refills) so far
    hits: Vec<(u64, f32)>,
    pos: usize,
    done: bool,
    err: Option<io::Error>, // yielded first, then the cursor ends
    truths: HashMap<u64, Vec<Truth>>, // the general path's leaf results of the hits at hand
    contribs: HashMap<u64, Vec<Vec<f64>>>, // with `with_contributions`: each hit's, per leaf
    rows: HashMap<u64, RowAt>,        // with `with_rows`: where each hit at hand stands
    last: Option<u64>,                // the id last yielded
    by_tuple: bool,                   // refills by full sort tuple, strictly after the last yielded
    tuples: Vec<SortTuple>,           // with `by_tuple`: each hit's tuple
    last_tuple: Option<SortTuple>,
    shared: Option<Arc<dyn SharedThreshold>>,
    exhausted: bool, // the last refill found fewer rows than it asked for
}

impl Cursor {
    /// What this cursor's search has read so far (`Search::with_counters`).
    pub fn counters(&self) -> ScanCounters {
        self.s.counters()
    }

    /// Hits of the current refill not yet yielded: how many `next` returns without searching.
    pub fn buffered(&self) -> usize {
        self.hits.len() - self.pos
    }

    /// `Search::values_at` of this cursor's search: any row it yielded.
    pub fn values_at(&self, at: RowAt, cols: &[u16]) -> io::Result<Vec<Value<'static>>> {
        self.s.values_at(at, cols)
    }

    /// The covered values of the row last yielded, in columns `cols` (`values_at`). Needs
    /// `Search::with_rows`: without, `values-without-locations`.
    pub fn values(&self, cols: &[u16]) -> io::Result<Vec<Value<'static>>> {
        match self.row() {
            Some(at) => self.s.values_at(at, cols),
            None if !self.s.rows => Err(refused(io::ErrorKind::InvalidInput, "values-without-locations", "a cursor's values need its search opened with_rows", None)),
            None => Err(refused(io::ErrorKind::InvalidInput, "values-without-locations", "no row yielded yet, or none located", None)),
        }
    }

    /// The ranking passes the cursor has made: each refill ranks the matches afresh.
    pub fn passes(&self) -> u32 {
        self.passes
    }

    /// The full sort tuple of the row last yielded, for a host raising a bounded cursor's
    /// threshold.
    pub fn tuple(&self) -> Option<&SortTuple> {
        self.last_tuple.as_ref()
    }

    /// The row last yielded's contributions, one `Vec` per `Pred::Leaf` numbered depth-first (as
    /// `leaves`): each scoring term's `w · score` (or the leaf's constant), in the order the engine
    /// adds them; empty for a leaf not TRUE. `[]` for a search without `with_contributions`.
    pub fn contributions(&self) -> &[Vec<f64>] {
        self.last.and_then(|id| self.contribs.get(&id)).map_or(&[], Vec::as_slice)
    }

    /// Where the row last yielded stands among the search's parts; None for a search without
    /// `with_rows`.
    pub fn row(&self) -> Option<RowAt> {
        self.last.and_then(|id| self.rows.get(&id).copied())
    }

    /// The row last yielded's result for each `Pred::Leaf` of the search, numbered depth-first:
    /// what a host rechecking the whole WHERE clause sets each `==>` to.
    pub fn leaves(&self) -> &[Truth] {
        const TRUE: [Truth; 64] = [Truth::True; 64];
        match (&self.s.tree, self.last, self.s.collapsed) {
            (Some(_), Some(id), _) => self.truths.get(&id).map_or(&[], Vec::as_slice),
            (None, Some(id), pred::Collapsed::Or(_)) => self.truths.get(&id).map_or(&[], Vec::as_slice),
            (_, _, pred::Collapsed::And(n)) if n <= 64 => &TRUE[..n],
            _ => &[Truth::True], // one leaf: TRUE in every row it yields
        }
    }
}

impl Iterator for Cursor {
    type Item = io::Result<(u64, f32)>;

    fn next(&mut self) -> Option<io::Result<(u64, f32)>> {
        if let Some(e) = self.err.take() {
            self.done = true;
            return Some(Err(e));
        }
        if self.done {
            return None;
        }
        if self.by_tuple {
            return self.next_by_tuple();
        }
        if self.pos == self.hits.len() && self.hits.len() == self.k {
            self.k = if self.k == 0 { self.first } else { self.k.saturating_mul(2) };
            self.passes += 1;
            self.truths.clear();
            self.rows.clear();
            let truths = self.s.tree.is_some().then_some(&mut self.truths);
            let rows = self.s.rows.then_some(&mut self.rows);
            self.s.searched();
            match self.s.ranked(self.k, true, truths, rows) {
                Ok(hits) => self.hits = hits,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
        let Some(&hit) = self.hits.get(self.pos) else {
            self.done = true;
            return None;
        };
        self.pos += 1;
        self.last = Some(hit.0);
        // the last row's tuple, its one key's allocation reused from row to row
        match &mut self.last_tuple {
            Some(t) if t.keys.len() == 1 => (t.keys[0], t.id) = (SortValue::Score(hit.1), hit.0),
            slot => *slot = Some(SortTuple { keys: vec![SortValue::Score(hit.1)], id: hit.0 }),
        }
        Some(Ok(hit))
    }
}

impl Cursor {
    /// `next` for a cursor that refills by tuple: each refill is the best k rows strictly after
    /// the last one yielded (and, bounded, none strictly after the shared threshold).
    fn next_by_tuple(&mut self) -> Option<io::Result<(u64, f32)>> {
        if self.pos == self.hits.len() {
            if self.exhausted {
                self.done = true;
                return None;
            }
            let floor = self.shared.as_ref().and_then(|s| s.get());
            self.truths.clear();
            self.contribs.clear();
            self.rows.clear();
            let truths = (self.s.tree.is_some() || matches!(self.s.collapsed, pred::Collapsed::Or(_)) || self.s.contributions).then_some(&mut self.truths);
            let contribs = self.s.contributions.then_some(&mut self.contribs);
            let rows = self.s.rows.then_some(&mut self.rows);
            // Unbounded (no LIMIT to go by): each batch with its last group of the first key whole
            // and the row after it (`TupleTop::grouped`), batches growing eightfold, so pulling n
            // rows costs few passes. Bounded: k rows, as the LIMIT says, then doubling.
            let unbounded = self.shared.is_none();
            self.s.searched();
            self.passes += 1;
            match self.s.ranked_tuples(self.k, true, self.last_tuple.as_ref(), floor.as_ref(), truths, contribs, rows, unbounded) {
                Ok(got) => {
                    self.exhausted = got.len() < self.k;
                    (self.hits, self.tuples) = got.into_iter().map(|(t, s)| ((t.id, s), t)).unzip();
                    self.pos = 0;
                    self.k = self.k.saturating_mul(if unbounded { 8 } else { 2 });
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
            if self.hits.is_empty() {
                self.done = true;
                return None;
            }
        }
        let hit = self.hits[self.pos];
        self.last_tuple = Some(self.tuples[self.pos].clone());
        self.pos += 1;
        self.last = Some(hit.0);
        Some(Ok(hit))
    }
}

/// A query compiled for search: its distinct terms, positive ones (those that score) first.
struct Plan<'q> {
    terms: Vec<&'q str>,
    n_pos: usize,
    shape: Shape,
    positional: bool, // has a phrase, so needs positions
}

/// How a plan's terms combine. Flat ORs and ANDs keep their own fast paths.
enum Shape {
    /// OR of the positive terms.
    Any,
    /// AND of the positive terms, some of them also in these phrases (term indices in order).
    All(Vec<Vec<usize>>),
    Tree(Node),
}

/// A query tree over a plan's term indices.
#[derive(Clone, Debug)]
enum Node {
    Term(usize),
    Pos(PosNode), // a check of where terms stand: `scan`'s `positional`
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    All, // every row (its field's NULL rows are left out by the leaf)
    /// At least `min` kids (`min = 0`: the row holds a term), counted by `msm::rows`.
    AtLeast { min: u32, kids: Vec<Node> },
}

/// A node that matches by its terms' positions (or, for `AnyTerm`, its rows' lengths).
#[derive(Clone, Debug)]
pub(crate) enum PosNode {
    /// These terms one after another; at least two, or none (matches nothing).
    Phrase(Vec<usize>),
    /// A span: its program, each of its slots' plan terms, and the boolean formula over term rows
    /// every matching row satisfies (which rows to check at all).
    Span { prog: Arc<span::Prog>, slots: Vec<Vec<usize>>, presence: Box<Node> },
    /// Rows whose field holds a term (TINQL's `*`).
    AnyTerm,
}

impl PosNode {
    /// The rows that may match, from each term's rows in the block: those holding every phrase
    /// term, those satisfying a span's formula, every row for `AnyTerm`.
    pub(crate) fn presence(&self, masks: &[u64]) -> u64 {
        match self {
            PosNode::Phrase(ts) => ts.iter().map(|&i| masks[i]).reduce(|a, b| a & b).unwrap_or(0),
            PosNode::Span { presence, .. } => presence.eval(masks, &|_, rows| rows),
            PosNode::AnyTerm => !0,
        }
    }

    fn remap(&self, to: &dyn Fn(usize) -> usize) -> PosNode {
        match self {
            PosNode::Phrase(ts) => PosNode::Phrase(ts.iter().map(|&t| to(t)).collect()),
            PosNode::Span { prog, slots, presence } => PosNode::Span { prog: prog.clone(), slots: slots.iter().map(|s| s.iter().map(|&t| to(t)).collect()).collect(), presence: Box::new(presence.remap(to)) },
            PosNode::AnyTerm => PosNode::AnyTerm,
        }
    }
}

/// The plan terms of an expanded span slot's query (terms, ORs of them, unscored or not).
fn slot_terms<'q>(q: &'q Query, index: &mut dyn FnMut(&'q String) -> usize, out: &mut Vec<usize>) {
    match q {
        Query::Term(t) => out.push(index(t)),
        Query::Or(qs) => qs.iter().for_each(|q| slot_terms(q, index, out)),
        Query::Unscored { inner, .. } | Query::Boost(inner, _) => slot_terms(inner, index, out),
        _ => unreachable!("`expand` replaced the patterns, and `check` allows only these in a slot"),
    }
}

/// A span's presence formula over its slots' terms (`slots`, in compile order from `*next`).
fn presence(s: &Span, slots: &[Vec<usize>], next: &mut usize) -> Node {
    let slot = |next: &mut usize| {
        *next += 1;
        Node::Or(slots[*next - 1].iter().map(|&t| Node::Term(t)).collect())
    };
    let each = |ks: &[Span], next: &mut usize| ks.iter().map(|k| presence(k, slots, next)).collect::<Vec<Node>>();
    match s {
        Span::Slot(_) => slot(next),
        Span::AllAt(qs) => Node::And(qs.iter().map(|_| slot(next)).collect()),
        Span::Whole => Node::All,
        Span::Empty => Node::Or(vec![]),
        Span::Or(ks) => Node::Or(each(ks, next)),
        Span::Ordered(ks) | Span::Unordered(ks) => Node::And(each(ks, next)),
        Span::Gaps { inner, .. } | Span::MaxWidth(_, inner) | Span::Window(_, inner) => presence(inner, slots, next),
        Span::Containing(a, b) | Span::ContainedBy(a, b) | Span::Overlapping(a, b) | Span::Before(a, b) | Span::After(a, b) => Node::And(vec![presence(a, slots, next), presence(b, slots, next)]),
        Span::NotContaining(a, b) | Span::NotContainedBy(a, b) | Span::NonOverlapping(a, b) => {
            let kept = presence(a, slots, next);
            presence(b, slots, next); // its slots are numbered too
            kept
        }
    }
}

impl Node {
    /// `slot` maps each term already in `terms` to its index there.
    fn new<'q>(q: &'q Query, terms: &mut Vec<&'q str>, slot: &mut HashMap<&'q str, usize>) -> Node {
        let mut index = |t: &'q String| {
            *slot.entry(t).or_insert_with(|| {
                terms.push(t);
                terms.len() - 1
            })
        };
        match q {
            Query::Term(t) => Node::Term(index(t)),
            Query::Phrase(ts) if ts.len() == 1 => Node::Term(index(&ts[0])),
            Query::Phrase(ts) => Node::Pos(PosNode::Phrase(ts.iter().map(index).collect())),
            Query::And(qs) => Node::And(qs.iter().map(|q| Node::new(q, terms, slot)).collect()),
            Query::Or(qs) => Node::Or(qs.iter().map(|q| Node::new(q, terms, slot)).collect()),
            Query::Not(q) => Node::Not(Box::new(Node::new(q, terms, slot))),
            Query::AtLeast { min, kids } => Node::AtLeast { min: *min, kids: kids.iter().map(|q| Node::new(q, terms, slot)).collect() },
            Query::Boost(q, _) | Query::Unscored { inner: q, .. } => Node::new(q, terms, slot),
            Query::All => Node::All,
            Query::AnyTerm => Node::Pos(PosNode::AnyTerm),
            Query::Span(s) => {
                // slots numbered in `compile`'s order
                let mut n = 0;
                let prog = s.compile(&mut |_| (n, n += 1).0).expect("`check` compiled the span");
                let slots: Vec<Vec<usize>> = s
                    .slot_queries()
                    .into_iter()
                    .map(|q| {
                        let mut ts = Vec::new();
                        slot_terms(q, &mut index, &mut ts);
                        ts.sort_unstable();
                        ts.dedup();
                        ts
                    })
                    .collect();
                let presence = Box::new(presence(s, &slots, &mut 0));
                Node::Pos(PosNode::Span { prog: Arc::new(prog), slots, presence })
            }
            _ => unreachable!("`expand` replaced the patterns before planning"),
        }
    }

    /// The same tree over other term indices.
    fn remap(&self, to: &dyn Fn(usize) -> usize) -> Node {
        match self {
            Node::Term(t) => Node::Term(to(*t)),
            Node::Pos(p) => Node::Pos(p.remap(to)),
            Node::And(ks) => Node::And(ks.iter().map(|k| k.remap(to)).collect()),
            Node::Or(ks) => Node::Or(ks.iter().map(|k| k.remap(to)).collect()),
            Node::Not(k) => Node::Not(Box::new(k.remap(to))),
            Node::All => Node::All,
            Node::AtLeast { min, kids } => Node::AtLeast { min: *min, kids: kids.iter().map(|k| k.remap(to)).collect() },
        }
    }

    /// Whether every row this node matches holds one of its plan terms (so only blocks where a
    /// term occurs need be read).
    pub(crate) fn needs_term(&self) -> bool {
        match self {
            Node::Term(_) | Node::Pos(PosNode::Phrase(_)) => true,
            Node::Pos(PosNode::Span { presence, .. }) => presence.needs_term(),
            Node::Pos(PosNode::AnyTerm) => false,
            Node::And(ks) => ks.iter().any(Node::needs_term),
            Node::Or(ks) => ks.iter().all(Node::needs_term),
            Node::Not(_) | Node::All => false,
            Node::AtLeast { min, kids } => msm::needs_term(&kids.iter().map(Node::needs_term).collect::<Vec<_>>(), *min),
        }
    }
}

impl<'q> Plan<'q> {
    fn new(q: &'q Query) -> Plan<'q> {
        let mut terms = q.positive_terms();
        let n_pos = terms.len();
        let mut slot: HashMap<&str, usize> = terms.iter().enumerate().map(|(i, &t)| (t, i)).collect();
        // boosts are the terms' weights, folded into idf (`positive_weighted`), so a shape sees
        // what they boost: an OR of terms, boosted or not, is flat, an AND of them is one AND
        fn bare(mut q: &Query) -> &Query {
            while let Query::Boost(b, _) = q {
                q = b;
            }
            q
        }
        let flat = |qs: &[Query]| qs.iter().all(|q| matches!(bare(q), Query::Term(_)));
        // Terms and phrases (of at least one term) ANDed: one AND of every term, plus adjacency.
        let leaves = |qs: &[Query]| qs.iter().all(|q| matches!(bare(q), Query::Term(_)) || matches!(bare(q), Query::Phrase(ts) if !ts.is_empty()));
        let phrases = |qs: &[Query]| {
            let longer = qs.iter().filter_map(|q| match bare(q) {
                Query::Phrase(ts) if ts.len() > 1 => Some(ts.iter().map(|t| slot[t.as_str()]).collect()),
                _ => None,
            });
            longer.collect::<Vec<Vec<usize>>>()
        };
        let shape = match q {
            Query::Term(_) => Shape::Any,
            Query::Or(qs) if flat(qs) => Shape::Any,
            Query::Phrase(ts) if ts.len() == 1 => Shape::Any,
            Query::Phrase(ts) if !ts.is_empty() => Shape::All(phrases(std::slice::from_ref(q))),
            Query::And(qs) if leaves(qs) => Shape::All(phrases(qs)),
            q => Shape::Tree(Node::new(q, &mut terms, &mut slot)),
        };
        Plan { terms, n_pos, shape, positional: q.is_positional() }
    }
}

/// A plan resolved in one segment: each plan term present there (idf set for the positive ones),
/// and whether the segment can match at all.
struct SegPlan<'a> {
    terms: Vec<Option<QTerm<'a>>>,
    live: bool,
}

/// Checks the query and the segments, without reading their lexicons; the query's plan, or None
/// when there are no segments.
fn validate<'q>(segs: &[SegView], field: u16, q: &'q Query) -> io::Result<Option<Plan<'q>>> {
    q.check()?;
    if segs.iter().any(|(s, del)| !del.is_empty() && del.len() != s.rows().div_ceil(64)) {
        return Err(bad_input("an excluded-rows bitset needs one bit per row: rows.div_ceil(64) words, or none"));
    }
    // the parts that have the field (in the others it is NULL)
    let mut fs = segs.iter().filter_map(|(s, _)| s.fields.get(field as usize));
    let Some(first) = fs.next() else { return Ok(None) };
    if fs.clone().any(|f| f.stats.params != first.stats.params) {
        return Err(refuse("params-mismatch", format!("segments whose field {field} was built with different k1/b can't be searched together")));
    }
    let plan = Plan::new(q);
    if plan.positional && std::iter::once(first).chain(fs).any(|f| !f.has_positions()) {
        return Err(refused(io::ErrorKind::Unsupported, "phrase-needs-positions", "phrase queries need segments that store positions", None));
    }
    Ok(Some(plan))
}

/// Checks the query and segments and resolves the query in each segment, with the statistics over
/// all of them. None when nothing can match.
fn prepare<'q, 'a>(segs: &'a [SegView<'a>], field: u16, q: &'q Query, ext: Option<&CollectionStats>) -> io::Result<Option<(Plan<'q>, Stats, Vec<SegPlan<'a>>)>> {
    let Some(plan) = validate(segs, field, q)? else { return Ok(None) };
    let fs = || segs.iter().filter_map(|(s, _)| s.fields.get(field as usize));
    let params = fs().next().expect("validate found the field").stats.params;
    let metas: Vec<Vec<Option<seg::Meta>>> = segs.iter().map(|(s, _)| plan.terms.iter().map(|t| s.lookup_in(field, t.as_bytes())).collect()).collect();
    let df: Vec<usize> = (0..plan.n_pos).map(|j| metas.iter().map(|m| m[j].map_or(0, |m| m.df as usize)).sum()).collect();
    let all_needed = matches!(plan.shape, Shape::All(_));
    if df.iter().all(|&d| d == 0) || (all_needed && df.contains(&0)) {
        return Ok(None); // also when there are no positive terms
    }
    // ponytail: left-out rows count toward n, df and avgdl until a merge drops them, as in Lucene;
    // exact live statistics would need each left-out row's terms.
    let (all, df) = match ext {
        // the field's non-NULL rows, excluded ones included
        None => (Stats::new(fs().map(|f| f.stats.n as usize).sum(), fs().map(|f| f.stats.total_len).sum(), params), df),
        Some(ext) => {
            let ext = ext.fields.get(&field).ok_or_else(|| refuse("stats-missing-term", format!("the collection statistics lack field {field}")))?;
            let df = (0..plan.n_pos).map(|j| ext.df.get(plan.terms[j]).map(|&d| d as usize)).collect::<Option<Vec<usize>>>();
            let df = df.ok_or_else(|| refuse("stats-missing-term", "the collection statistics lack a term of the query"))?;
            (Stats::new(ext.rows as usize, ext.total_len, params), df)
        }
    };
    let sps = segs
        .iter()
        .zip(&metas)
        .map(|((s, _), metas)| {
            let term = |(j, m): (usize, &Option<seg::Meta>)| m.map(|m| QTerm { p: s.postings(&m), idf: df.get(j).map_or(0.0, |&df| all.idf(df)) });
            let terms: Vec<Option<QTerm>> = metas.iter().enumerate().map(term).collect();
            let positive = &terms[..plan.n_pos];
            let live = if all_needed { positive.iter().all(Option::is_some) } else { positive.iter().any(Option::is_some) };
            SegPlan { terms, live }
        })
        .collect();
    Ok(Some((plan, all, sps)))
}

/// The live rows of `segs` as one new segment, ids kept, in the first segment's row order (by
/// length, or segment by segment). The segments must share params, and either all keep positions
/// or none do.
#[cfg(test)]
pub(crate) fn merge(segs: &[SegView]) -> io::Result<Index> {
    Ok(merged(segs, None, prepared::Ties::Inputs, None, 1, NEVER)?.finish())
}

/// `merge` written straight to a file at `path`, on `threads` threads (0: one per core), holding a
/// few batches of terms per thread in memory rather than the whole result. `scratch` is a directory
/// for its temporary files. The file is the same whatever the number of threads.
pub(crate) fn merge_to(segs: &[SegView], scratch: &Path, path: &Path, threads: usize) -> io::Result<()> {
    merged(segs, None, prepared::Ties::Inputs, Some((scratch, path, None)), threads, NEVER)?.finish_durable_file()
}

/// The segment byte formats this build reads (`SegmentInfo::format_version`).
pub const SEGMENT_FORMATS: RangeInclusive<u32> = seg::VERSION..=seg::VERSION;
/// The exclusion byte formats this build reads.
pub const EXCLUSION_FORMATS: RangeInclusive<u32> = exclusion::VERSION..=exclusion::VERSION;

/// Bytes in a format this build doesn't read: the payload of their `InvalidData` error, so a host
/// can tell "rebuild needed" from corruption (`e.get_ref().and_then(|e| e.downcast_ref())`).
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incompatible {
    /// `"segment"` or `"exclusion"`.
    pub what: &'static str,
    pub found: u32,
    pub supported: RangeInclusive<u32>,
}

impl std::fmt::Display for Incompatible {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} format version {}; this build reads versions {} to {}", self.what, self.found, self.supported.start(), self.supported.end())
    }
}

impl std::error::Error for Incompatible {}

pub(crate) fn incompatible(what: &'static str, found: u32, supported: RangeInclusive<u32>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Diagnostic::Incompatible(Incompatible { what, found, supported }))
}

/// What `merge_plan` needs to know about a segment.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentStats {
    pub rows: u64,
    pub excluded: u64,
    pub bytes: u64,
}

impl SegmentStats {
    pub fn new(rows: u64, excluded: u64, bytes: u64) -> SegmentStats {
        SegmentStats { rows, excluded, bytes }
    }
}

/// Which segments to merge, given segments oldest first: disjoint groups of consecutive segments,
/// each to become one segment (in order, replacing the group where it stood). A group of one
/// rewrites a segment whose excluded share is past `rewrite_excluded_fraction`, dropping those rows.
///
/// Applied after every appended segment, it keeps O(log rows) segments and rewrites each row
/// O(log rows) times: it merges the longest run of newest segments whose oldest holds no more live
/// rows than all the newer ones together, so afterwards every segment holds more live rows than
/// all newer ones, and each rewrite after a row's first at least doubles the segment it is in.
pub fn merge_plan(segs: &[SegmentStats], rewrite_excluded_fraction: f64) -> Vec<Vec<usize>> {
    let live: Vec<u64> = segs.iter().map(|s| s.rows.saturating_sub(s.excluded)).collect();
    let mut newer = vec![0u64; segs.len() + 1]; // newer[i]: live rows of segments after i
    for i in (0..segs.len()).rev() {
        newer[i] = newer[i + 1] + if i + 1 < segs.len() { live[i + 1] } else { 0 };
    }
    let tail = (0..segs.len().saturating_sub(1)).find(|&i| live[i] <= newer[i]);
    let mut groups: Vec<Vec<usize>> = segs
        .iter()
        .enumerate()
        .take(tail.unwrap_or(segs.len()))
        .filter(|(_, s)| s.excluded > 0 && s.excluded as f64 > rewrite_excluded_fraction * s.rows as f64)
        .map(|(i, _)| vec![i])
        .collect();
    groups.extend(tail.map(|i| (i..segs.len()).collect()));
    groups
}

/// One segment from several: their unexcluded rows, ids kept. Its heap use stays within
/// `max(memory, memory_needed())` bytes when it has a scratch directory for postings and
/// positions; mapped inputs and scratch files don't count.
///
/// Rows go by length, and rows of one length part after part, each part's in its own order, unless
/// the parts are one build's (`as_one_build`).
pub struct Merge {
    parts: Vec<Part>,
    threads: usize,
    memory: Option<usize>,
    scratch: Option<std::path::PathBuf>,
    stop: Option<Box<dyn Fn() -> bool + Send>>,
    schema: Option<Arc<Schema>>, // the index's current one (`in_schema`)
    ties: prepared::Ties,
}

impl Merge {
    /// Checks the parts: they must share k1/b and agree on positions (`InvalidInput`), and each
    /// exclusion must be its segment's. The output keeps the tuning of the first part that a field
    /// orders; where none is, the rows stay part after part (`order=added`). Pass parts oldest first.
    pub fn new(parts: Vec<Part>) -> io::Result<Merge> {
        check_inputs(parts.len())?;
        if let Some(p) = parts.iter().find(|p| p.exclusion.as_ref().is_some_and(|e| !e.belongs_to(p.segment.index()))) {
            return Err(refuse("exclusion-foreign", format!("a part's exclusion belongs to another segment than its own ({} rows)", p.segment.index().rows())));
        }
        // a part without a text field has no k1/b or positions to disagree on
        let mut texts = parts.iter().map(|p| p.segment.index()).filter(|i| !i.fields.is_empty());
        if let Some(first) = texts.next() {
            if texts.clone().any(|i| i.params() != first.params()) {
                return Err(refuse("params-mismatch", "segments built with different k1/b can't be merged"));
            }
            if texts.any(|i| i.has_positions() != first.has_positions()) {
                return Err(bad_input("segments with and without positions can't be merged: phrases would stop working"));
            }
        }
        Ok(Merge { parts, threads: 1, memory: None, scratch: None, stop: None, schema: None, ties: prepared::Ties::Inputs })
    }

    /// The fewest heap bytes the merge needs: about 80 per input row, the output's lexicon, what
    /// the largest term's live postings and positions take while it is merged, and the largest
    /// column's streaming state (write buffers, block statistics, dictionary maps; never its
    /// values' bytes); never the parts' total size. That holds with a scratch directory
    /// (`scratch`), where postings, positions and columns go while the segment is assembled;
    /// without one they are held in memory too.
    /// Reads the parts' postings to find their largest term.
    /// `new` under the index's current schema, as `Search::in_schema`; the merged segment
    /// records the schema's identity and order field.
    pub fn in_schema(schema: Arc<Schema>, parts: Vec<Part>) -> io::Result<Merge> {
        check_schema(&schema, parts.iter().map(|p| p.segment.index()))?;
        let mut m = Merge::new(parts)?;
        m.schema = Some(schema);
        Ok(m)
    }

    pub fn memory_needed(&self) -> usize {
        merge_needs(&views(&self.parts), self.threads)
    }

    /// The parts are the files that the scanners of one build wrote: the output is the segment that one
    /// builder given all their rows would write, whichever scanner had which. Rows of one length go by
    /// id, and so do all rows if there is no text field. Where the schema names no order field, it is
    /// the one that is longest over all the rows. (Files built as `order=added` stay part after part.)
    ///
    /// Only a build needs this. It costs more where the parts' ids lie among each other's, so other
    /// merges don't ask for it, and `prepare` refuses it (`InvalidInput`).
    pub fn as_one_build(mut self) -> Merge {
        self.ties = prepared::Ties::Ids;
        self
    }

    /// The most threads the merge may start (default 1). Batches of terms are encoded on them and
    /// written in order, so the output is the same whatever the number; host closures are still
    /// called only from the calling thread. More threads need more memory (`memory_needed`).
    pub fn threads(mut self, n: usize) -> Merge {
        self.threads = n.max(1);
        self
    }

    /// The heap budget. `write_to` fails with `OutOfMemory`, writing nothing, if it is below
    /// `memory_needed()`, and with `InvalidInput` if no `scratch` directory is set (without one,
    /// postings and positions are held in memory, and no budget could hold).
    pub fn memory(mut self, bytes: usize) -> Merge {
        self.memory = Some(bytes);
        self
    }

    /// Where the merge may put temporary files: it creates them under names of its own and removes
    /// them before returning.
    pub fn scratch(mut self, dir: &Path) -> Merge {
        self.scratch = Some(dir.to_path_buf());
        self
    }

    /// Calls `f` between batches of terms; the merge fails with `Interrupted` as soon as it returns true.
    pub fn interrupt(mut self, f: impl Fn() -> bool + Send + 'static) -> Merge {
        self.stop = Some(Box::new(f));
        self
    }

    /// Writes the merged segment to `out`, front to back, and says what it wrote.
    pub fn write_to(self, out: &mut impl Write) -> io::Result<SegmentInfo> {
        let views = views(&self.parts);
        self.admit(&views)?;
        let stop = self.stop.unwrap_or_else(|| Box::new(|| false));
        let Some(dir) = &self.scratch else {
            let seg = merged_in_memory(&views, self.schema.as_deref(), self.ties, self.threads, &*stop)?;
            seg.write_to(out)?;
            return Ok(seg.info());
        };
        // The segment is assembled as a file under the scratch directory (its header is written last,
        // which needs a seek), then copied to `out` front to back; the directory goes with it.
        let tmp = seg::TempDir::new_in(dir, "merge")?;
        let path = tmp.0.join("merged.seg");
        merged(&views, self.schema.as_deref(), self.ties, Some((&tmp.0, &path, Some(&tmp.1))), self.threads, &*stop)?.finish_scratch_file()?;
        let info = Segment::open(&path)?.info();
        io::copy(&mut File::open(&path)?, out)?;
        Ok(info)
    }

    /// The merged segment, held in memory: `write_to`'s path without a scratch directory
    /// (postings and positions in memory too), returning the segment rather than writing it.
    /// `Segment::write_to` then writes exactly the bytes `write_to` would. A scratch directory or
    /// a memory budget (which holds only with one) is refused (`InvalidInput`), before anything
    /// is merged.
    pub fn finish(self) -> io::Result<Segment> {
        if self.scratch.is_some() || self.memory.is_some() {
            return Err(bad_input("Merge::finish holds the merged segment, its postings and positions in memory, where neither a scratch directory nor a memory budget applies: use write_to for those"));
        }
        let stop = self.stop.unwrap_or_else(|| Box::new(|| false));
        merged_in_memory(&views(&self.parts), self.schema.as_deref(), self.ties, self.threads, &*stop)
    }

    /// W0's admission, before anything is merged: a budget needs a scratch directory, and must
    /// cover `memory_needed()` (its own term walk).
    fn admit(&self, views: &[SegView]) -> io::Result<()> {
        if self.memory.is_some() && self.scratch.is_none() {
            return Err(bad_input("a merge's memory budget holds only with a scratch directory: set Merge::scratch too"));
        }
        if let Some(budget) = self.memory {
            let need = merge_needs(views, self.threads);
            if budget < need {
                return Err(refused(io::ErrorKind::OutOfMemory, "merge-memory-budget", format!("this merge needs {need} bytes of memory, {budget} given"), None));
            }
        }
        Ok(())
    }
}

/// `Merge::memory_needed` for these inputs on `threads` threads.
fn merge_needs(segs: &[SegView], threads: usize) -> usize {
    const PER_ROW: usize = 80; // the row maps, ids, lengths and their columns, with growth slack
    const PER_POSTING: usize = 64; // (row, tf, at) and row and tf arrays while a term is merged, encoded, slack
    const PER_POSITION: usize = 32; // its copy, its sorted copy, encoded, slack
    const ENCODED_POSTING: usize = 16; // a batch's encoded postings and positions, with growth slack
    const ENCODED_POSITION: usize = 8;
    const FIXED: usize = 8 << 20; // write buffers and the like
    let rows: usize = segs.iter().map(|s| s.0.rows()).sum();
    let lexicon: usize = segs.iter().map(|s| s.0.lexicon_bytes()).sum::<usize>() * 3;
    // the batches `merged` cuts the terms into, and how many are held at once
    let input: u64 = segs.iter().map(|s| s.0.size_bytes() as u64).sum();
    let batches = (8 * threads as u64).max(input / MERGE_BATCH) as usize;
    let cuts = segs.iter().map(|s| s.0).max_by_key(|s| s.terms_count()).map_or_else(Vec::new, |s| s.cuts(batches));
    let held = if threads == 1 { 1 } else { 2 * threads + 1 };
    let (mut batch, mut batch_bytes, mut largest_batch) = (0, 0usize, 0usize);
    // the largest term's postings and positions, over every input
    let mut iters: Vec<seg::TermIter> = segs.iter().map(|s| s.0.terms()).collect();
    let mut heads: Vec<Option<seg::Meta>> = iters.iter_mut().map(|it| it.next()).collect();
    let (mut name, mut largest) = (Vec::new(), 0usize);
    loop {
        let smallest = (0..segs.len()).filter(|&s| heads[s].is_some()).min_by(|&a, &b| iters[a].term().cmp(iters[b].term()));
        let Some(first) = smallest else { break };
        name.clear();
        name.extend_from_slice(iters[first].term());
        let (mut postings, mut positions) = (0usize, 0usize);
        for s in 0..segs.len() {
            let Some(meta) = heads[s].filter(|_| iters[s].term() == &name[..]) else { continue };
            postings += meta.df as usize;
            if segs[s].0.fields[meta.field as usize].has_positions() {
                segs[s].0.postings(&meta).for_each(segs[s].0.blocks(), |_, tf, _| positions += tf as usize);
            }
            heads[s] = iters[s].next();
            #[cfg(feature = "oracle")]
            oracle::term_walked();
        }
        largest = largest.max(postings * PER_POSTING + positions * PER_POSITION);
        while cuts.get(batch).is_some_and(|cut| name[..] >= cut[..]) {
            (batch, batch_bytes) = (batch + 1, 0);
        }
        batch_bytes += name.len() + postings * ENCODED_POSTING + positions * ENCODED_POSITION;
        largest_batch = largest_batch.max(batch_bytes);
    }
    // the column part: one column at a time, streamed (`column::merge_column_needs`)
    let live: usize = segs.iter().map(|(s, del)| s.rows() - del.iter().map(|w| w.count_ones() as usize).sum::<usize>()).sum();
    let ncols = segs.iter().map(|s| s.0.columns.len()).max().unwrap_or(0);
    let columns = (0..ncols).map(|c| column::merge_column_needs(&segs.iter().map(|s| s.0.columns.get(c)).collect::<Vec<_>>(), live)).max().unwrap_or(0);
    rows * PER_ROW + lexicon + threads * largest + held * largest_batch + FIXED + columns
}

/// Terms of about this many bytes of input are merged as one batch.
const MERGE_BATCH: u64 = 16 << 20;

/// A merge without a scratch directory: the segment assembled in memory (`Merge::write_to`'s
/// path without one, and `Merge::finish`).
fn merged_in_memory(segs: &[SegView], schema: Option<&Schema>, ties: prepared::Ties, threads: usize, stop: &dyn Fn() -> bool) -> io::Result<Segment> {
    Ok(Segment(Arc::new(merged(segs, schema, ties, None, threads, stop)?.finish())))
}

#[allow(clippy::too_many_arguments)]
fn merged(segs: &[SegView], schema: Option<&Schema>, ties: prepared::Ties, file: Option<(&Path, &Path, Option<&seg::Held>)>, threads: usize, stop: &dyn Fn() -> bool) -> io::Result<seg::Assembler> {
    let Some(&(first, _)) = segs.first() else {
        // no rows: the schema's segment (its identity, fields and columns), else today's one field
        let field = |cfg: seg::FieldCfg| seg::FieldInput { cfg, dl: Vec::new(), nulls: None, ext: Vec::new() };
        let (meta, inputs, columns) = match schema {
            Some(s) => (
                seg::SegMeta { schema: s.id, order_field: s.order_field.or((!s.fields.is_empty()).then_some(0)) },
                s.fields.iter().map(|f| field(seg::FieldCfg::of(f))).collect(),
                s.columns.iter().map(|c| crate::column::Out::Mem(crate::column::ColumnData::build(c.clone(), false, &[]))).collect(),
            ),
            None => {
                let cfg = seg::FieldCfg { params: Params::default(), positions: true, gaps: PositionGaps::Collapse, analyzer: String::new(), search_analyzer: String::new() };
                (seg::SegMeta { schema: SchemaId::default(), order_field: Some(0) }, vec![field(cfg)], Vec::new())
            }
        };
        let asm = seg::Assembler::new(Order::default(), meta, inputs, columns, Vec::new());
        return match file {
            Some((scratch, path, out)) => asm.to_file(scratch, path, out),
            None => Ok(asm),
        };
    };
    // The output's fields: the schema's (a part built before some of them reads NULL there), or
    // the parts' own, which must then be the same.
    let nf = schema.map_or(first.fields.len(), |s| s.fields.len());
    if schema.is_none() && segs.iter().any(|s| s.0.fields.len() != nf) {
        return Err(bad_input("segments with different text fields merge only under the index's current schema: Merge::in_schema"));
    }
    let mut cfgs = Vec::with_capacity(nf);
    for f in 0..nf {
        let mut have = segs.iter().filter_map(|s| s.0.fields.get(f));
        let cfg = match have.next() {
            Some(fd) => fd.cfg.clone(),
            None => seg::FieldCfg::of(&schema.expect("fields past the parts' come from a schema").fields[f]),
        };
        if have.clone().any(|fd| fd.cfg.params != cfg.params) {
            return Err(refuse("params-mismatch", "segments built with different k1/b can't be merged"));
        }
        if have.any(|fd| fd.has_positions() != cfg.positions) {
            return Err(bad_input("segments with and without positions can't be merged: phrases would stop working"));
        }
        cfgs.push(cfg);
    }
    // A one-field part's lexicon keys have no field; in a merge into several fields they get field 0's.
    let pre: Vec<&[u8]> = segs.iter().map(|s| if nf > 1 && !s.0.multi() { &[0u8, 0][..] } else { &[][..] }).collect();
    let key_cmp = |a: (&[u8], &[u8]), b: &[u8]| a.0.iter().chain(a.1).cmp(b.iter());
    if segs.iter().any(|(s, del)| !del.is_empty() && del.len() != s.rows().div_ceil(64)) {
        return Err(bad_input("an excluded-rows bitset needs one bit per row: rows.div_ceil(64) words, or none"));
    }
    let (order, meta) = prepared::output_order(segs, schema, ties);
    let by = meta.order_field.unwrap_or(0) as usize;
    // Every live row as (length in the order field, segment, row), in its new order.
    let most = segs.iter().map(|s| s.0.rows()).sum();
    let (mut rows, mut ids) = (Vec::with_capacity(most), Vec::with_capacity(most));
    prepared::new_order(segs, order, ties, by, &mut rows, &mut ids, &mut prepared::HostTicker::new(stop))?;
    if rows.len() >= u32::MAX as usize {
        return Err(refuse("builder-limit", "a segment holds at most 2^32 - 1 rows"));
    }
    const GONE: u32 = u32::MAX;
    let mut new_of: Vec<Vec<u32>> = segs.iter().map(|s| vec![GONE; s.0.rows()]).collect();
    rows.iter().enumerate().for_each(|(new, &(_, s, r))| new_of[s as usize][r as usize] = new as u32);
    let out_pos: Vec<bool> = cfgs.iter().map(|c| c.positions).collect();
    let inputs = cfgs
        .into_iter()
        .enumerate()
        .map(|(f, cfg)| {
            let at = |&(_, s, _): &(u32, u32, u32)| segs[s as usize].0.fields.get(f);
            let null = |x: &(u32, u32, u32)| at(x).is_none_or(|fd| fd.is_null(x.2 as usize));
            let nulls = segs.iter().any(|s| s.0.fields.get(f).is_none_or(|fd| fd.has_nulls())).then(|| rows.iter().map(null).collect());
            let ext = rows.iter().enumerate().filter_map(|(new, x)| at(x)?.extent(x.2 as usize).map(|e| (new as u32, e))).collect();
            seg::FieldInput { cfg, dl: rows.iter().map(|x| at(x).map_or(0, |fd| fd.dl(x.2 as usize))).collect(), nulls, ext }
        })
        .collect();
    // columns: the schema's, or the parts' own (which must agree); a part without one reads NULL
    let nc = schema.map_or(first.columns.len(), |s| s.columns.len());
    if schema.is_none() && segs.iter().any(|s| s.0.columns.len() != nc) {
        return Err(bad_input("segments with different columns merge only under the index's current schema: Merge::in_schema"));
    }
    let mut columns = Vec::with_capacity(nc);
    let dir = match file {
        Some((scratch, _, _)) if nc > 0 => Some(Arc::new(seg::TempDir::new_in(scratch, "columns")?)),
        _ => None,
    };
    for c in 0..nc {
        let spec = match (segs.iter().find_map(|s| s.0.columns.get(c)), schema) {
            (Some(col), _) => col.spec.clone(),
            (None, Some(s)) => s.columns[c].clone(),
            (None, None) => unreachable!("the parts have the column"),
        };
        if segs.iter().any(|s| s.0.columns.get(c).is_some_and(|col| col.spec != spec)) {
            return Err(bad_input(format!("segments whose column {c} differs in kind can't be merged")));
        }
        let impure = segs.iter().any(|s| s.0.columns.get(c).is_some_and(|col| col.impure));
        // streamed: read in place from the parts, written through buffers (into the scratch
        // directory when there is one), one column at a time
        let inputs: Vec<Option<&column::ColumnData>> = segs.iter().map(|s| s.0.columns.get(c)).collect();
        columns.push(column::merge_column(&spec, impure, &inputs, &rows, dir.as_ref(), &format!("column-{c}"))?);
        if stop() {
            return Err(interrupted());
        }
    }
    let mut asm = seg::Assembler::new(order, meta, inputs, columns, ids);
    if let Some((scratch, path, out)) = file {
        asm = asm.to_file(scratch, path, out)?;
    }

    // The terms come in batches, cut at terms of the largest lexicon: batch i runs from cut i - 1
    // (or the start) up to cut i (or the end).
    let threads = if threads == 0 { std::thread::available_parallelism().map_or(1, |n| n.get()) } else { threads };
    let input: u64 = segs.iter().map(|s| s.0.size_bytes() as u64).sum();
    let batches = (8 * threads as u64).max(input / MERGE_BATCH) as usize;
    // cut points, as output keys
    let cuts: Vec<Vec<u8>> = match (0..segs.len()).max_by_key(|&s| segs[s].0.terms_count()) {
        Some(s) => segs[s].0.cuts(batches).into_iter().map(|c| [pre[s], &c[..]].concat()).collect(),
        None => Vec::new(),
    };
    let enc = asm.encoder();
    let encode = |batch: usize, out: &mut seg::Encoded| {
        let (from, to) = (batch.checked_sub(1).map(|i| &cuts[i][..]), cuts.get(batch).map(|c| &c[..]));
        // Every term of every segment in the batch, in order: the segments' sorted lexicons, merged.
        // A part whose keys get a prefix starts after it, and has nothing past field 0.
        let mut iters: Vec<seg::TermIter> = segs
            .iter()
            .zip(&pre)
            .map(|(s, p)| match from {
                None => s.0.terms(),
                Some(f) if f.starts_with(p) => s.0.terms_from(&f[p.len()..]),
                Some(f) if f < *p => s.0.terms(),
                Some(_) => s.0.terms_from(&[0xff; 4]).past_end(),
            })
            .collect();
        let mut heads: Vec<Option<seg::Meta>> = iters.iter_mut().map(|it| it.next()).collect();
        // One term's live postings as (new row, tf, where its positions start in `at`).
        let (mut name, mut pairs, mut at, mut buf) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut term_rows, mut tfs, mut sorted) = (Vec::new(), Vec::new(), Vec::new());
        loop {
            let key = |s: usize| (pre[s], iters[s].term());
            let smallest = (0..segs.len()).filter(|&s| heads[s].is_some()).min_by(|&a, &b| key(a).0.iter().chain(key(a).1).cmp(key(b).0.iter().chain(key(b).1)));
            let Some(first) = smallest.filter(|&s| to.is_none_or(|to| key_cmp(key(s), to).is_lt())) else { break };
            name.clear();
            name.extend_from_slice(pre[first]);
            name.extend_from_slice(iters[first].term());
            pairs.clear();
            at.clear();
            for s in 0..segs.len() {
                let Some(meta) = heads[s].filter(|_| key_cmp((pre[s], iters[s].term()), &name).is_eq()) else { continue };
                let (p, mut cursor) = (segs[s].0.postings(&meta), seg::PosCursor::default());
                let positions = segs[s].0.fields[meta.field as usize].has_positions();
                p.for_each(segs[s].0.blocks(), |row, tf, i| {
                    if new_of[s][row as usize] != GONE {
                        pairs.push((new_of[s][row as usize], tf, at.len()));
                        if positions {
                            p.positions(i, tf, &mut cursor, &mut buf);
                            at.extend_from_slice(&buf);
                        }
                    }
                });
                heads[s] = iters[s].next();
                #[cfg(feature = "oracle")]
                oracle::term_walked();
            }
            if pairs.is_empty() {
                continue; // a term with no live rows is left out
            }
            if order == Order::Length {
                pairs.sort(); // each segment's rows arrive in order: a stable sort merges those runs
            }
            term_rows.clear();
            tfs.clear();
            sorted.clear();
            let positions = out_pos[seg::key_field(&name, nf > 1) as usize];
            for &(row, tf, start) in &pairs {
                term_rows.push(row);
                tfs.push(tf);
                if positions {
                    sorted.extend_from_slice(&at[start..start + tf as usize]);
                }
            }
            enc.term(out, &name, &term_rows, &tfs, &sorted);
        }
    };
    let batches = cuts.len() + 1;

    if threads == 1 {
        let mut e = seg::Encoded::default();
        for batch in 0..batches {
            if stop() {
                return Err(interrupted());
            }
            e.clear();
            encode(batch, &mut e);
            asm.append(&e)?;
        }
        return Ok(asm);
    }

    // Workers take batches in order and encode them; this thread appends them in order. A worker
    // waits while its batch is `window` or more ahead of the next to append, which bounds memory.
    let window = 2 * threads;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let appended = (std::sync::Mutex::new((0, false)), std::sync::Condvar::new()); // (batches appended, stop)
    let mut panicked = None;
    let done = std::thread::scope(|scope| {
        let (send, recv) = std::sync::mpsc::channel();
        for _ in 0..threads.min(batches) {
            let (send, encode, next, appended) = (send.clone(), &encode, &next, &appended);
            scope.spawn(move || loop {
                let batch = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if batch >= batches {
                    return;
                }
                let mut state = appended.0.lock().expect("no one panics holding it");
                while !state.1 && batch >= state.0 + window {
                    state = appended.1.wait(state).expect("no one panics holding it");
                }
                if state.1 {
                    return;
                }
                drop(state);
                let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut e = seg::Encoded::default();
                    encode(batch, &mut e);
                    e
                }));
                if send.send((batch, e)).is_err() {
                    return; // the appender stopped
                }
            });
        }
        drop(send);
        let mut ready: Vec<Option<seg::Encoded>> = (0..batches).map(|_| None).collect();
        let (mut at, mut done) = (0, Ok(()));
        while at < batches && done.is_ok() && panicked.is_none() {
            let (batch, e) = recv.recv().expect("a worker holds every batch not yet appended");
            match e {
                Ok(e) => ready[batch] = Some(e),
                Err(p) => panicked = Some(p),
            }
            while let Some(e) = ready.get_mut(at).and_then(Option::take).filter(|_| done.is_ok()) {
                // the host's check stays on this thread; if it panics, the workers are told to stop
                // first (below), and the panic is raised once they have
                done = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(stop)) {
                    Ok(true) => Err(interrupted()),
                    Ok(false) => asm.append(&e),
                    Err(p) => {
                        panicked = Some(p);
                        Err(interrupted())
                    }
                };
                at += 1;
                appended.0.lock().expect("no one panics holding it").0 = at;
                appended.1.notify_all();
            }
        }
        appended.0.lock().expect("no one panics holding it").1 = true; // workers waiting stop
        appended.1.notify_all();
        done
    });
    if let Some(p) = panicked {
        std::panic::resume_unwind(p);
    }
    done.map(|()| asm)
}

/// Builds a segment file at `path` from `docs` (id and text), on `threads` threads, in memory that
/// doesn't grow with the corpus: rows are indexed a batch at a time into temporary segments under
/// `<path>.parts`, each by a builder from `builder`, and those are merged straight into the file.
pub fn build_file(
    path: impl AsRef<Path>,
    docs: impl Iterator<Item = io::Result<(u64, String)>>,
    builder: impl Fn() -> io::Result<Builder> + Sync,
    threads: usize,
) -> io::Result<()> {
    build_batched(path.as_ref(), docs, builder, threads, 64 << 20)
}

/// `build_file` with `batch` bytes of text per temporary segment.
fn build_batched(
    path: &Path,
    docs: impl Iterator<Item = io::Result<(u64, String)>>,
    builder: impl Fn() -> io::Result<Builder> + Sync,
    threads: usize,
    batch_bytes: usize,
) -> io::Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parts = seg::TempDir::new_in(dir, "build")?; // removed when dropped, whatever happens
    build_in(&parts.0, path, docs, builder, threads, batch_bytes)
}

/// `build_batched` with its temporary files in the directory `parts`.
fn build_in(
    parts: &Path,
    path: &Path,
    docs: impl Iterator<Item = io::Result<(u64, String)>>,
    builder: impl Fn() -> io::Result<Builder> + Sync,
    threads: usize,
    batch_bytes: usize,
) -> io::Result<()> {
    let (send, recv) = std::sync::mpsc::sync_channel::<(usize, Vec<(u64, String)>)>(threads.max(1));
    let recv = std::sync::Mutex::new(recv);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let index = |i: usize, batch: Vec<(u64, String)>| -> io::Result<()> {
        let mut b = builder()?;
        for (id, text) in batch {
            b.add(id, &text)?;
        }
        b.finish()?.0.save(parts.join(format!("{i}.seg")))
    };
    let panicked = std::sync::Mutex::new(None); // the first worker panic, raised again at the end
    let work = || -> io::Result<()> {
        let mut result = Ok(());
        loop {
            let next = recv.lock().expect("no worker panics holding it").recv();
            let Ok((i, batch)) = next else { return result }; // the sender is done
            // After a failure, keep taking batches (and dropping them): the feeder must never wait
            // on a queue nobody empties. It stops at its next row.
            if result.is_ok() {
                result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| index(i, batch))).unwrap_or_else(|p| {
                    panicked.lock().expect("held only to store it").get_or_insert(p);
                    Err(io::Error::other("a builder panicked"))
                });
                failed.fetch_or(result.is_err(), std::sync::atomic::Ordering::Relaxed);
            }
        }
    };
    let n = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.max(1)).map(|_| scope.spawn(work)).collect();
        let (mut n, mut batch, mut bytes) = (0, Vec::new(), 0);
        let mut fed = Ok(());
        for doc in docs {
            if failed.load(std::sync::atomic::Ordering::Relaxed) {
                break; // reported below
            }
            match doc {
                Ok(doc) => {
                    bytes += doc.1.len();
                    batch.push(doc);
                }
                Err(e) => {
                    fed = Err(e);
                    break;
                }
            }
            if bytes >= batch_bytes {
                // a full queue blocks here, which is what bounds memory
                send.send((n, std::mem::take(&mut batch))).expect("workers take batches until the sender is dropped");
                (n, bytes) = (n + 1, 0);
            }
        }
        if !batch.is_empty() {
            send.send((n, batch)).expect("workers take batches until the sender is dropped");
            n += 1;
        }
        drop(send);
        let done: io::Result<()> = workers.into_iter().try_for_each(|w| w.join().expect("workers catch their panics"));
        fed.and(done).map(|()| n)
    });
    if let Some(p) = panicked.into_inner().expect("no one panics holding it") {
        std::panic::resume_unwind(p);
    }
    let n = n?;
    let segs = (0..n).map(|i| Index::open(parts.join(format!("{i}.seg")))).collect::<io::Result<Vec<Index>>>()?;
    match segs.len() {
        0 => builder()?.finish()?.0.save(path),
        _ => merge_to(&segs.iter().map(|s| (s, &[][..])).collect::<Vec<_>>(), parts, path, threads),
    }
}

#[derive(PartialEq)]
struct Hit(f32, u64);
impl Eq for Hit {}
impl Ord for Hit {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.total_cmp(&self.0).then(self.1.cmp(&o.1)) // reversed: the heap top is the lowest score
    }
}
impl PartialOrd for Hit {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

struct TopK {
    k: usize,
    heap: BinaryHeap<Hit>,
}

impl TopK {
    fn threshold(&self) -> f32 {
        self.heap.peek().map_or(f32::NEG_INFINITY, |h| h.0)
    }
    /// Whether `push` would keep this hit.
    fn takes(&self, row: u64, score: f32) -> bool {
        self.heap.len() < self.k || self.heap.peek().is_some_and(|worst| Hit(score, row) < *worst)
    }

    /// Ties on score go to the lower row, so results don't depend on the order blocks are visited.
    fn push(&mut self, row: u64, score: f32) {
        let hit = Hit(score, row);
        if self.heap.len() < self.k {
            self.heap.push(hit);
        } else if self.heap.peek().is_some_and(|worst| hit < *worst) {
            self.heap.pop();
            self.heap.push(hit);
        }
    }
    fn into_sorted(self) -> Vec<(u64, f32)> {
        self.heap.into_sorted_vec().into_iter().map(|Hit(s, r)| (r, s)).collect()
    }
}

#[cfg(feature = "python")]
mod py {
    use pyo3::prelude::*;
    use std::path::PathBuf;

    /// An index and the analyzer its text went through, which query text must go through too.
    #[pyclass(name = "Index", frozen)]
    struct PyIndex(super::Segment, super::Analyzer);

    fn options(analyzer: &super::Analyzer, k1: f64, b: f64, positions: bool) -> super::BuildOptions {
        let mut o = super::BuildOptions::default();
        (o.params, o.analyzer, o.positions) = (super::Params { k1, b }, analyzer.clone(), positions);
        o
    }

    /// `q` over this one segment.
    fn search(seg: &super::Segment, q: super::Query) -> std::io::Result<super::Search> {
        super::Search::new(vec![super::Part::new(seg.clone(), None)], q)
    }

    /// `terms` as given (a flat AND or OR, or a phrase), or `query` text parsed with `analyzer`:
    /// exactly one.
    fn query(analyzer: &super::Analyzer, terms: Option<Vec<String>>, and: bool, phrase: bool, text: Option<&str>) -> PyResult<super::Query> {
        match (terms, text) {
            (Some(t), None) if phrase => Ok(super::Query::Phrase(t)),
            (Some(t), None) => Ok(super::Query::words(&t.iter().map(String::as_str).collect::<Vec<_>>(), and)),
            (None, Some(text)) => Ok(super::Query::parse(analyzer, text)?),
            (None, None) => Err(pyo3::exceptions::PyValueError::new_err("pass terms or query")),
            (Some(_), Some(_)) => Err(pyo3::exceptions::PyValueError::new_err("pass terms or query, not both")),
        }
    }

    #[pymethods]
    impl PyIndex {
        // Takes any iterable of str and indexes it in one streaming pass, so the caller can stream a
        // corpus from disk; each string is borrowed only while it is being indexed. Row id = position.
        #[new]
        #[pyo3(signature = (docs, analyzer = "whitespace", k1 = 1.2, b = 0.75, positions = true))]
        fn new(docs: &Bound<'_, PyAny>, analyzer: &str, k1: f64, b: f64, positions: bool) -> PyResult<Self> {
            let analyzer = analyzer.parse::<super::Analyzer>()?;
            let mut builder = super::Builder::new(options(&analyzer, k1, b, positions))?;
            for (id, d) in docs.try_iter()?.enumerate() {
                builder.add(id as u64, d?.cast::<pyo3::types::PyString>()?.to_str()?)?;
            }
            Ok(PyIndex(builder.finish()?, analyzer))
        }

        /// Maps a file written by `save`; see `Index::open`. The analyzer isn't stored in the file:
        /// pass the one the index was built with.
        #[staticmethod]
        #[pyo3(signature = (path, analyzer = "whitespace"))]
        fn open(py: Python<'_>, path: PathBuf, analyzer: &str) -> PyResult<Self> {
            let analyzer = analyzer.parse::<super::Analyzer>()?;
            Ok(PyIndex(py.detach(|| super::Segment::open(path))?, analyzer))
        }

        fn save(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
            Ok(py.detach(|| self.0.index().save(path))?) // a built segment has no public writer
        }

        /// Raises OSError if any byte of an opened index differs from what was saved.
        fn verify(&self, py: Python<'_>) -> PyResult<()> {
            Ok(py.detach(|| self.0.verify())?)
        }

        // Searches release the GIL so concurrent Python threads run in parallel. `terms` are used
        // as given (ORed, ANDed with `conjunctive`, or one after another with `phrase`); `query` is
        // text in the query syntax, analyzed like the index. `exhaustive` scores every match instead
        // of stopping early, for checking results; it is slow.
        #[pyo3(signature = (terms = None, conjunctive = false, k = 10, exhaustive = false, query = None, phrase = false))]
        #[allow(clippy::too_many_arguments)]
        fn top_k(
            &self,
            py: Python<'_>,
            terms: Option<Vec<String>>,
            conjunctive: bool,
            k: usize,
            exhaustive: bool,
            query: Option<&str>,
            phrase: bool,
        ) -> PyResult<Vec<u64>> {
            let q = self::query(&self.1, terms, conjunctive, phrase, query)?;
            py.detach(|| {
                let s = search(&self.0, q)?;
                let hits = if exhaustive { s.exhaustive(k) } else { s.top_k(k) }?;
                Ok(hits.into_iter().map(|(r, _)| r).collect())
            })
        }

        #[pyo3(signature = (terms = None, conjunctive = false, query = None, phrase = false))]
        fn count(&self, py: Python<'_>, terms: Option<Vec<String>>, conjunctive: bool, query: Option<&str>, phrase: bool) -> PyResult<u64> {
            let q = self::query(&self.1, terms, conjunctive, phrase, query)?;
            Ok(py.detach(|| search(&self.0, q)?.count(&mut super::AllVisible))?)
        }

        fn size_bytes(&self) -> usize {
            self.0.info().bytes as usize
        }
    }

    /// A directory-backed index taking adds and deletes; see `Collection`.
    #[pyclass(name = "Collection", frozen)]
    struct PyCollection(super::Collection);

    #[pymethods]
    impl PyCollection {
        #[new]
        fn new(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
            Ok(PyCollection(py.detach(|| super::Collection::open(path))?))
        }

        /// Adds a row and returns its id; visible after `commit`.
        fn add(&self, doc: &str) -> PyResult<u64> {
            Ok(self.0.add(doc)?)
        }

        /// Adds rows from any iterable of str; returns their ids.
        fn add_many(&self, docs: &Bound<'_, PyAny>) -> PyResult<Vec<u64>> {
            docs.try_iter()?.map(|d| Ok(self.0.add(d?.cast::<pyo3::types::PyString>()?.to_str()?)?)).collect()
        }

        fn delete(&self, id: u64) {
            self.0.delete(id)
        }

        fn commit(&self, py: Python<'_>) -> PyResult<()> {
            Ok(py.detach(|| self.0.commit())?)
        }

        fn verify(&self, py: Python<'_>) -> PyResult<()> {
            Ok(py.detach(|| self.0.verify())?)
        }

        #[pyo3(signature = (terms, conjunctive = false, k = 10, exhaustive = false))]
        fn top_k(&self, py: Python<'_>, terms: Vec<String>, conjunctive: bool, k: usize, exhaustive: bool) -> PyResult<Vec<u64>> {
            let t: Vec<&str> = terms.iter().map(String::as_str).collect();
            let q = super::Query::words(&t, conjunctive);
            py.detach(|| {
                let hits = if exhaustive { self.0.top_k_exhaustive(&q, k) } else { self.0.top_k(&q, k) }?;
                Ok(hits.into_iter().map(|(r, _)| r).collect())
            })
        }

        #[pyo3(signature = (terms, conjunctive = false))]
        fn count(&self, py: Python<'_>, terms: Vec<String>, conjunctive: bool) -> PyResult<u64> {
            let t: Vec<&str> = terms.iter().map(String::as_str).collect();
            let q = super::Query::words(&t, conjunctive);
            Ok(py.detach(|| self.0.count(&q))?)
        }

        fn __len__(&self) -> usize {
            self.0.len() as usize
        }
    }

    /// Builds an index file at `path` from any iterable of str (row id = position), on `threads`
    /// threads (0: one per core), in memory that doesn't grow with the corpus. Open it with
    /// `Index.open`.
    #[pyfunction]
    #[pyo3(signature = (path, docs, analyzer = "whitespace", k1 = 1.2, b = 0.75, positions = true, threads = 0))]
    fn build(path: PathBuf, docs: &Bound<'_, PyAny>, analyzer: &str, k1: f64, b: f64, positions: bool, threads: usize) -> PyResult<()> {
        let analyzer = analyzer.parse::<super::Analyzer>()?;
        let threads = if threads == 0 { std::thread::available_parallelism().map_or(1, |n| n.get()) } else { threads };
        // Rows are pulled from Python on this thread (which holds the GIL); the workers never touch Python.
        // A Python error while iterating ends the build as a failed source does, so no file is
        // written; it is then raised as it was.
        let mut failed = None;
        let rows = docs.try_iter()?.enumerate().map(|(id, d)| {
            let text = d.and_then(|d| Ok(d.cast::<pyo3::types::PyString>()?.to_str()?.to_owned()));
            text.map(|text| (id as u64, text)).map_err(|e| {
                let msg = e.to_string();
                failed = Some(e);
                std::io::Error::other(msg)
            })
        });
        let builder = || super::Builder::new(options(&analyzer, k1, b, positions));
        let built = super::build_file(path, rows, builder, threads);
        match failed {
            Some(e) => Err(e),
            None => Ok(built?),
        }
    }

    /// The (start, end) byte offsets, in `text` as UTF-8, of the words that make it match `query`
    /// (text in the query syntax); see `highlight`. Like a search, it releases the GIL.
    #[pyfunction]
    #[pyo3(signature = (text, query, analyzer = "whitespace"))]
    fn highlight(py: Python<'_>, text: &str, query: &str, analyzer: &str) -> PyResult<Vec<(usize, usize)>> {
        let analyzer = analyzer.parse::<super::Analyzer>()?;
        let q = super::Query::parse(&analyzer, query)?;
        let spans = py.detach(|| super::highlight(&analyzer, &q, text));
        Ok(spans.into_iter().map(|span| (span.start, span.end)).collect())
    }

    /// The part of `text` with the most words that make it match `query`, each between `before`
    /// and `after`; see `snippet`. Like a search, it releases the GIL.
    #[pyfunction]
    #[pyo3(signature = (text, query, max_bytes = 150, before = "<b>", after = "</b>", analyzer = "whitespace"))]
    fn snippet(
        py: Python<'_>,
        text: &str,
        query: &str,
        max_bytes: usize,
        before: &str,
        after: &str,
        analyzer: &str,
    ) -> PyResult<String> {
        let analyzer = analyzer.parse::<super::Analyzer>()?;
        let q = super::Query::parse(&analyzer, query)?;
        Ok(py.detach(|| super::snippet(&analyzer, &q, text, max_bytes, before, after)))
    }

    #[pymodule]
    fn bitbm25(m: &Bound<'_, PyModule>) -> PyResult<()> {
        m.add_function(wrap_pyfunction!(highlight, m)?)?;
        m.add_function(wrap_pyfunction!(snippet, m)?)?;
        m.add_class::<PyCollection>()?;
        m.add_function(wrap_pyfunction!(build, m)?)?;
        m.add_class::<PyIndex>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(crate) use crate::oracle::{brute_rows, corpus, edits, random_query, wild};
    use std::collections::HashSet;

    /// Exhaustive reference: (row, score) for every matching row, row = position.
    fn brute(docs: &[String], q: &Query) -> Vec<(u64, f64)> {
        let rows: Vec<(u64, &str, bool)> = docs.iter().enumerate().map(|(i, d)| (i as u64, d.as_str(), true)).collect();
        brute_rows(&rows, q, Params::default(), &Analyzer::whitespace())
    }

    /// Corpora covering short rows (exact length codes), long rows (geometric codes) and tf >= 255.
    fn corpora() -> Vec<Vec<String>> {
        let mut heavy = corpus(500, 3, 40);
        heavy.insert(70, "t0 ".repeat(300)); // tf 300 in block 1
        heavy.insert(200, format!("{}t1", "t0 ".repeat(255))); // tf exactly 255
        heavy.push("t1 ".repeat(1000));
        vec![corpus(3_000, 0x9E3779B97F4A7C15, 40), corpus(1_000, 7, 400), heavy, sparse_corpus(6_000, 21)]
    }

    /// A merge of more inputs than its walk can number is refused by their count alone.
    #[test]
    fn merge_inputs_limited() {
        assert!(check_inputs(1 << 30).is_ok());
        let e = check_inputs((1 << 30) + 1).unwrap_err();
        assert!(matches!(diagnostic(&e), Some(Diagnostic::Refused { id: "builder-limit", .. })), "{e}");
    }

    #[test]
    fn matches_brute_force() {
        for docs in corpora() {
            check_corpus(&docs);
        }
    }

    /// A path in the temp dir unique to this test, removed (file or directory) when dropped.
    pub(crate) struct TempPath(pub(crate) std::path::PathBuf);
    impl TempPath {
        pub(crate) fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("bitbm25-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            TempPath(p)
        }
    }
    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0).or_else(|_| std::fs::remove_dir_all(&self.0));
        }
    }

    fn check_corpus(docs: &[String]) {
        for order in [Order::Length, Order::Added] {
            let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap().order(order);
            docs.iter().enumerate().for_each(|(id, d)| b.add(id as u64, d).unwrap());
            check_index(docs, b.finish_index());
        }
    }

    fn check_index(docs: &[String], built: Index) {
        let file = TempPath::new(&format!("corpus-{}", docs.len()));
        built.save(&file.0).unwrap();
        let opened = Index::open(&file.0).unwrap();
        opened.verify().unwrap();
        assert_eq!(opened.size_bytes(), built.size_bytes());
        let every_term: Vec<String> = (0..300).map(|i| format!("t{i}")).collect();
        let every_term: Vec<&str> = every_term.iter().map(String::as_str).collect();
        let queries: &[&[&str]] = &[
            &every_term,
            &["t0"],
            &["t1"],
            &["t0", "t1"],
            &["t2", "t150", "t299"],
            &["t5", "t40", "t80", "t200"],
            &["t1", "t3"],
            &["t250", "t260"],
            &["t0", "missing"],
            &["t1", "t1", "t3"],
        ];
        for q in queries {
            for and in [false, true] {
                let q = Query::words(q, and);
                let want = brute(docs, &q);
                for idx in [&built, &opened] {
                    check_query(&[(idx, &[])], &q, &want);
                }
            }
        }
        let mut matched = 0;
        for q in phrase_queries(docs) {
            let want = brute(docs, &q);
            matched += !want.is_empty() as u32;
            for idx in [&built, &opened] {
                check_query(&[(idx, &[])], &q, &want);
            }
        }
        assert!(matched >= 6, "phrases taken from rows match: {matched}");
    }

    /// Runs of words of real rows as phrases (they match) and reversed (they mostly don't), alone and
    /// combined with terms.
    fn phrase_queries(docs: &[String]) -> Vec<Query> {
        let mut qs = Vec::new();
        for (d, skip, len) in [(0, 0, 2), (1, 1, 3), (docs.len() / 2, 0, 4), (docs.len() - 1, 2, 2), (7, 3, 3), (70, 5, 6)] {
            let words: Vec<String> = docs[d].split(' ').skip(skip).take(len).map(String::from).collect();
            if words.len() < 2 {
                continue;
            }
            for phrase in [words.clone(), words.iter().rev().cloned().collect()] {
                let p = || Query::Phrase(phrase.clone());
                let t = |t: &str| Query::Term(t.into());
                qs.extend([p(), Query::And(vec![p(), t("t1")]), Query::Or(vec![p(), t("t250")]), Query::And(vec![t("t0"), Query::Not(Box::new(p()))])]);
            }
        }
        qs.push(Query::Phrase(vec!["t0".into(), "missing".into()]));
        qs.push(Query::Phrase(vec![]));
        qs
    }

    pub(crate) fn check_query(segs: &[SegView], q: &Query, want: &[(u64, f64)]) {
        assert_eq!(count(segs, q).unwrap(), want.len() as u64, "count {q:?}");
        let mut seen = Vec::new();
        for_each_match(segs, q, |id| seen.push(id)).unwrap();
        let mut want_ids: Vec<u64> = want.iter().map(|w| w.0).collect();
        seen.sort_unstable();
        want_ids.sort_unstable();
        assert_eq!(seen, want_ids, "matches {q:?}");
        let got = top_k(segs, q, 10).unwrap();
        assert_eq!(top_k_exhaustive(segs, q, 10).unwrap(), got, "pruning changed {q:?}");
        let mut want = want.to_vec();
        want.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        crate::oracle::check_ranking(&got, &want, 10).unwrap_or_else(|e| panic!("{q:?}: {e}"));
    }

    /// `bytes` copied `shift` bytes into an 8-aligned buffer, so its address is aligned or not.
    pub(crate) struct Aligned(Vec<u64>, usize, usize);
    impl Aligned {
        pub(crate) fn new(bytes: &[u8], shift: usize) -> Self {
            let mut words = vec![0u64; (bytes.len() + shift).div_ceil(8)];
            // SAFETY: the Vec<u64> holds at least bytes.len() + shift initialised bytes.
            let all = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
            all[shift..shift + bytes.len()].copy_from_slice(bytes);
            Aligned(words, shift, bytes.len())
        }
    }
    impl AsRef<[u8]> for Aligned {
        fn as_ref(&self) -> &[u8] {
            &as_bytes(&self.0)[self.1..self.1 + self.2]
        }
    }

    #[test]
    fn opens_from_any_buffer() {
        let docs = corpus(2_000, 5, 40);
        let built = Index::build(&docs);
        let mut bytes = Vec::new();
        built.write_to(&mut bytes).unwrap();
        let file = TempPath::new("from-bytes");
        built.save(&file.0).unwrap();
        assert_eq!(std::fs::read(&file.0).unwrap(), bytes); // save writes exactly write_to's bytes
        let idx = Index::from_bytes(Arc::new(Aligned::new(&bytes, 0))).unwrap();
        idx.verify().unwrap();
        for (q, and) in [(&["t0", "t1"][..], false), (&["t2", "t3"][..], true)] {
            let q = Query::words(q, and);
            assert_eq!(top_k(&[(&idx, &[])], &q, 10).unwrap(), top_k(&[(&built, &[])], &q, 10).unwrap());
        }
        let off = Index::from_bytes(Arc::new(Aligned::new(&bytes, 1))).err().unwrap();
        assert_eq!(off.kind(), io::ErrorKind::InvalidInput);
        assert!(off.to_string().contains("aligned"));
    }

    #[test]
    fn ids_in_any_order_and_custom_params() {
        let docs = corpus(1_500, 9, 60);
        let mut ids: Vec<u64> = (0..docs.len() as u64).map(|i| i.wrapping_mul(0x9E3779B97F4A7C15) >> 16).collect();
        ids[7] = ids[3] + 1; // two near-equal ids out of order
        for params in [Params::default(), Params { k1: 0.9, b: 0.4 }, Params { k1: 2.0, b: 1.0 }] {
            let mut b = Builder::raw(params, Analyzer::whitespace()).unwrap();
            for (id, d) in ids.iter().zip(&docs) {
                b.add(*id, d).unwrap();
            }
            let idx = b.finish_index();
            let mut bytes = Vec::new();
            idx.write_to(&mut bytes).unwrap();
            let reopened = Index::from_bytes(Arc::new(Aligned::new(&bytes, 0))).unwrap();
            assert_eq!(reopened.params(), params);
            let rows: Vec<_> = ids.iter().zip(&docs).map(|(i, d)| (*i, d.as_str(), true)).collect();
            for q in [&["t0", "t1"][..], &["t5", "t40", "t80"]] {
                for and in [false, true] {
                    let q = Query::words(q, and);
                    let want = brute_rows(&rows, &q, params, &Analyzer::whitespace());
                    check_query(&[(&reopened, &[])], &q, &want);
                }
            }
        }
        let bad = |p| Builder::raw(p, Analyzer::whitespace()).err().unwrap().kind();
        assert_eq!(bad(Params { k1: -1.0, b: 0.5 }), io::ErrorKind::InvalidInput);
        assert_eq!(bad(Params { k1: 1.2, b: 1.5 }), io::ErrorKind::InvalidInput);
        assert_eq!(bad(Params { k1: f64::NAN, b: 0.5 }), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn ties_go_to_the_lowest_ids_in_any_order() {
        let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap();
        for id in (0..300u64).rev() {
            b.add(id * 3, "a b").unwrap();
        }
        let idx = b.finish_index();
        for and in [false, true] {
            let got = top_k(&[(&idx, &[])], &Query::words(&["a", "b"], and), 10).unwrap();
            let got: Vec<u64> = got.into_iter().map(|h| h.0).collect();
            assert_eq!(got, (0..10).map(|i| i * 3).collect::<Vec<_>>());
        }
    }

    #[test]
    fn empty_and_unicode_docs() {
        let mut b = Builder::raw(Params::default(), Analyzer::default()).unwrap();
        for (id, d) in ["", "Café 🚀", "e\u{301}te\u{301} CAFE", "   "].iter().enumerate() {
            b.add(id as u64, d).unwrap();
        }
        let idx = b.finish_index();
        let hits = top_k(&[(&idx, &[])], &Query::words(&["cafe"], false), 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), [1, 2]);
        assert!(hits.iter().all(|h| h.1.is_finite() && h.1 > 0.0));
        // patterns typed with capitals and accents find the terms, which have neither
        for text in ["CAF*", "Café*", "c?fé", "CAFÉS~", "/Caf[ÉE]/", "ét* -🚀*"] {
            let q = Query::parse(&Analyzer::default(), text).unwrap();
            let mut ids = Vec::new();
            for_each_match(&[(&idx, &[])], &q, |id| ids.push(id)).unwrap();
            ids.sort_unstable();
            assert_eq!(ids, if text.starts_with('é') { vec![2] } else { vec![1, 2] }, "{text}");
        }
    }

    /// Whether the row holding `id` is set in `excl`, a segment's excluded-rows bitset (empty: none).
    fn left_out(seg: &Index, excl: &[u64], id: u64) -> bool {
        let row = (0..seg.rows()).find(|&r| seg.id(r) == id).expect("the segment holds this id");
        excl.get(row >> SHIFT).is_some_and(|w| w >> (row & 63) & 1 == 1)
    }

    /// A row as `brute_rows` takes it: (id, doc, live).
    type Row<'a> = (u64, &'a str, bool);

    /// `docs` as three segments with scattered ids, the middle one fully excluded and the last
    /// partly: the segments, their excluded-rows bitsets, and every row.
    fn three_segments(docs: &[String]) -> (Vec<Index>, Vec<Vec<u64>>, Vec<Row<'_>>) {
        let ids: Vec<u64> = (0..docs.len() as u64).map(|i| i.wrapping_mul(0x9E3779B97F4A7C15)).collect();
        let per_seg = docs.len().div_ceil(3);
        let mut segs = Vec::new();
        for (s, chunk) in docs.chunks(per_seg).enumerate() {
            let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap();
            for (j, d) in chunk.iter().enumerate() {
                b.add(ids[s * per_seg + j], d).unwrap();
            }
            segs.push(b.finish_index());
        }
        let excl: Vec<Vec<u64>> = segs
            .iter()
            .enumerate()
            .map(|(s, i)| match s {
                1 => vec![u64::MAX; i.rows().div_ceil(64)],
                2 => (0..i.rows().div_ceil(64) as u64).map(|w| w.wrapping_mul(0x9E3779B97F4A7C15)).collect(),
                _ => vec![],
            })
            .collect();
        let live = |r: usize| !left_out(&segs[r / per_seg], &excl[r / per_seg], ids[r]);
        let rows = docs.iter().enumerate().map(|(r, d)| (ids[r], d.as_str(), live(r))).collect();
        (segs, excl, rows)
    }

    #[test]
    fn tree_queries_match_brute_force() {
        let docs = corpus(4_000, 21, 40);
        let (segs, excl, rows) = three_segments(&docs);
        let views: Vec<SegView> = segs.iter().zip(&excl).map(|(i, e)| (i, &e[..])).collect();
        let (mut trees, mut matched) = (0, 0);
        for seed in 0..300 {
            let q = random_query(seed, 4);
            let want = brute_rows(&rows, &q, Params::default(), &Analyzer::whitespace());
            trees += matches!(&q, Query::And(k) | Query::Or(k) if k.iter().any(|c| !matches!(c, Query::Term(_)))) as u32;
            matched += !want.is_empty() as u32;
            check_query(&views, &q, &want);
        }
        assert!(trees > 100 && matched > 100, "the generator exercises nested queries that match: {trees} {matched}");
    }

    /// `q` with each pattern replaced by the OR of the words of `vocab` it matches, every word
    /// tested the plain way above: the reference for `expand`.
    #[test]
    fn at_least_needs_term() {
        let needs = |q: Query| {
            let (mut terms, mut slot) = (Vec::new(), HashMap::new());
            Node::new(&q, &mut terms, &mut slot).needs_term()
        };
        let t = |s: &str| Query::Term(s.into());
        assert!(needs(Query::AtLeast { min: 2, kids: vec![t("a"), Query::AnyTerm, t("b")] }), "2 > 1 free");
        assert!(!needs(Query::AtLeast { min: 1, kids: vec![t("a"), Query::AnyTerm] }));
        assert!(!needs(Query::AtLeast { min: 0, kids: vec![t("a")] }));
    }

    fn expanded_by_hand(q: &Query, vocab: &[String]) -> Query {
        // patterns never add to a term's weight (foundation revision 5): a matched term the query
        // names plainly, or an earlier scoring pattern matched, is there with weight 0
        fn walk(q: &Query, vocab: &[String], scoring: bool, plain: &[&str], seen: &mut Vec<String>) -> Query {
            let chars = |s: &str| s.chars().collect::<Vec<char>>();
            let mut or = |keep: &dyn Fn(&str) -> bool| {
                let term = |w: &String| match scoring && (plain.contains(&w.as_str()) || seen.contains(w)) {
                    true => Query::Boost(Box::new(Query::Term(w.clone())), 0.0),
                    false => {
                        if scoring {
                            seen.push(w.clone());
                        }
                        Query::Term(w.clone())
                    }
                };
                Query::Or(vocab.iter().filter(|w| keep(w)).map(term).collect())
            };
            match q {
                Query::Term(_) | Query::Phrase(_) => q.clone(),
                Query::And(qs) => Query::And(qs.iter().map(|q| walk(q, vocab, scoring, plain, seen)).collect()),
                Query::Or(qs) => Query::Or(qs.iter().map(|q| walk(q, vocab, scoring, plain, seen)).collect()),
                Query::Not(q) => Query::Not(Box::new(walk(q, vocab, false, plain, seen))),
                Query::Boost(q, w) => Query::Boost(Box::new(walk(q, vocab, scoring, plain, seen)), *w),
                Query::All => Query::All,
                Query::Prefix(start) => or(&|w| w.starts_with(start.as_str())),
                Query::Wildcard(pattern) => or(&|w| wild(&chars(pattern), &chars(w))),
                Query::Fuzzy { term, distance, prefix, transpositions } => {
                    let term = chars(term);
                    let locked = &term[..term.len().min(*prefix as usize)];
                    or(&|w| chars(w).starts_with(locked) && edits(&term, &chars(w), *transpositions) <= *distance as usize)
                }
                Query::Regex(pattern) => {
                    let whole = regex::Regex::new(&format!("^(?:{pattern})$")).unwrap();
                    or(&|w| whole.is_match(w))
                }
                Query::Range { lower, upper } => or(&|w| lower.as_deref().is_none_or(|l| w >= l) && upper.as_deref().is_none_or(|u| w <= u)),
                Query::Unscored { inner, src } => Query::Unscored { inner: Box::new(walk(inner, vocab, false, plain, seen)), src: src.clone() },
                Query::AnyTerm => Query::AnyTerm,
                Query::AtLeast { min, kids } => Query::AtLeast { min: *min, kids: kids.iter().map(|q| walk(q, vocab, scoring, plain, seen)).collect() },
                Query::Span(_) => unreachable!("the pattern tests build no spans"),
            }
        }
        walk(q, vocab, true, &q.positive_terms(), &mut Vec::new())
    }

    /// `p` under an AND, an OR and a NOT, next to the terms `a` and `b` and the pattern `other`.
    fn nestings(p: &Query, other: &Query, a: &str, b: &str) -> [Query; 5] {
        let (p, t, not) = (|| p.clone(), |t: &str| Query::Term(t.into()), |q| Query::Not(Box::new(q)));
        let phrase = Query::Phrase(vec![a.into(), b.into()]);
        [
            Query::And(vec![t(a), p()]),
            Query::Or(vec![t(b), p()]),
            Query::And(vec![t(a), not(p())]),
            Query::And(vec![p(), other.clone()]),
            Query::Or(vec![Query::And(vec![p(), not(Query::Or(vec![t(a), other.clone()]))]), phrase]),
        ]
    }

    /// The distinct words of `docs`, in order.
    fn vocabulary(docs: &[String]) -> Vec<String> {
        let mut words: Vec<String> = docs.iter().flat_map(|d| d.split_ascii_whitespace()).map(String::from).collect();
        words.sort_unstable();
        words.dedup();
        words
    }

    /// Checks each of `queries`, which hold patterns, against brute force on the same query with
    /// its patterns expanded by hand, over `docs` as three segments with rows left out. Returns
    /// how many of them match a row.
    fn check_patterns(docs: &[String], queries: &[Query]) -> usize {
        let (analyzer, vocab) = (Analyzer::whitespace(), vocabulary(docs));
        let (segs, excl, rows) = three_segments(docs);
        let views: Vec<SegView> = segs.iter().zip(&excl).map(|(i, e)| (i, &e[..])).collect();
        let mut matched = 0;
        for q in queries {
            let by_hand = expanded_by_hand(q, &vocab);
            let want = brute_rows(&rows, &by_hand, Params::default(), &analyzer);
            matched += !want.is_empty() as usize;
            check_query(&views, q, &want);
            if q.pattern().unwrap().is_some() {
                // alone, a pattern becomes its terms in order, each once though several segments hold it
                assert_eq!(*expand(&views, q).unwrap(), by_hand, "{q:?}");
            }
            // a host re-checking a row gets the same answer from the row's terms alone, with the query
            // or with what `expand` makes of it
            let expanded = expand(&views, q).unwrap();
            for d in docs.iter().step_by(docs.len() / 20 + 1) {
                let terms = analyzer.terms(d);
                assert_eq!(q.matches(&terms), by_hand.matches(&terms), "{q:?} on {d:?}");
                assert_eq!(expanded.matches(&terms), by_hand.matches(&terms), "{q:?} on {d:?}");
            }
        }
        matched
    }

    /// Pattern queries; a fuzzy one is (term, distance, locked prefix, transpositions).
    fn patterns_of(prefixes: &[&str], wildcards: &[&str], fuzzies: &[(&str, u32, u32, bool)], regexes: &[&str]) -> Vec<Query> {
        let mut all: Vec<Query> = prefixes.iter().map(|s| Query::Prefix(s.to_string())).collect();
        all.extend(wildcards.iter().map(|s| Query::Wildcard(s.to_string())));
        for &(term, distance, prefix, transpositions) in fuzzies {
            all.push(Query::Fuzzy { term: term.into(), distance, prefix, transpositions });
        }
        all.extend(regexes.iter().map(|s| Query::Regex(s.to_string())));
        all
    }

    #[test]
    fn patterns_match_brute_force() {
        // over the words t0, t1, t2... of `corpora`
        let patterns = patterns_of(
            &["t12", "t299", "u"],
            &["t?5", "t1*9", "*77", "*t4"],
            &[("t12", 1, 0, true), ("x12", 2, 0, true), ("t21", 1, 0, false), ("t100", 1, 2, true), ("3t", 1, 0, true)],
            &["t1[0-4]", r"t(2|3)\d", "t1?5", ".*99", r"t5|t6\d|t70", "(?i)T8.?"],
        );
        for docs in corpora() {
            // each pattern alone, and in one of its nestings in turn
            let other = |i: usize| &patterns[(i + 9) % patterns.len()];
            let nested = patterns.iter().enumerate().map(|(i, p)| nestings(p, other(i), "t0", "t3")[i % 5].clone());
            let queries: Vec<Query> = patterns.iter().cloned().chain(nested).collect();
            let matched = check_patterns(&docs, &queries);
            assert!(matched >= queries.len() - 4, "nearly all the patterns match rows: {matched} of {}", queries.len());
        }
    }

    /// Rows of words that resemble one another, some accented, so that a pattern matches several.
    fn similar_corpus() -> Vec<String> {
        let words = "color colour colors colours colored coloured colon colony cooler collar dolor government goverment \
                     governments govern governor governance international internal interval interim internet intern \
                     intranet national nation notion motion lotion station form from forum farm firm foam for fro cafe \
                     café cafes caffè naive naïve cat cut cot coat cast cats act uber über";
        let words: Vec<&str> = words.split(' ').collect();
        let mut s = 0x51A1u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        // the first words most often
        let mut word = || words[(((next() % 1_000) as f64 / 1_000.0).powi(2) * words.len() as f64) as usize];
        let mut docs: Vec<String> = (0..2_000).map(|i| (0..1 + i % 30).map(|_| word()).collect::<Vec<_>>().join(" ")).collect();
        // a word for each of `three_segments` alone: the first, the excluded one, the last
        for (doc, only) in [(0, " colorado"), (1_000, " colorless"), (1_999, " colorful")] {
            docs[doc] += only;
        }
        docs
    }

    #[test]
    fn patterns_match_among_similar_words() {
        let docs = similar_corpus();
        let patterns = patterns_of(
            &["col", "color", "inter", "gov", "caf", "café", "", "zebra"],
            &["col*r", "colo?r*", "*tion", "in*al", "?o*", "caf?", "c?t", "*o*o*", "f*r*m", "color", "*", "na?ve", "*ï*"],
            &[
                ("color", 1, 0, true),
                ("colour", 2, 0, true),
                ("goverment", 1, 0, true),
                ("goverment", 1, 1, true),
                ("goverment", 2, 0, false),
                ("form", 1, 0, true),
                ("form", 1, 0, false),
                ("form", 2, 1, true),
                ("cafe", 1, 0, true),
                ("naive", 1, 2, true),
                ("nation", 2, 3, true),
                ("cta", 1, 0, true),
                ("uber", 1, 9, true),
                ("interal", 2, 5, false),
            ],
            &[
                "colou?r",
                "colou?r(s|ed)?",
                "gover.*",
                "(inter|intra)n.*",
                ".*tion",
                "caf[eé]s?",
                "co.*|ca.*",
                "(?i)COLOR.*",
                "f.r.?m?",
                r"[a-c]\w+",
                "x+",
                "",
            ],
        );
        let mut queries = patterns.clone();
        for (i, p) in patterns.iter().enumerate() {
            queries.extend(nestings(p, &patterns[(i + 11) % patterns.len()], "color", "form"));
        }
        let matched = check_patterns(&docs, &queries);
        assert!(matched > queries.len() * 3 / 4, "most of the patterns match rows: {matched} of {}", queries.len());
        // and as one segment with nothing left out
        let (whole, vocab) = (Index::build(&docs), vocabulary(&docs));
        for q in &patterns {
            check_query(&[(&whole, &[])], q, &brute(&docs, &expanded_by_hand(q, &vocab)));
        }
        // The patterns right under an OR join it, after its other parts, as one set of terms: the query
        // stays a flat OR, and a term two patterns match is in it once.
        let whole_views = [(&whole, &[][..])];
        let (t, pre) = (|s: &str| Query::Term(s.into()), |s: &str| Query::Prefix(s.into()));
        let q = Query::Or(vec![t("form"), pre("caf"), t("act"), Query::Regex("caf+[eè]".into())]);
        assert_eq!(*expand(&whole_views, &q).unwrap(), Query::words(&["form", "act", "cafe", "cafes", "caffè", "café"], false));
        for p in &patterns {
            let twice = Query::Or(vec![p.clone(), p.clone()]);
            assert_eq!(expand(&whole_views, &twice).unwrap(), expand(&whole_views, p).unwrap(), "{p:?}");
        }
        // the fuzzy and wildcard ones match several words each
        let several = |q: &&Query| matches!(&*expand(&[(&whole, &[])], q).unwrap(), Query::Or(terms) if terms.len() >= 3);
        let fuzzy_or_wild = |q: &&Query| matches!(q, Query::Fuzzy { .. } | Query::Wildcard(_));
        assert!(patterns.iter().filter(fuzzy_or_wild).filter(several).count() >= 15);
    }

    #[test]
    fn errors_and_edges() {
        let a = Index::build(&corpus(200, 1, 20));
        let mut b = Builder::raw(Params { k1: 0.9, b: 0.4 }, Analyzer::whitespace()).unwrap();
        b.add(1, "t0").unwrap();
        let b = b.finish_index();
        let q = Query::words(&["t0"], false);
        assert_eq!(top_k(&[(&a, &[]), (&b, &[])], &q, 10).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let not = Query::Not(Box::new(q.clone()));
        assert_eq!(top_k(&[(&a, &[])], &not, 10).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(count(&[(&a, &[])], &not).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(top_k(&[], &q, 10).unwrap().is_empty());
        // a merge would drop the positions of the segments that have them
        let mut c = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap().positions(false);
        c.add(2, "t0").unwrap();
        let c = c.finish_index();
        assert_eq!(merge(&[(&a, &[]), (&c, &[])]).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
        // a bad pattern is refused by every way in, wherever it sits in the query
        let bad = [Query::Regex("t(".into()), Query::Wildcard("t*".repeat(200))];
        for q in bad.into_iter().flat_map(|p| [Query::Or(vec![q.clone(), p.clone()]), p]) {
            let views = [(&a, &[][..])];
            let errors = [
                top_k(&views, &q, 10).err(),
                top_k_exhaustive(&views, &q, 10).err(),
                count(&views, &q).err(),
                for_each_match(&views, &q, |_| ()).err(),
            ];
            assert!(errors.iter().all(|e| e.as_ref().is_some_and(|e| e.kind() == io::ErrorKind::InvalidInput)), "{q:?}");
        }
        assert_eq!(count(&[], &Query::Prefix("t".into())).unwrap(), 0);
    }

    /// A query's patterns may stand for `MAX_TERMS` terms, an OR's counted once, and a query may hold
    /// `MAX_PATTERNS` of them; past that every way in refuses it, and at the limit a search is quick.
    #[test]
    fn pattern_limits() {
        // MAX_TERMS terms w0000, w0001...; each in 8 rows with x, so that there are 1,024 blocks
        let mut docs: Vec<String> = (0..8 * MAX_TERMS).map(|i| format!("w{:04} x", i % MAX_TERMS)).collect();
        docs.push("v y".into());
        let idx = Index::build(&docs);
        let views = [(&idx, &[][..])];
        let (t, pre, not) = (|s: &str| Query::Term(s.into()), |s: &str| Query::Prefix(s.into()), |q| Query::Not(Box::new(q)));
        // at the limit, nested under an AND or a NOT: exact, and quick though each block looks up every term
        let start = std::time::Instant::now();
        assert_eq!(count(&views, &Query::And(vec![t("x"), pre("w")])).unwrap(), 8 * MAX_TERMS as u64);
        assert_eq!(count(&views, &Query::And(vec![Query::Or(vec![t("x"), t("y")]), not(pre("w"))])).unwrap(), 1);
        assert_eq!(top_k(&views, &Query::And(vec![t("x"), pre("w0001")]), 100).unwrap().len(), 8);
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
        // an OR's patterns are one set of terms however many of them match each term
        let many = Query::Or(vec![pre("w"), pre("w0"), Query::Wildcard("w*1".into()), pre("w")]);
        assert_eq!(expand(&views, &many).unwrap(), expand(&views, &pre("w")).unwrap());
        // One term more, the query's patterns counted together, or one pattern more is refused.
        let mut fewer: Vec<Query> = (0..MAX_PATTERNS).map(|i| pre(&format!("w{i:04}"))).collect();
        assert_eq!(count(&views, &Query::Or(fewer.clone())).unwrap(), 8 * MAX_PATTERNS as u64);
        fewer.push(pre("w9"));
        let past = [pre(""), Query::And(vec![pre("w"), pre("v")]), Query::And(vec![pre("w"), not(pre("x"))]), Query::Or(fewer)];
        for q in &past {
            let errors = [
                expand(&views, q).err(),
                top_k(&views, q, 10).err(),
                top_k_exhaustive(&views, q, 10).err(),
                count(&views, q).err(),
                for_each_match(&views, q, |_| ()).err(),
            ];
            assert!(errors.iter().all(|e| e.as_ref().is_some_and(|e| e.kind() == io::ErrorKind::InvalidInput)), "{q:?}");
        }
    }

    #[test]
    fn short_exclusion_bitsets_are_refused() {
        let a = Index::build(&corpus(300, 1, 20)); // 5 blocks
        let q = Query::words(&["t0", "t1"], false);
        let short = vec![0u64; 1];
        assert_eq!(top_k(&[(&a, &short)], &q, 10).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(count(&[(&a, &short)], &q).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(top_k(&[(&a, &[0u64; 5])], &q, 10).is_ok());
    }

    #[test]
    fn k1_and_b_out_of_range_are_refused() {
        let bad = |k1| Builder::raw(Params { k1, b: 0.75 }, Analyzer::whitespace()).err().map(|e| e.kind());
        assert_eq!(bad(1e37), Some(io::ErrorKind::InvalidInput));
        assert_eq!(bad(1e4), Some(io::ErrorKind::InvalidInput));
        assert_eq!(bad(1000.0), None);
    }

    /// A buffer whose `as_ref` gives an aligned slice the first time and a shifted one after.
    struct Shifty(Aligned, Aligned, std::sync::atomic::AtomicBool);
    impl AsRef<[u8]> for Shifty {
        fn as_ref(&self) -> &[u8] {
            let later = self.2.swap(true, std::sync::atomic::Ordering::Relaxed);
            if later { self.1.as_ref() } else { self.0.as_ref() }
        }
    }

    #[test]
    fn a_buffer_that_moves_is_refused_not_misread() {
        let mut bytes = Vec::new();
        Index::build(&corpus(300, 1, 20)).write_to(&mut bytes).unwrap();
        let shifty = Shifty(Aligned::new(&bytes, 0), Aligned::new(&bytes, 4), false.into());
        let err = Index::from_bytes(Arc::new(shifty)).err().expect("a misaligned section must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn k_edges() {
        let a = Index::build(&corpus(500, 2, 20));
        let q = Query::words(&["t0", "t1"], false);
        assert!(top_k(&[(&a, &[])], &q, 0).unwrap().is_empty());
        let n = count(&[(&a, &[])], &q).unwrap() as usize;
        assert_eq!(top_k(&[(&a, &[])], &q, n + 100).unwrap().len(), n);
    }

    #[test]
    fn huge_tree_queries_plan_in_linear_time() {
        let a = Index::build(&corpus(500, 2, 20));
        let mut kids: Vec<Query> = (0..100_000).map(|i| Query::Term(format!("w{i}"))).collect();
        kids.push(Query::And(vec![Query::Term("w1".into()), Query::Not(Box::new(Query::Term("x".into())))]));
        let q = Query::Or(kids);
        let start = std::time::Instant::now();
        count(&[(&a, &[])], &q).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn empty_query_matches_nothing() {
        let a = Index::build(&corpus(500, 2, 20));
        let q = Query::parse(&"standard stop=english".parse::<Analyzer>().unwrap(), "the of").unwrap();
        assert!(top_k(&[(&a, &[])], &q, 10).unwrap().is_empty());
        assert_eq!(count(&[(&a, &[])], &q).unwrap(), 0);
        assert!(top_k(&[(&a, &[])], &Query::And(vec![]), 10).unwrap().is_empty());
    }

    #[test]
    fn cursor_is_the_ranked_list() {
        let docs = corpus(3_000, 4, 40);
        let seg = Segment(Arc::new(Index::build(&docs)));
        let views = [(seg.index(), &[][..])];
        let pattern = Query::And(vec![Query::Prefix("t1".into()), Query::Not(Box::new(Query::Wildcard("t?".into())))]);
        let words = [Query::words(&["t0", "t1"], false), Query::words(&["t2", "t3"], true)];
        let queries = words.into_iter().chain([random_query(7, 3), Query::Or(vec![]), pattern]);
        let search = |q: &Query| Search::new(vec![Part::new(seg.clone(), None)], q.clone()).unwrap();
        for q in queries {
            let all = top_k(&views, &q, usize::MAX).unwrap(); // every match, best first
            let streamed: Vec<_> = search(&q).cursor().map(Result::unwrap).collect();
            assert_eq!(streamed, all);
            for n in [1, 10, 11, 37] {
                assert_eq!(search(&q).cursor().take(n).map(Result::unwrap).collect::<Vec<_>>(), all[..n.min(all.len())]);
                for first in [1, 10, 37, usize::MAX] {
                    assert_eq!(search(&q).cursor_from(first).take(n).map(Result::unwrap).collect::<Vec<_>>(), all[..n.min(all.len())]);
                }
            }
            let mut c = search(&q).cursor_from(usize::MAX);
            assert_eq!(c.by_ref().map(Result::unwrap).collect::<Vec<_>>(), all);
            assert!(c.passes() <= 1, "{q:?}: {} passes", c.passes());
        }
        assert!(Search::new(vec![Part::new(seg, None)], Query::Not(Box::new(Query::words(&["t0"], false)))).is_err());
    }

    #[test]
    fn damaged_files_are_rejected() {
        let docs = corpus(500, 11, 40);
        let file = TempPath::new("damaged");
        Index::build(&docs).save(&file.0).unwrap();
        let good = std::fs::read(&file.0).unwrap();
        let with = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut b = good.clone();
            f(&mut b);
            std::fs::write(&file.0, &b).unwrap();
            Index::open(&file.0)
        };
        let err = |r: io::Result<Index>| r.err().expect("should fail").to_string();
        let (table, crc_at) = seg::header_layout(1, 0, 8); // positions are stored: eight sections
        assert!(err(with(&|b| b[0] = b'X')).contains("not a bitbm25 index"));
        assert!(err(with(&|b| b[8] = 9)).contains("version 9"));
        assert!(err(with(&|b| b[table + 3] ^= 1)).contains("header is corrupt"));
        assert!(err(with(&|b| b.truncate(b.len() - 100))).contains("out of bounds"));
        // A header that says half the rows (its checksum made to match): the lengths and ids no
        // longer fit their recorded widths, so they aren't read as twice as wide.
        let half_rows = |b: &mut Vec<u8>| {
            let at = seg::ROWS_AT;
            let rows = u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
            b[at..at + 8].copy_from_slice(&(rows / 2).to_le_bytes());
            let crc = crc32fast::hash(&b[..crc_at]);
            b[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
        };
        assert!(err(with(&half_rows)).contains("size doesn't fit"));
        // A flipped bit in the postings opens (opening reads only the header) but fails verify.
        // the postings are the table's second section, after the positions
        let post_at = u64::from_le_bytes(good[table + 32 + 8..table + 32 + 16].try_into().unwrap()) as usize;
        let idx = with(&|b| b[post_at] ^= 1).unwrap();
        assert!(idx.verify().unwrap_err().to_string().contains("section 1 is corrupt"));
        drop(idx); // unmap before the file is rewritten under it
        assert!(with(&|_| {}).unwrap().verify().is_ok());
    }

    /// Batched builds make temporary directories named by the process; a test that counts them
    /// runs alone among the tests that make them.
    static BATCHED: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_build_in_batches_is_the_build_in_one() {
        let _turn = BATCHED.lock().unwrap_or_else(|e| e.into_inner());
        // Small batches on several threads, merged to a file: the same bytes as one builder makes.
        let docs = corpus(3_000, 31, 60);
        let file = TempPath::new("batched");
        for (order, positions) in [(Order::Length, true), (Order::Added, true), (Order::Length, false)] {
            let builder = || Ok(Builder::raw(Params::default(), Analyzer::whitespace())?.order(order).positions(positions));
            let rows = docs.iter().enumerate().map(|(i, d)| Ok((i as u64, d.clone())));
            build_batched(&file.0, rows, builder, 3, 4_000).unwrap();
            let mut one = builder().unwrap();
            docs.iter().enumerate().for_each(|(i, d)| one.add(i as u64, d).unwrap());
            let mut want = Vec::new();
            one.finish_index().write_to(&mut want).unwrap();
            assert!(std::fs::read(&file.0).unwrap() == want, "{order:?} positions {positions}");
            Index::open(&file.0).unwrap().verify().unwrap();
        }
        // no rows at all is an empty index, and a failing source is reported
        build_batched(&file.0, std::iter::empty(), || Builder::raw(Params::default(), Analyzer::whitespace()), 2, 100).unwrap();
        assert_eq!(Index::open(&file.0).unwrap().rows(), 0);
        let bad = [Ok((0, "a".to_string())), Err(bad_input("no more"))].into_iter();
        assert!(build_batched(&file.0, bad, || Builder::raw(Params::default(), Analyzer::whitespace()), 2, 100).is_err());
        let temp = || std::fs::read_dir(std::env::temp_dir()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(&format!(".bitbm25-build-{}-", std::process::id()))).count();
        assert_eq!(temp(), 0, "temporary segments are removed after a failure too");
        // Workers that all fail end the build with their error; the feeder used to wait forever on
        // the full queue they no longer emptied.
        let rows = docs.iter().enumerate().map(|(i, d)| Ok((i as u64, d.clone())));
        assert!(build_batched(&file.0, rows, || Err(bad_input("no builder")), 2, 100).is_err());
        // ... and a builder that panics: the panic comes back, in place of a hang
        let rows = docs.iter().enumerate().map(|(i, d)| Ok((i as u64, d.clone())));
        let panics = || -> io::Result<Builder> { panic!("a host's builder bug") };
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_batched(&file.0, rows, panics, 2, 100)));
        assert!(caught.is_err());
        assert_eq!(temp(), 0, "and after a panic");
    }

    #[test]
    fn a_build_never_writes_through_a_file_it_did_not_create() {
        let _turn = BATCHED.lock().unwrap_or_else(|e| e.into_inner());
        let docs = corpus(300, 5, 30);
        let builder = || Builder::raw(Params::default(), Analyzer::whitespace());
        let rows = || docs.iter().enumerate().map(|(i, d)| Ok((i as u64, d.clone())));
        let file = TempPath::new("taken");
        let mut tmp = file.0.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        // a regular file already at the temporary's name
        std::fs::write(&tmp, b"a host's file").unwrap();
        let e = build_batched(&file.0, rows(), builder, 2, 2_000).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(e.to_string().contains("exists and is not replaced; remove it if a crash left it"), "{e}");
        assert_eq!(std::fs::read(&tmp).unwrap(), b"a host's file");
        assert!(!file.0.exists());
        std::fs::remove_file(&tmp).unwrap();
        // a link there, to a file elsewhere: not followed
        let target = TempPath::new("target");
        std::fs::write(&target.0, b"another file").unwrap();
        std::os::unix::fs::symlink(&target.0, &tmp).unwrap();
        let e = build_batched(&file.0, rows(), builder, 2, 2_000).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target.0).unwrap(), b"another file");
        assert!(std::fs::symlink_metadata(&tmp).unwrap().file_type().is_symlink());
        assert!(!file.0.exists());
        std::fs::remove_file(&tmp).unwrap();
        // free, the name is used and gone after the build; a build that fails leaves none behind
        build_batched(&file.0, rows(), builder, 2, 2_000).unwrap();
        assert!(!tmp.exists());
        Index::open(&file.0).unwrap().verify().unwrap();
    }

    #[test]
    fn merges_leave_the_scratch_directory_as_they_found_it() {
        let dir = TempPath::new("scratch");
        std::fs::create_dir_all(&dir.0).unwrap();
        // a host's files named as a merge's spill files once were
        ["post", "pos"].iter().for_each(|f| std::fs::write(dir.0.join(f), b"the host's").unwrap());
        let (a, b) = (Index::build(&corpus(500, 1, 30)), Index::build(&corpus(400, 2, 30)));
        let views = [(&a, &[][..]), (&b, &[][..])];
        let mut want = Vec::new();
        merge(&views).unwrap().write_to(&mut want).unwrap();
        // two merges at once, spilling into the same directory, on 1 and 4 threads: the same bytes
        std::thread::scope(|s| {
            for i in 0..2 {
                let (views, dir) = (&views, &dir.0);
                s.spawn(move || merge_to(views, dir, &dir.join(format!("{i}.out")), 1 + 3 * i).unwrap());
            }
        });
        for i in 0..2 {
            assert!(std::fs::read(dir.0.join(format!("{i}.out"))).unwrap() == want, "merge {i}");
        }
        let mut left: Vec<String> = std::fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["0.out", "1.out", "pos", "post"]);
        assert!(["post", "pos"].iter().all(|f| std::fs::read(dir.0.join(f)).unwrap() == b"the host's"));
        // and a bitset of the wrong length is refused, as queries refuse it
        assert_eq!(merge(&[(&a, &[0u64; 1][..])]).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
    }

    /// A merge's file under its scratch directory is copied out and goes with the directory, so no
    /// crash can need it and nothing makes it durable; a file at a path of the caller's is synced,
    /// renamed into place, and its rename synced.
    #[test]
    fn only_a_merge_to_the_callers_path_is_made_durable() {
        use seam::Step::{Rename, Sync};
        let dir = TempPath::new("durable");
        std::fs::create_dir_all(&dir.0).unwrap();
        let (a, b) = (Index::build(&corpus(500, 1, 30)), Index::build(&corpus(400, 2, 30)));
        let mut want = Vec::new();
        merge(&[(&a, &[][..]), (&b, &[][..])]).unwrap().write_to(&mut want).unwrap();
        let out = dir.0.join("out.seg");
        let steps = seam::reached(|| merge_to(&[(&a, &[][..]), (&b, &[][..])], &dir.0, &out, 1).unwrap());
        assert_eq!(steps, [(Rename, out.clone()), (Sync, out.clone())], "merge_to");
        assert!(std::fs::read(&out).unwrap() == want);

        let scratch = || {
            let parts = [&a, &b].map(|i| {
                let mut bytes = Vec::new();
                i.write_to(&mut bytes).unwrap();
                Part::new(Segment::from_bytes(Arc::new(bytes)).unwrap(), None)
            });
            Merge::new(parts.into()).unwrap().scratch(&dir.0)
        };
        let mut got = Vec::new();
        assert_eq!(seam::reached(|| drop(scratch().write_to(&mut got).unwrap())), [], "Merge::write_to under a scratch directory");
        assert!(got == want);
        got.clear();
        assert_eq!(seam::reached(|| scratch().prepare().unwrap().assemble().unwrap().copy_to(&mut got, &|| false).unwrap()), [], "a prepared merge");
        assert!(got == want);
    }

    #[test]
    fn block_bounds_never_underestimate() {
        // A term's bound in a block is its stored byte, or comes from its largest tf there and the
        // block's shortest row; and the byte of the stretch the block is in: no row of the block may
        // score more, in either row order.
        let (mut stored, mut derived, mut tighter) = (0, 0, 0);
        // the large sparse corpus has terms in a few of its 625 blocks that span several stretches
        for docs in corpora().into_iter().chain([sparse_corpus(40_000, 23)]) {
            for order in [Order::Length, Order::Added] {
                let mut b = Builder::raw(Params::default(), Analyzer::whitespace()).unwrap().order(order);
                docs.iter().enumerate().for_each(|(i, d)| b.add(i as u64, d).unwrap());
                let idx = b.finish_index();
                let st = &idx.fields[0].stats;
                let mut terms = idx.terms();
                while let Some(meta) = terms.next() {
                    let p = idx.postings(&meta);
                    let idf = st.idf(p.df);
                    p.for_each_block(0..idx.blocks(), |b, mut rows, mut i| {
                        let bound = match p.bound(b) {
                            Some(byte) => idf * byte as f32 * (st.k1p1 / 255.0),
                            None => {
                                let (tf, len) = (p.block_tf(b, rows, i) as f32, seg::EDGES[idx.fields[0].blen[b as usize] as usize] as f32);
                                idf * st.k1p1 * tf / (tf + st.c0 + st.c1 * len)
                            }
                        };
                        *if p.bounds.is_some() { &mut stored } else { &mut derived } += 1;
                        let stretch = idf * p.bound_over(b..b + 1) as f32 * (st.k1p1 / 255.0);
                        tighter += (p.bound_over(b..b + 1) < p.top) as usize;
                        while rows != 0 {
                            let (row, tf) = ((b << SHIFT | rows.trailing_zeros()) as usize, p.tf(i) as f32);
                            let score = idf * tf * st.k1p1 / (tf + st.c0 + st.c1 * idx.dl(row) as f32);
                            assert!(score > 0.0 && score <= bound * (1.0 + 1e-6), "block {b} row {row}: {score} above {bound}");
                            assert!(score <= stretch * (1.0 + 1e-6), "block {b} row {row}: {score} above its stretch's {stretch}");
                            i += 1;
                            rows &= rows - 1;
                        }
                    });
                }
            }
        }
        assert!(stored > 5_000 && derived > 5_000 && tighter > 1_000, "{stored} {derived} {tighter}");
    }

    #[test]
    fn stretch_skips_keep_exact_results() {
        // Terms in a few of 625 blocks keep a bound byte per stretch of their rows, and ranked ANDs
        // skip stretches and look-ups by them: pruned results must equal exhaustive ones.
        let docs = zipf_corpus(20_000, 29);
        let idx = Index::build(&docs);
        let segs = [(&idx, &[][..])];
        let mut terms = idx.terms();
        let mut mid = Vec::new(); // terms in 1/32..1/4 of the blocks
        while let Some(meta) = terms.next() {
            let p = idx.postings(&meta);
            if p.bounds.is_none() && p.df * 32 >= idx.blocks() as usize && p.df * 4 < idx.blocks() as usize {
                mid.push(String::from_utf8(terms.term().to_vec()).unwrap());
            }
        }
        assert!(mid.len() > 100, "{} terms in the band", mid.len());
        let mid: HashSet<&str> = mid.iter().map(String::as_str).collect();
        // words of one row, so the AND matches it at least (and its first two words as a phrase)
        let (mut checked, mut s) = (0, 0x9E37u64);
        for i in 0..3000 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let row: Vec<&str> = docs[(s >> 33) as usize % docs.len()].split(' ').collect();
            let mut words: Vec<&str> = row.iter().copied().filter(|w| mid.contains(w)).collect();
            words.dedup();
            words.truncate(2 + i % 2);
            let q = match (i % 5, words.len()) {
                (0, _) if row.len() > 1 => Query::Phrase(row[..2].iter().map(|w| w.to_string()).collect()),
                (_, n) if n > 1 => Query::words(&words, true),
                _ => continue,
            };
            for k in [1, 3, 10] {
                // small k fills the heap, so the threshold prunes, however few rows match
                let (got, want) = (top_k(&segs, &q, k).unwrap(), top_k_exhaustive(&segs, &q, k).unwrap());
                assert_eq!(got, want, "{q:?} top {k}");
                checked += (want.len() == k) as usize;
            }
        }
        assert!(checked > 1_500, "{checked} queries filled the heap");
    }

    #[test]
    fn ands_over_segments_of_very_different_lengths() {
        // A segment of short rows next to one of long rows: the short one's bound bytes were made
        // under an average length a fortieth of the collection's, so every use of them must scale
        // them (a slip in one of the four places that did it once passed every other test). ANDs
        // whose rarest term keeps no bound bytes there, the other term bound bytes.
        let words = |n: usize, seed: u64, lo: usize, hi: usize| {
            let mut s = seed;
            let mut next = move || {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 11) as f64 / (1u64 << 53) as f64
            };
            let row = |next: &mut dyn FnMut() -> f64| {
                let len = lo + (next() * (hi - lo) as f64) as usize;
                (0..len).map(|_| format!("t{}", (next().powi(4) * 50_000.0) as u32)).collect::<Vec<_>>().join(" ")
            };
            (0..n).map(|_| row(&mut next)).collect::<Vec<_>>()
        };
        let (short, long) = (Index::build(&words(20_000, 0x5EED, 2, 12)), Index::build(&words(4_000, 0xFEED, 200, 600)));
        let views = [(&short, &[][..]), (&long, &[][..])];
        let (mut drivers, mut partners, mut terms) = (Vec::new(), Vec::new(), short.terms());
        while let Some(meta) = terms.next() {
            let (p, name) = (short.postings(&meta), String::from_utf8(terms.term().to_vec()).unwrap());
            if long.lookup(name.as_bytes()).is_some() && p.df >= 8 {
                if p.bounds.is_none() { &mut drivers } else { &mut partners }.push(name);
            }
        }
        let mut full = 0;
        for (i, d) in drivers.iter().enumerate().take(400) {
            let q = Query::words(&[d.as_str(), partners[i % partners.len()].as_str()], true);
            for k in [1, 3, 10] {
                let want = top_k_exhaustive(&views, &q, k).unwrap();
                assert_eq!(top_k(&views, &q, k).unwrap(), want, "{q:?} top {k}");
                full += (want.len() == k) as usize;
            }
        }
        assert!(full > 100, "{full} queries filled the heap");
    }

    /// Rows of 1 to about 600 words (log-uniform, as real text varies), words drawn with a heavy
    /// skew from 50,000, a fifth of them repeated: scores spread as in real corpora, so bounds that
    /// are too low show.
    fn zipf_corpus(n: usize, seed: u64) -> Vec<String> {
        let mut s = seed;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 11) as f64 / (1u64 << 53) as f64
        };
        (0..n)
            .map(|_| {
                let len = (next() * 600f64.ln()).exp() as usize;
                let mut words: Vec<String> = Vec::with_capacity(len);
                while words.len() < len {
                    match words.last() {
                        Some(w) if next() < 0.2 => words.push(w.clone()),
                        _ => words.push(format!("t{}", (next().powi(4) * 50_000.0) as u32)),
                    }
                }
                words.join(" ")
            })
            .collect()
    }

    /// Like `corpus`, with a vocabulary of thousands of words so that most are in few blocks.
    fn sparse_corpus(n: usize, seed: u64) -> Vec<String> {
        let mut s = seed;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let doc = |next: &mut dyn FnMut() -> u64| {
            let len = 1 + next() % 60;
            let word = |r: u64| format!("t{}", ((r % 10_000) as f64 / 10_000.0).powi(3) * 6_000.0);
            (0..len).map(|_| word(next()).split('.').next().unwrap().to_string()).collect::<Vec<_>>().join(" ")
        };
        (0..n).map(|_| doc(&mut next)).collect()
    }

    #[test]
    fn ties_go_to_the_lowest_rows() {
        // 300 identical docs span 5 blocks with equal bounds; the top 10 must be rows 0..10 whatever
        // order the blocks are visited in.
        let docs = vec!["a b"; 300];
        let idx = Index::build(&docs);
        for and in [false, true] {
            let rows = top_k(&[(&idx, &[])], &Query::words(&["a", "b"], and), 10).unwrap();
            let rows: Vec<u64> = rows.into_iter().map(|(r, _)| r).collect();
            assert_eq!(rows, (0..10).collect::<Vec<_>>());
        }
    }

    #[test]
    fn ties_survive_rounding_over_thousands_of_terms() {
        // Every row holds the same 3,000 terms once (k1 = 14, b = 0: each term's bound byte is exact,
        // so the margins are all the slack there is), and every row ties. Summed in f32, the score
        // drifts above the summed bounds by more than the margins and the blocks holding the lowest
        // ids (the last ones) were skipped. Empty rows elsewhere vary the idf.
        let p = Params { k1: 14.0, b: 0.0 };
        let text = (0..3000).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        let mut b = Builder::raw(p, Analyzer::whitespace()).unwrap().positions(false);
        (0..640u64).for_each(|row| b.add(640 - row, &text).unwrap()); // the lowest ids in the last block
        let a = b.finish_index();
        let words: Vec<String> = (0..3000).map(|i| format!("w{i}")).collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        for fillers in [10, 25, 26, 90] {
            let mut b = Builder::raw(p, Analyzer::whitespace()).unwrap().positions(false);
            (0..fillers).for_each(|i| b.add(1_000_000 + i, "").unwrap());
            let f = b.finish_index();
            for and in [false, true] {
                let hits = top_k(&[(&a, &[]), (&f, &[])], &Query::words(&words, and), 5).unwrap();
                assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), [1, 2, 3, 4, 5], "{fillers} empty rows, and: {and}");
            }
        }
    }
}
