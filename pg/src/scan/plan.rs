//! Planning the custom scan (spec "The predicate plan", "Index choice"; plan Task 7). For a plain
//! table with `==>` anywhere in its restrictions, the hook chooses the one bitbm25 index that
//! covers every leaf, builds the restriction tree for it, binds the table's `bitbm25.score` calls
//! to its scan, and replaces the table's paths with the scan's: unordered, ordered by the query's
//! sort keys the scan supplies, or the matcher scan when the index can't narrow the tree. A table
//! with no `==>` but filters on a covering index gets filter-only paths beside its others.

use std::ffi::{c_void, CStr, CString};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};

use bitbm25::SortKey;
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

use super::pred::{PlanPred, Tree};
use super::{match_operators, MatchOps};
use crate::scan::Elements;

pub(crate) static mut PATH_METHODS: pg_sys::CustomPathMethods =
    pg_sys::CustomPathMethods { CustomName: c"bitbm25".as_ptr(), PlanCustomPath: Some(plan_custom_path), ReparameterizeCustomPathByChild: None };

pub(crate) static mut SCAN_METHODS: pg_sys::CustomScanMethods = pg_sys::CustomScanMethods { CustomName: c"bitbm25".as_ptr(), CreateCustomScanState: Some(create_state) };

/// A scan over several sources (spec "Counts and aggregates": its own methods, so the count and
/// aggregate hooks, which take 0b's row paths, never read one as a single-index plan).
pub(crate) static mut MULTI_PATH_METHODS: pg_sys::CustomPathMethods =
    pg_sys::CustomPathMethods { CustomName: c"bitbm25 multi".as_ptr(), PlanCustomPath: Some(plan_custom_path), ReparameterizeCustomPathByChild: None };

pub(crate) static mut MULTI_SCAN_METHODS: pg_sys::CustomScanMethods = pg_sys::CustomScanMethods { CustomName: c"bitbm25 multi".as_ptr(), CreateCustomScanState: Some(create_state) };

/// Registers the scans' methods by name (plans are copied and read back by it), in `_PG_init`.
pub(crate) fn register() {
    // SAFETY: statics that live as long as the backend.
    unsafe {
        pg_sys::RegisterCustomScanMethods(&raw const SCAN_METHODS);
        pg_sys::RegisterCustomScanMethods(&raw const MULTI_SCAN_METHODS);
    }
}

pub(crate) static ENABLE_MATCHER_SCAN: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);
pub(crate) static PLANNER_WARNINGS: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static DEBUG_TIMING: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
// on by default (Lead, ruling 23: a bitmap is priced against the heap it saves, and not at all
// when a lower bound on it already loses; README)
pub(crate) static ENABLE_INDEX_PROBE: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);

/// Registers the planner's settings, in `_PG_init`.
pub(crate) fn register_gucs() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_matcher_scan",
        c"Lets a query whose bitbm25 index can't narrow it run as a matcher scan (a heap scan that tests each row).",
        c"Off: such queries raise an error instead.",
        &ENABLE_MATCHER_SCAN,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_index_probe",
        c"Lets a bitbm25 scan read another Postgres index's bitmap for a restriction its bitbm25 indexes don't cover.",
        c"Off: such a restriction is a filter on the scan's rows.",
        &ENABLE_INDEX_PROBE,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.debug_timing",
        c"Emits a NOTICE with each bitbm25 scan's start stages, in microseconds (for profiling).",
        c"",
        &DEBUG_TIMING,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.planner_warnings",
        c"Emits a NOTICE whenever the planner takes a slower bitbm25 path, and why.",
        c"A restriction not pushed down, a matcher scan, a LIMIT not used to stop the scan.",
        &PLANNER_WARNINGS,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

/// How the scan runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Row = 0,
    Matcher = 1,
    /// A multi-source scan (`Private.multi`): intersect or union.
    Multi = 2,
}

/// What planning decided, kept as one `bytea` Const in `custom_private` (copyObject-able).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Private {
    pub(crate) index: pg_sys::Oid,
    pub(crate) mode: Mode,
    pub(crate) keys: Vec<SortKey>,
    /// The sort keys as EXPLAIN shows them.
    pub(crate) key_names: Vec<String>,
    /// LIMIT + OFFSET when the scan may stop by them (`bounded`), else -1.
    pub(crate) k: i64,
    /// An ordered scan's first cursor refill under a LIMIT: the matches it expects to read for k
    /// rows to pass its quals (`cost::first_refill`), else -1.
    pub(crate) first: i64,
    /// The `bitbm25.score` calls bound to this scan: their binding key, policy and variants.
    pub(crate) scores: super::variants::Scores,
    /// This scan's key, for `bitbm25.leaf(S, i)` in its quals.
    pub(crate) scan_key: i64,
    /// Why the statement's aggregates over this scan stay with Postgres (empty: they don't, or
    /// there are none), for EXPLAIN.
    pub(crate) agg_note: String,
    pub(crate) tree: Tree,
    /// Leaves on several indexes (Tasks 16-17): the other bitbm25 indexes, source 1 onward
    /// (`index` is source 0); empty for one index.
    pub(crate) sources: Vec<pg_sys::Oid>,
    /// A streamed multi-source plan (`Mode::Multi`).
    pub(crate) multi: Option<crate::scan::multi::MultiPlan>,
    /// Index-only output (A6): the scan slot's columns, `custom_scan_tlist`'s order (empty: the
    /// heap's tuple, as 0b).
    pub(crate) index_only: Vec<IndexOut>,
    /// LIMIT + OFFSET above inner joins on foreign keys (`join_limit_hint`, A7): it sizes the
    /// ordered cursor's first refill (`first`) and nothing else (`k` stays -1); -1 none.
    pub(crate) k_hint: i64,
    /// The topmost table ancestor of a partition or inheritance child (`relation_root`, spec §4),
    /// whose row-level security and privileges govern what the scan's statistics may show;
    /// InvalidOid for a base relation.
    pub(crate) parent: pg_sys::Oid,
}

/// A column of an index-only scan's slot (A6, spec §6 "Index-only output").
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum IndexOut {
    /// A covered column whose stored value is the heap's: its heap attribute, its engine column
    /// and its type.
    Column { attno: i16, col: u16, ty: pg_sys::Oid },
    /// The relation's `ctid`, read only by the scan's own bound score calls above it: the row's
    /// id (its HOT chain's root), which is what they look the score up by.
    Tid,
}

impl Private {
    /// An unordered scan of `index` for `tree`, under a key of its own, whose bound scores are
    /// `scores`; `parent`: `parent_oid`'s.
    pub(crate) unsafe fn row_scan(index: *mut pg_sys::IndexOptInfo, tree: Tree, scores: super::variants::Scores, parent: pg_sys::Oid) -> Private {
        // SAFETY: the planner's index info.
        let index = unsafe { (*index).indexoid };
        Private { index, mode: Mode::Row, keys: Vec::new(), key_names: Vec::new(), k: -1, first: -1, scores, scan_key: next_key(), agg_note: String::new(), tree, sources: Vec::new(), multi: None, index_only: Vec::new(), k_hint: -1, parent }
    }

    pub(crate) fn ordered(&self) -> bool {
        !self.keys.is_empty()
    }

    pub(crate) fn score_used(&self) -> bool {
        !self.scores.is_empty()
    }

    /// Whether an ordered scan's engine cursor grows eightfold from refill to refill (a column
    /// order with no LIMIT to go by: `bitbm25::Cursor`); otherwise it doubles.
    pub(crate) fn eightfold(&self) -> bool {
        self.k <= 0 && self.keys.iter().any(|k| matches!(k, SortKey::Column { .. }))
    }

    fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(&self.index.to_u32().to_le_bytes());
        o.push(self.mode as u8);
        o.extend_from_slice(&(self.keys.len() as u16).to_le_bytes());
        for (k, name) in self.keys.iter().zip(&self.key_names) {
            match k {
                SortKey::Score => o.extend_from_slice(&[0, 0, 0, 0, 0]),
                SortKey::Column { col, desc, nulls_first } => {
                    o.push(1);
                    o.extend_from_slice(&col.to_le_bytes());
                    o.extend_from_slice(&[*desc as u8, *nulls_first as u8]);
                }
            }
            o.extend_from_slice(&(name.len() as u32).to_le_bytes());
            o.extend_from_slice(name.as_bytes());
        }
        o.extend_from_slice(&self.k.to_le_bytes());
        o.extend_from_slice(&self.first.to_le_bytes());
        self.scores.encode(&mut o);
        o.extend_from_slice(&self.scan_key.to_le_bytes());
        o.extend_from_slice(&(self.agg_note.len() as u32).to_le_bytes());
        o.extend_from_slice(self.agg_note.as_bytes());
        o.extend_from_slice(&(self.sources.len() as u16).to_le_bytes());
        for s in &self.sources {
            o.extend_from_slice(&s.to_u32().to_le_bytes());
        }
        match &self.multi {
            None => o.push(0),
            Some(m) => {
                o.push(1);
                m.encode(&mut o);
            }
        }
        o.extend_from_slice(&self.k_hint.to_le_bytes());
        o.extend_from_slice(&self.parent.to_u32().to_le_bytes());
        o.extend_from_slice(&(self.index_only.len() as u16).to_le_bytes());
        for c in &self.index_only {
            match c {
                IndexOut::Column { attno, col, ty } => {
                    o.push(0);
                    o.extend_from_slice(&attno.to_le_bytes());
                    o.extend_from_slice(&col.to_le_bytes());
                    o.extend_from_slice(&ty.to_u32().to_le_bytes());
                }
                IndexOut::Tid => o.push(1),
            }
        }
        o.extend_from_slice(&self.tree.encode());
        o
    }

    fn decode(b: &[u8]) -> Private {
        let mut at = 0;
        let mut take = |n: usize| {
            let s = &b[at..at + n];
            at += n;
            s
        };
        let index = pg_sys::Oid::from(u32::from_le_bytes(take(4).try_into().unwrap()));
        // every mode its own byte: a copied multi plan read as a row scan would search one index
        let mode = match take(1)[0] {
            0 => Mode::Row,
            1 => Mode::Matcher,
            2 => Mode::Multi,
            b => panic!("a bitbm25 plan's mode byte {b}"),
        };
        let n = u16::from_le_bytes(take(2).try_into().unwrap());
        let (mut keys, mut key_names) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let k = take(5);
            keys.push(if k[0] == 0 { SortKey::Score } else { SortKey::Column { col: u16::from_le_bytes([k[1], k[2]]), desc: k[3] != 0, nulls_first: k[4] != 0 } });
            let len = u32::from_le_bytes(take(4).try_into().unwrap()) as usize;
            key_names.push(String::from_utf8_lossy(take(len)).into_owned());
        }
        let k = i64::from_le_bytes(take(8).try_into().unwrap());
        let first = i64::from_le_bytes(take(8).try_into().unwrap());
        let scores = super::variants::Scores::decode(&mut take);
        let scan_key = i64::from_le_bytes(take(8).try_into().unwrap());
        let len = u32::from_le_bytes(take(4).try_into().unwrap()) as usize;
        let agg_note = String::from_utf8_lossy(take(len)).into_owned();
        let ns = u16::from_le_bytes(take(2).try_into().unwrap());
        let sources = (0..ns).map(|_| pg_sys::Oid::from(u32::from_le_bytes(take(4).try_into().unwrap()))).collect();
        let multi = (take(1)[0] == 1).then(|| crate::scan::multi::MultiPlan::decode(&mut |n| take(n).to_vec()));
        let k_hint = i64::from_le_bytes(take(8).try_into().unwrap());
        let parent = pg_sys::Oid::from(u32::from_le_bytes(take(4).try_into().unwrap()));
        let ni = u16::from_le_bytes(take(2).try_into().unwrap());
        let index_only = (0..ni)
            .map(|_| match take(1)[0] {
                0 => {
                    let c = take(8);
                    IndexOut::Column { attno: i16::from_le_bytes([c[0], c[1]]), col: u16::from_le_bytes([c[2], c[3]]), ty: pg_sys::Oid::from(u32::from_le_bytes(c[4..8].try_into().unwrap())) }
                }
                _ => IndexOut::Tid,
            })
            .collect();
        let tree = Tree::decode(&b[at..]);
        Private { index, mode, keys, key_names, k, first, scores, scan_key, agg_note, tree, sources, multi, index_only, k_hint, parent }
    }

    /// A one-element list holding the encoding as a `bytea` Const.
    pub(crate) unsafe fn to_list(&self) -> *mut pg_sys::List {
        let bytes = self.encode();
        // SAFETY: a bytea datum of our bytes, palloc'd.
        unsafe {
            let d = bytes.as_slice().into_datum().unwrap();
            let c = pg_sys::makeConst(pg_sys::BYTEAOID, -1, pg_sys::InvalidOid, -1, d, false, false);
            let mut l = PgList::<pg_sys::Node>::new();
            l.push(c.cast());
            l.into_pg()
        }
    }

    /// The Private in the first element of `l` (a list `to_list` made, maybe followed by more).
    pub(crate) unsafe fn from_list(l: *mut pg_sys::List) -> Private {
        // SAFETY: the first element is the bytea Const `to_list` made.
        unsafe {
            let c = PgList::<pg_sys::Node>::from_pg(l).at(0).expect("a Private").cast::<pg_sys::Const>();
            let bytes = <&[u8] as FromDatum>::from_polymorphic_datum((*c).constvalue, false, pg_sys::BYTEAOID).unwrap_or(&[]);
            Private::decode(bytes)
        }
    }
}

fn unsupported(what: &str) -> ! {
    crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("{what} is not supported yet"))
        .hint("Rewrite the statement without it; the docs page lists what is supported and the alternatives.")
        .raise()
}

unsafe fn tag(n: *const pg_sys::Node) -> pg_sys::NodeTag {
    // SAFETY: a node.
    unsafe { (*n).type_ }
}

/// Whether `c` is `x ==> y` itself, or `x ==> ANY (array)`.
unsafe fn is_match(c: *mut pg_sys::Node, op: MatchOps) -> bool {
    // SAFETY: a node; an OpExpr's or a ScalarArrayOpExpr's fields when it is one.
    unsafe {
        !c.is_null()
            && match tag(c) {
                pg_sys::NodeTag::T_OpExpr => op.has((*c.cast::<pg_sys::OpExpr>()).opno),
                pg_sys::NodeTag::T_ScalarArrayOpExpr => op.has((*c.cast::<pg_sys::ScalarArrayOpExpr>()).opno),
                _ => false,
            }
    }
}

/// Every `==>` in `node`.
unsafe fn matches_in(node: *mut pg_sys::Node, op: MatchOps) -> Vec<*mut pg_sys::Node> {
    struct Cx {
        op: MatchOps,
        out: Vec<*mut pg_sys::Node>,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: Postgres's expression walker protocol; `cx` is a Cx.
        unsafe {
            if node.is_null() {
                return false;
            }
            let c = &mut *cx.cast::<Cx>();
            if is_match(node, c.op) {
                c.out.push(node.cast());
            }
            pg_sys::expression_tree_walker_impl(node, Some(walk), cx)
        }
    }
    let mut cx = Cx { op, out: Vec::new() };
    // SAFETY: as above.
    unsafe { walk(node, (&mut cx as *mut Cx).cast()) };
    cx.out
}

pub(crate) fn name_of(oid: pg_sys::Oid) -> String {
    // SAFETY: a catalog lookup; null if there is no such relation.
    unsafe {
        let n = pg_sys::get_rel_name(oid);
        if n.is_null() { oid.to_u32().to_string() } else { CStr::from_ptr(n).to_string_lossy().into_owned() }
    }
}

/// Keys for score bindings and scans, unique in this backend.
pub(crate) static NEXT_KEY: AtomicI64 = AtomicI64::new(1);

fn next_key() -> i64 {
    NEXT_KEY.fetch_add(1, Relaxed)
}

/// Planner NOTICEs emitted in this backend (tests).
pub(crate) static NOTICES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn warn(what: impl FnOnce() -> String) {
    // (made only when shown: planning formats nothing it doesn't print)
    if PLANNER_WARNINGS.get() {
        let what = what();
        NOTICES.fetch_add(1, Relaxed);
        pgrx::notice!("bitbm25: {what}");
        #[cfg(any(test, feature = "pg_test"))]
        WARNINGS.with(|w| w.borrow_mut().push(what));
    }
}

/// The settings of `index`'s field that `left` searches: (analyzer, search analyzer, k1, b).
unsafe fn field_settings(index: *mut pg_sys::IndexOptInfo, left: *mut pg_sys::Node) -> (String, String, u64, u64) {
    // SAFETY: the planner's index info and a locked index.
    unsafe {
        let r = PgRelation::with_lock((*index).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
        let d = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
        let text = match crate::scan::pred::bind_on(index, left) {
            Some(crate::scan::pred::KeyBind::Text(k)) => d.base.fields.iter().find(|f| f.column == k as i16 + 1),
            _ => None,
        };
        match text {
            Some(f) => (f.analyzer.clone(), f.search_analyzer.clone(), f.k1.to_bits(), f.b.to_bits()),
            None => d.base.json.as_ref().map_or_else(Default::default, |f| (f.analyzer.clone(), f.search_analyzer.clone(), f.k1.to_bits(), f.b.to_bits())),
        }
    }
}

/// Raises `index-settings-conflict` unless every index of `indexes` holds `left` with the same
/// settings (a `==>` bound to one of them must mean what it means on any).
pub(crate) unsafe fn check_same_settings(indexes: &[*mut pg_sys::IndexOptInfo], left: *mut pg_sys::Node) {
    // SAFETY: the planner's index infos.
    unsafe {
        let Some(&first) = indexes.first() else { return };
        let s = field_settings(first, left);
        if let Some(&other) = indexes.iter().find(|&&i| field_settings(i, left) != s) {
            let mut names = [name_of((*first).indexoid), name_of((*other).indexoid)];
            names.sort();
            crate::diag::Diag::new("index-settings-conflict", PgSqlErrorCode::ERRCODE_AMBIGUOUS_PARAMETER, format!("bitbm25 indexes {} and {} hold the searched column with different settings; drop one", names[0], names[1]))
                .hint(format!("Drop one, or take one out of planning: ALTER INDEX {} SET (retired = true).", names[1]))
                .raise();
        }
    }
}

/// The index every `==>` of `rel` is answered by (spec "Index choice"): retired indexes and
/// partial ones whose predicate isn't implied are left out; candidates must agree on each field's
/// settings; the winner covers every leaf, then the most filters, then the fewest pages, then the
/// lowest oid.
/// No index covering every leaf: a cover (leaves on several indexes, Tasks 16-17), greedy — the
/// index holding the most leaves not yet held, ties by fewest pages, then lowest oid.
/// Returns the cover and every live bitbm25 index of the relation (filter sources come from them).
unsafe fn choose_index(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry, op: MatchOps, lefts: &[*mut pg_sys::Node]) -> (Vec<*mut pg_sys::IndexOptInfo>, Vec<*mut pg_sys::IndexOptInfo>) {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let am = crate::am::bitbm25_am();
        let all: Vec<*mut pg_sys::IndexOptInfo> = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).ptrs().filter(|&i| (*i).relam == am).collect();
        // every bitbm25 index considered goes into the plan's dependencies: ALTER INDEX ... SET
        // (retired) on any of them replans cached statements
        for &i in &all {
            (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, (*i).indexoid);
        }
        let live: Vec<_> = all.iter().copied().filter(|&i| !crate::options::is_retired(&PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE))).collect();
        let relid = (*rte).relid;
        for &left in lefts {
            let candidates: Vec<_> = live.iter().copied().filter(|&i| crate::scan::pred::leaf_matches(i, left)).collect();
            let eligible: Vec<_> = candidates.iter().copied().filter(|&i| (*i).indpred.is_null() || (*i).predOK).collect();
            let column = if tag(left) == pg_sys::NodeTag::T_Var {
                let a = pg_sys::get_attname(relid, (*left.cast::<pg_sys::Var>()).varattno, true);
                if a.is_null() { "?".into() } else { CStr::from_ptr(a).to_string_lossy().into_owned() }
            } else {
                "(expression)".into()
            };
            if eligible.is_empty() {
                let d = crate::diag::Diag::new("operator-without-index", PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT, format!("==> on {}.{column} needs a bitbm25 index on that column", name_of(relid)));
                match candidates.first() {
                    Some(&p) => d
                        .detail(format!("the partial index {} does not cover this query", name_of((*p).indexoid)))
                        .hint("Add the partial index's predicate to the query, or create a bitbm25 index without one.")
                        .raise(),
                    None => d.hint(format!("CREATE INDEX ON {} USING bitbm25 ({column})", name_of(relid))).raise(),
                }
            }
            let first = field_settings(eligible[0], left);
            if let Some(&other) = eligible.iter().find(|&&i| field_settings(i, left) != first) {
                let mut names = [name_of((*eligible[0]).indexoid), name_of((*other).indexoid)];
                names.sort();
                crate::diag::Diag::new("index-settings-conflict", PgSqlErrorCode::ERRCODE_AMBIGUOUS_PARAMETER, format!("bitbm25 indexes {} and {} on {}.{column} have different settings; drop one", names[0], names[1], name_of(relid)))
                    .hint(format!("Drop one, or take one out of planning: ALTER INDEX {} SET (retired = true).", names[1]))
                    .raise();
            }
        }
        let covering: Vec<_> = live.iter().copied().filter(|&i| ((*i).indpred.is_null() || (*i).predOK) && lefts.iter().all(|&l| crate::scan::pred::leaf_matches(i, l))).collect();
        if covering.is_empty() {
            // every leaf has an eligible index (above), so each round holds at least one more
            let ok: Vec<_> = live.iter().copied().filter(|&i| (*i).indpred.is_null() || (*i).predOK).collect();
            let (mut open, mut cover): (Vec<_>, Vec<*mut pg_sys::IndexOptInfo>) = (lefts.to_vec(), Vec::new());
            while !open.is_empty() {
                let held = |i: *mut pg_sys::IndexOptInfo| open.iter().filter(|&&l| crate::scan::pred::leaf_matches(i, l)).count();
                let best = *ok.iter().filter(|i| !cover.contains(*i)).max_by_key(|&&i| (held(i), std::cmp::Reverse((*i).pages), std::cmp::Reverse((*i).indexoid.to_u32()))).unwrap();
                open.retain(|&l| !crate::scan::pred::leaf_matches(best, l));
                cover.push(best);
            }
            return (cover, live);
        }
        if covering.len() == 1 {
            return (covering, live);
        }
        let filters = |i: *mut pg_sys::IndexOptInfo| {
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            let d = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
            count_filters(&crate::scan::pred::build(root, rel, i, &d, op, &[]).tree.pred)
        };
        (vec![*covering.iter().max_by_key(|&&i| (filters(i), std::cmp::Reverse((*i).pages), std::cmp::Reverse((*i).indexoid.to_u32()))).unwrap()], live)
    }
}

fn count_filters(p: &PlanPred) -> usize {
    match p {
        PlanPred::Filter { .. } => 1,
        PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().map(count_filters).sum(),
        PlanPred::Not(c) => count_filters(c),
        _ => 0,
    }
}

/// Whether `rel` is an append-relation child (a partition, an inheritance child, a flattened UNION
/// ALL's arm): the only relations with `ancestors`. The callers below test it inline first, so
/// planning a base relation pays one comparison for partition support, never a call or a walk.
#[inline(always)]
unsafe fn is_child(rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: the planner's relation.
    unsafe { (*rel).reloptkind == pg_sys::RelOptKind::RELOPT_OTHER_MEMBER_REL }
}

/// `rel`'s append-relation ancestors, nearest first (walking `append_rel_array`'s
/// `parent_relid`); none for a base relation.
unsafe fn ancestors(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Vec<pg_sys::Index> {
    // SAFETY: the planner's arrays, indexed by relids below simple_rel_array_size.
    unsafe {
        let mut up = Vec::new();
        if (*rel).reloptkind != pg_sys::RelOptKind::RELOPT_OTHER_MEMBER_REL || (*root).append_rel_array.is_null() {
            return up;
        }
        let mut relid = (*rel).relid;
        // (each step goes up one level, so at most simple_rel_array_size steps)
        for _ in 0..(*root).simple_rel_array_size {
            let a = *(*root).append_rel_array.add(relid as usize);
            if a.is_null() {
                break;
            }
            relid = (*a).parent_relid;
            up.push(relid);
        }
        up
    }
}

/// The top parent's relid of an append-relation child, a flattened UNION ALL's subquery included
/// (the last of its `ancestors`); None for a base relation.
#[inline]
pub(crate) unsafe fn top_parent(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Option<pg_sys::Index> {
    // SAFETY: as `ancestors`.
    unsafe { if is_child(rel) { ancestors(root, rel).last().copied() } else { None } }
}

/// The relid of `rel`'s topmost table ancestor: its `ancestors` while each is a table, as
/// Postgres's examine_variable walks them to check its statistics' privileges. A partition in a
/// flattened UNION ALL answers to its partitioned table, never to the UNION ALL's subquery above
/// it; None for a base relation or a UNION ALL arm.
pub(crate) unsafe fn relation_root(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Option<pg_sys::Index> {
    // SAFETY: the planner's range table, indexed by the relids `ancestors` returns.
    unsafe { ancestors(root, rel).into_iter().take_while(|&p| (**(*root).simple_rte_array.add(p as usize)).rtekind == pg_sys::RTEKind::RTE_RELATION).last() }
}

/// The table oid of `rel`'s topmost table ancestor (`relation_root`), whose row-level security and
/// privileges govern a child read through it (spec §4); InvalidOid for a base relation or a UNION
/// ALL arm, which answer to their own.
#[inline]
pub(crate) unsafe fn parent_oid(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> pg_sys::Oid {
    // SAFETY: the planner's range table.
    unsafe {
        if !is_child(rel) {
            return pg_sys::InvalidOid;
        }
        relation_root(root, rel).map_or(pg_sys::InvalidOid, |t| (**(*root).simple_rte_array.add(t as usize)).relid)
    }
}

/// Whether security quals (row-level security, a security-barrier view) govern `rel`'s rows: its
/// own RTE's, or a child's ancestors' (Postgres gives a child's RTE none: the parent's policies
/// reach it as restrictions, whatever policies the child has of its own).
#[inline]
pub(crate) unsafe fn secured(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: the planner's range table, indexed by `rel`'s relid and its ancestors'.
    unsafe {
        let quals = |i: pg_sys::Index| !(**(*root).simple_rte_array.add(i as usize)).securityQuals.is_null();
        quals((*rel).relid) || (is_child(rel) && ancestors(root, rel).into_iter().any(quals))
    }
}

/// The hook's work for one base relation or partition (called after any previous hook).
pub(crate) unsafe fn set_rel_pathlist(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry) {
    let Some(op) = match_operators() else { return };
    // SAFETY: the planner's structures for this relation, read as the planner leaves them.
    unsafe {
        // a partitioned table or an inheritance parent (`inh`, also an intermediate partitioned
        // table): Postgres plans each child (below) and appends them; the parent's own index list
        // reads no child's rows (a partitioned index has no storage). Children are planned only
        // under a table parent (R37): a flattened UNION ALL arm can stand twice for one table.
        if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION || (*rte).inh {
            return;
        }
        match (*rel).reloptkind {
            pg_sys::RelOptKind::RELOPT_BASEREL => {}
            pg_sys::RelOptKind::RELOPT_OTHER_MEMBER_REL => match top_parent(root, rel) {
                Some(top) if (**(*root).simple_rte_array.add(top as usize)).rtekind == pg_sys::RTEKind::RTE_RELATION => {
                    // review M1: the partitioned table's own join clauses, which a join above
                    // its Append evaluates, bound through this partition (every member's target
                    // then carries tableoid, which picks each row's partition's index)
                    if crate::scan::shape::bind_parent_matches(root, rel, top, op) > 0 {
                        carry_tableoid(root, &family_of(root, top));
                    }
                }
                _ => return,
            },
            _ => return,
        }
        // a relation Postgres proved empty keeps its one empty path, as Postgres's own
        // set_rel_pathlist leaves it (nor are its pages in total_table_pages, which pricing a
        // heap's reads takes them from); no row reaches a ==> or a scoring call
        if pg_sys::is_dummy_rel(rel) {
            return;
        }
        let found = || PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).ptrs().flat_map(|r| matches_in((*r).clause.cast(), op)).collect::<Vec<*mut pg_sys::Node>>();
        let mut leaves = found();
        // a ==> a join node or a filter may evaluate (query text from another relation or the
        // same row, any ==> in a join clause) is bound to its index first (ruling 26); the bound
        // ones are match_bound calls then, no longer leaves here
        if crate::scan::shape::bind_matches(root, rel, op, &leaves) > 0 {
            leaves = found();
        }
        // an ==> ANY in a join clause can't be bound (match_bound takes one query text)
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).ptrs() {
            for m in matches_in((*r).clause.cast(), op) {
                if tag(m) == pg_sys::NodeTag::T_ScalarArrayOpExpr {
                    let (_, arr) = crate::scan::pred::match_args(m).expect("two arguments");
                    if pg_sys::pull_varnos(root, arr).is_null() {
                        crate::scan::pred::array_form_unsupported("==> ANY (..) in a join's ON clause or a NOT EXISTS isn't supported: write it as an OR of ==>, or move it to WHERE");
                    }
                    crate::scan::pred::array_form_unsupported("==> ANY (..) whose array references a column");
                }
            }
        }
        if leaves.is_empty() {
            // nothing here scores this relation's rows, so an order by its score is refused now,
            // not left to whichever plan runs (an error, or every score 0 on a filter scan); any
            // scoring function, so each raises the same id whatever the plan
            if join_bound_indexes(rel).is_empty() {
                if let Some(what) = orders_by_score(root, rel) {
                    crate::scan::exec::unbound(what);
                }
            }
            join_only_paths(root, rel, rte, op);
            filter_only_paths(root, rel, rte, op);
            return;
        }
        // (the scan would return every match, not the sample)
        if !(*rte).tablesample.is_null() {
            unsupported("==> with TABLESAMPLE");
        }
        if !(*(*root).parse).onConflict.is_null() {
            unsupported("==> in INSERT ... ON CONFLICT");
        }
        let lefts: Vec<*mut pg_sys::Node> = leaves.iter().filter_map(|&o| crate::scan::pred::match_args(o).map(|a| a.0)).collect();
        let t0 = DEBUG_TIMING.get().then(|| (std::time::Instant::now(), instructions()));
        let mut marks: Vec<(&str, u128, u64)> = Vec::new();
        let mut mark = |n: &'static str| {
            if let Some((t, i)) = t0 {
                marks.push((n, t.elapsed().as_micros(), instructions().saturating_sub(i)));
            }
        };
        #[cfg(any(test, feature = "pg_test"))]
        LAST_PATHS.with(|p| p.borrow_mut().clear());
        let (cover, live) = choose_index(root, rel, rte, op, &lefts);
        let index = cover[0];
        mark("choose");
        for &i in &cover {
            check_built_with((*i).indexoid);
        }
        mark("check");
        let read = |i: *mut pg_sys::IndexOptInfo| {
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r))
        };
        let desc = read(index);
        let other_descs: Vec<_> = cover[1..].iter().map(|&i| read(i)).collect();
        let others: Vec<(*mut pg_sys::IndexOptInfo, &crate::descriptor::Descriptor)> = cover[1..].iter().copied().zip(other_descs.iter().map(|d| &**d)).collect();
        mark("desc");
        let built = crate::scan::pred::build_cover(root, rel, index, &desc, &others, op, &[]);
        mark("build");
        #[cfg(any(test, feature = "pg_test"))]
        LAST_TREE.with(|t| *t.borrow_mut() = Some(built.tree.clone()));
        let scores = bind_scores(root, rel, &built.tree, &desc);
        mark("bind");
        // a join-bound ==> (review I1): a score is only the parameterized scan's, whose tree holds
        // that leaf, and only when every join-bound ==> is on its index; any other path's score
        // would drop a leaf, so there it is score-unbound
        let joined = !(*rel).joininfo.is_null();
        let bound = join_bound_indexes(rel);
        let param_scores = if joined && bound.iter().all(|&o| o == (*index).indexoid) { scores.clone() } else { Default::default() };
        let scores = if bound.is_empty() { scores } else { Default::default() };

        (*rel).pathlist = std::ptr::null_mut();
        (*rel).partial_pathlist = std::ptr::null_mut();
        if cover.len() > 1 {
            multi_paths(root, rel, rte, op, &cover, &live, &built, false, true, scores);
            return;
        }
        let est = crate::scan::cost::estimate(root, rel, index, tree_restrictions(rel, &built.tree), &crate::scan::pred::key_filters(root, &built.tree, &built.exprs, &desc));
        mark("estimate");
        let base = Private::row_scan(index, built.tree.clone(), scores, parent_oid(root, rel));
        if PLANNER_WARNINGS.get() {
            for (text, rule) in residual_reasons(&built.tree) {
                warn(|| format!("{text} is not pushed down: {}", rule.message()));
            }
        }
        if built.tree.admits_every_row_given(desc.base.indexes_every_row) {
            // a streamed form over the index and bitmap sources: the matcher competes only where
            // neither form applies (spec "Cost and choice")
            if multi_paths(root, rel, rte, op, &cover, &live, &built, true, true, base.scores.clone()) {
                return;
            }
            if !ENABLE_MATCHER_SCAN.get() {
                crate::diag::Diag::new("matcher-scan-disabled", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "the matcher scan is turned off, and the index can't narrow this query")
                    .detail("Every row may match: a restriction the index doesn't evaluate sits beside a ==> under OR (or the only ==> is inside such a restriction).")
                    .hint("SET bitbm25.enable_matcher_scan = on (a heap scan that tests each row), or rewrite the OR so each branch has a ==> or a covered column.")
                    .raise();
            }
            // the matcher builds each heap row's index values before any qual runs: an index
            // expression would run on rows row-level security hides (an error, or a leak through
            // a non-leakproof function) — Codex r5 blocking 2
            // ponytail: refused; evaluating the security quals before FormIndexDatum would allow it
            // (a partial index's predicate too: the matcher tests it on every row)
            if secured(root, rel) && (!(*index).indexprs.is_null() || !(*index).indpred.is_null()) {
                unsupported("a matcher scan over an expression or partial index under row-level security");
            }
            warn(|| "the index can't narrow this query: a matcher scan tests every row".into());
            let all = (*rel).tuples.max(1.0);
            let lateral = if (*rel).lateral_relids.is_null() { std::ptr::null_mut() } else { pg_sys::get_baserel_parampathinfo(root, rel, (*rel).lateral_relids) };
            let matcher = Private { mode: Mode::Matcher, ..base };
            // its participants build each row's index values and test the index's predicate
            let partial = (lateral.is_null() && workers_possible(rel) && index_parallel_safe(index)).then(|| matcher.clone());
            add_path(rel, matcher, &built, std::ptr::null_mut(), all, (0.0, crate::scan::cost::matcher(rel)), lateral);
            if let Some(m) = partial {
                add_partial_matcher(root, rel, m, &built);
            }
            return;
        }
        // a relation with lateral references: every path parameterized by at least them
        let lateral = if (*rel).lateral_relids.is_null() { std::ptr::null_mut() } else { pg_sys::get_baserel_parampathinfo(root, rel, (*rel).lateral_relids) };
        let ordered = supported_pathkeys(root, rel, index, &desc);
        // decision 25 (option C): with bitbm25.enable_generic_order_pushdown, no unordered scan for
        // a generic plan's `==> $n` when the ordered one gives the whole order (the setting first:
        // off, planning does no more than before)
        let unordered = !(crate::scale::ENABLE_GENERIC_ORDER_PUSHDOWN.get() && lateral.is_null() && generic_order_given(root, rel, op, ordered.as_ref()));
        if unordered {
            add_path(rel, base.clone(), &built, std::ptr::null_mut(), (*rel).rows, crate::scan::cost::row_scan(&est, false, -1, false), lateral);
        }
        // the partial paths' copy of the order, made only when a worker can be planned (planning
        // pays nothing for them at bitbm25.max_parallel_workers = 0)
        let partial = lateral.is_null() && workers_possible(rel);
        let partial_order = if partial { ordered.clone() } else { None };
        if let Some((keys, names, pathkeys)) = ordered {
            let k = limit_hint(root, &pathkeys);
            if k < 0 && (*root).limit_tuples > 0.0 {
                warn(|| "the LIMIT can't stop the scan early here (a join, a lock, DISTINCT or a partial order sits between them)".into());
            }
            let mut p = Private { keys, key_names: names, k: if lateral.is_null() { k } else { -1 }, ..base.clone() };
            p.first = crate::scan::cost::first_refill(&est, p.k);
            if p.k < 0 && lateral.is_null() {
                p.k_hint = join_limit_hint(root, rel, &pathkeys);
                if p.k_hint > 0 {
                    p.first = crate::scan::cost::first_refill(&est, p.k_hint);
                }
            }
            // (M-1: under the join limit hint, priced as the same top k alone: each scan row joins
            // one row, so the Limit above the join takes k/rows of the scan's run, as of its own)
            let cost = crate::scan::cost::row_scan(&est, true, p.k.max(p.k_hint), p.eightfold());
            add_path(rel, p, &built, pathkeys, (*rel).rows, cost, lateral);
        }
        if partial {
            add_partial_paths(root, rel, &base, &built, &est, partial_order, unordered);
        }
        if joined {
            param_paths(root, rel, index, &desc, op, &Private { scores: param_scores, ..base.clone() });
        }
        mark("paths");
        multi_paths(root, rel, rte, op, &cover, &live, &built, true, unordered, base.scores.clone());
        mark("multi");
        if t0.is_some() {
            pgrx::notice!("bitbm25 planning (us, instructions since the first): {}", marks.iter().map(|(n, t, i)| format!("{n} {t} {i}")).collect::<Vec<_>>().join(", "));
        }
    }
}

/// Instructions this process has retired (`proc_pid_rusage`; 0 off macOS), for `debug_timing`.
fn instructions() -> u64 {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        }
        let mut info = [0u64; 64]; // rusage_info_v4 is 296 bytes; ri_instructions is word 31
        // SAFETY: the buffer is larger than rusage_info_v4 (flavor 4).
        if unsafe { proc_pid_rusage(std::process::id() as i32, 4, info.as_mut_ptr()) } == 0 {
            return info[31];
        }
    }
    0
}

/// Multi-source paths (spec "Several indexes and other Postgres indexes in one scan") over the
/// cover's tree `cover_built`. `single`: one index covers every leaf (0b's paths are already
/// offered): then multi paths come only with a filter source (another bitbm25 index covering a
/// filter that index doesn't) and compete beside 0b's. Otherwise the cover's: intersect per
/// driving set and union, each where it applies; the matcher over every source only where
/// neither does. Part B's scoring (a policy, a variant, `max_score`, `explain_score`) runs on
/// 0b's paths and the matcher only: with it, no multi path beside one index, and over several
/// the matcher alone. `unordered`: beside one index, whether its unordered scan was offered
/// (decision 25's option C takes it out, and so the unordered multi paths); over several, option
/// C is judged here, by the multi plans' own orders.
#[allow(clippy::too_many_arguments)]
unsafe fn multi_paths(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry, op: MatchOps, cover: &[*mut pg_sys::IndexOptInfo], live: &[*mut pg_sys::IndexOptInfo], cover_built: &crate::scan::pred::Built, single: bool, unordered: bool, scores: super::variants::Scores) -> bool {
    use crate::scan::multi::{self, Form, MultiPlan, Source};
    use crate::scan::shape::MultiForm;
    let scoring = scores.needs_execution();
    if single && scoring {
        return false;
    }
    // SAFETY: the planner's structures for this relation.
    unsafe {
        // filter sources: live bitbm25 indexes outside the cover, when a restriction stays a
        // residual for want of a covered column (only then is there work); a plan's sources
        // number at most 256, the cover's first
        fn uncovered(p: &PlanPred) -> bool {
            match p {
                PlanPred::Residual { rule, .. } => matches!(rule, crate::scan::pred::Rule::UncoveredColumn | crate::scan::pred::Rule::JsonPathNotIndexed),
                PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().any(uncovered),
                PlanPred::Not(c) => uncovered(c),
                _ => false,
            }
        }
        let candidates: Vec<*mut pg_sys::IndexOptInfo> = if uncovered(&cover_built.tree.pred) {
            live.iter().copied().filter(|i| !cover.contains(i) && ((**i).indpred.is_null() || (**i).predOK)).take(256usize.saturating_sub(cover.len())).collect()
        } else {
            Vec::new()
        };
        // bitmap sources: other Postgres indexes answering a residual (Task 18); a table with no
        // such index has nothing to probe (and nothing to warn about: the residual's own warning
        // says it stays a filter)
        let probe = ENABLE_INDEX_PROBE.get() && cover_built.tree.pred.has_residual() && multi::probe_indexes(rel);
        if single && candidates.is_empty() && !probe {
            return false;
        }
        // beside one index, bitmap sources are the only reason for a plan here: none is priced
        // when none can be chosen (ruling 23)
        if single && candidates.is_empty() && crate::scan::shape::DEBUG_MULTI_INDEX.get() == MultiForm::Auto && bitmaps_cannot_win(root, rel, cover_built) {
            return false;
        }
        // (bitbm25.debug_timing: each stage's instructions since here)
        let i0 = DEBUG_TIMING.get().then(instructions);
        let note = |n: &str| {
            if let Some(i) = i0 {
                pgrx::notice!("bitbm25 multi planning (instructions): {n} {}", instructions().saturating_sub(i));
            }
        };
        let read = |i: *mut pg_sys::IndexOptInfo| {
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r))
        };
        let pool: Vec<*mut pg_sys::IndexOptInfo> = cover.iter().copied().chain(candidates.iter().copied()).collect();
        let descs: Vec<_> = pool.iter().map(|&i| read(i)).collect();
        let others: Vec<(*mut pg_sys::IndexOptInfo, &crate::descriptor::Descriptor)> = pool[1..].iter().copied().zip(descs[1..].iter().map(|d| &**d)).collect();
        // (no candidate: the cover's tree as built)
        let mut built = if candidates.is_empty() {
            crate::scan::pred::Built { tree: cover_built.tree.clone(), exprs: cover_built.exprs.clone(), leaf_exprs: cover_built.leaf_exprs.clone(), residual_nodes: cover_built.residual_nodes.clone() }
        } else {
            crate::scan::pred::build_cover(root, rel, pool[0], &descs[0], &others, op, &[])
        };
        // the candidates no filter landed on leave the plan; the others are renumbered after the cover
        let mut keep: Vec<usize> = (0..cover.len()).collect();
        let mut map: Vec<u8> = multi::numbers(pool.len()).collect();
        for k in cover.len()..pool.len() {
            if multi::has_filter_of(&built.tree.pred, k as u8) {
                map[k] = keep.len() as u8;
                keep.push(k);
            }
        }
        multi::renumber_filters(&mut built.tree.pred, &map);
        let mut sources: Vec<Source> = keep.iter().map(|&k| Source::Index { holds_every_row: descs[k].base.indexes_every_row }).collect();
        let mut names: Vec<String> = keep.iter().map(|&k| name_of((*pool[k]).indexoid)).collect();
        // each source's (cost, selectivity) and path when it is a bitmap
        let mut costs: Vec<(f64, f64)> = vec![(0.0, 1.0); sources.len()];
        let mut bitmap_paths: Vec<*mut pg_sys::Path> = vec![std::ptr::null_mut(); sources.len()];
        note("tree");
        if probe {
            for group in multi::bitmap_groups(&built.tree.pred) {
                let texts: Vec<String> = group.iter().map(|&c| built.tree.residuals[c as usize].clone()).collect();
                // (a plan's sources number at most 256: past that a residual stays a filter)
                let found = if sources.len() < 256 {
                    let node = match group.as_slice() {
                        [c] => built.residual_nodes[*c as usize].0,
                        _ => {
                            let mut l = PgList::<pg_sys::Node>::new();
                            group.iter().for_each(|&c| l.push(built.residual_nodes[c as usize].0));
                            pg_sys::make_orclause(l.into_pg()).cast()
                        }
                    };
                    let level = group.iter().map(|&c| built.residual_nodes[c as usize].1).max().unwrap_or(0);
                    multi::bitmap_source(root, rel, node, level)
                } else {
                    None
                };
                let Some((path, ixs)) = found else {
                    warn(|| format!("{} has no index to probe: it stays a filter", texts.join(" OR ")));
                    continue;
                };
                let (mut c, mut sel) = (0.0, 0.0);
                pg_sys::cost_bitmap_tree_node((*path.cast::<pg_sys::BitmapHeapPath>()).bitmapqual, &mut c, &mut sel);
                names.push(ixs.iter().map(|&o| name_of(o)).collect::<Vec<_>>().join(", "));
                let text = if let [t] = texts.as_slice() { unwrap_parens(t) } else { texts.join(" OR ") };
                sources.push(Source::Bitmap { clauses: group, plan: u16::MAX, text, indexes: ixs });
                costs.push((c, sel));
                bitmap_paths.push(path);
            }
        }
        note("bitmaps");
        if single && sources.len() == 1 {
            return false;
        }
        for &k in &keep[cover.len()..] {
            check_built_with((*pool[k]).indexoid);
        }
        let tree = &built.tree;
        let drivers = multi::drivers(tree, &sources);
        let union = multi::union_applies(tree, &sources);
        let forced = crate::scan::shape::DEBUG_MULTI_INDEX.get();
        let applies = match forced {
            MultiForm::Intersect => !drivers.is_empty(),
            MultiForm::Union => union,
            MultiForm::Matcher | MultiForm::Auto => true,
        };
        if !applies {
            pgrx::notice!("bitbm25.debug_multi_index = {} does not apply to this query; planning as auto", if forced == MultiForm::Intersect { "intersect" } else { "union" });
        }
        let forced = if applies { forced } else { MultiForm::Auto };
        let (intersect, union) = match forced {
            _ if scoring => (false, false),
            MultiForm::Intersect => (true, false),
            MultiForm::Union => (false, true),
            MultiForm::Matcher => (false, false),
            MultiForm::Auto => (!drivers.is_empty(), union),
        };
        if single && forced == MultiForm::Matcher {
            return false;
        }
        // (0b's paths warned already beside one index)
        if !single {
            for (text, rule) in residual_reasons(tree) {
                warn(|| format!("{text} is not pushed down: {}", rule.message()));
            }
        }
        let lateral = if (*rel).lateral_relids.is_null() { std::ptr::null_mut() } else { pg_sys::get_baserel_parampathinfo(root, rel, (*rel).lateral_relids) };
        let base = Private {
            index: (*pool[0]).indexoid,
            mode: Mode::Multi,
            keys: Vec::new(),
            key_names: Vec::new(),
            k: -1,
            first: -1,
            scores,
            scan_key: next_key(),
            agg_note: String::new(),
            tree: tree.clone(),
            sources: keep[1..].iter().map(|&k| (*pool[k]).indexoid).collect(),
            multi: None,
            index_only: Vec::new(),
            k_hint: -1,
            parent: parent_oid(root, rel),
        };
        let indexes: Vec<*mut pg_sys::IndexOptInfo> = keep.iter().map(|&k| pool[k]).collect();
        let sel = |k: u8, form: &Form| crate::scan::cost::source_selectivity(root, rel, tree, &built.leaf_exprs, k, form, &sources, &costs);
        let mut plans: Vec<MultiPlan> = Vec::new();
        if intersect {
            let mut order = drivers.clone();
            let f = Form::Intersect { driving: Vec::new() };
            order.sort_by(|&a, &b| sel(a, &f).total_cmp(&sel(b, &f)));
            // ponytail: the driving sets tried are the prefixes of the drivers by selectivity, not
            // every subset (2^n); a prefix holds the most selective sources first
            for n in 1..=order.len() {
                let mut driving = order[..n].to_vec();
                driving.sort();
                plans.push(MultiPlan { sources: sources.clone(), form: Form::Intersect { driving }, nra: false, key_source: None });
            }
            // (tests: a driving set by source name)
            #[cfg(any(test, feature = "pg_test"))]
            if let Some(want) = crate::scan::multi::FORCE_DRIVING.with(|f| f.borrow().clone()) {
                let driving: Vec<u8> = multi::numbers(names.len()).filter(|&k| want.contains(&names[k as usize])).collect();
                plans = vec![MultiPlan { sources: sources.clone(), form: Form::Intersect { driving }, nra: false, key_source: None }];
            }
        }
        if union {
            plans.push(MultiPlan { sources: sources.clone(), form: Form::Union, nra: false, key_source: None });
        }
        // review (RLS 1): a probe computes its source's index values from the candidate's heap
        // row before any qual runs, the security quals too: under a policy, no plan probes an
        // expression or partial index (the matcher's rule; scores are what probe)
        if secured(root, rel) && base.score_used() {
            plans.retain(|m| m.probed(tree).iter().all(|&k| (*indexes[k as usize]).indexprs.is_null() && (*indexes[k as usize]).indpred.is_null()));
        }
        // beside one index and no filter source, a plan reading no bitmap is 0b's plan again (and
        // would win its ties on rows alone): not offered unless forced (ruling 23)
        if single && candidates.is_empty() && forced == MultiForm::Auto {
            plans.retain(|m| !m.bitmaps().is_empty());
        }
        note("plans");
        let added = !plans.is_empty();
        // a forced form is the plan: 0b's paths beside it go, partial ones too
        if added && single && forced != MultiForm::Auto {
            (*rel).pathlist = std::ptr::null_mut();
            (*rel).partial_pathlist = std::ptr::null_mut();
        }
        // Task 19 (spec "Top-k"): the query's order where a plan supplies it — score descending
        // by NRA (an intersect with no probed source) or TA (a union), or column keys all in one
        // driving source (that source streams in their order; Postgres sorts each group by score)
        let score_pk = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).at(0).filter(|&pk| score_desc(pk, rel));
        let nra_ok = score_pk.is_some() && {
            let texts = crate::scan::pred::const_texts(&built);
            multi::nra_applies(tree, &texts.iter().map(|t| Some(t.as_str())).collect::<Vec<_>>())
        };
        let column_keys = |k: u8| -> Option<(Vec<SortKey>, Vec<String>, *mut pg_sys::List)> {
            let (keys, names, pks) = supported_pathkeys(root, rel, indexes[k as usize], &descs[keep[k as usize]])?;
            let n = keys.iter().position(|k| *k == SortKey::Score).unwrap_or(keys.len());
            let mut l = PgList::<pg_sys::PathKey>::new();
            PgList::<pg_sys::PathKey>::from_pg(pks).ptrs().take(n).for_each(|p| l.push(p));
            (n > 0).then(|| (keys[..n].to_vec(), names[..n].to_vec(), l.into_pg()))
        };
        // an index a probe may compute values of under a policy (review RLS 1)
        let guarded = secured(root, rel);
        let plain = |k: u8| !guarded || ((*indexes[k as usize]).indexprs.is_null() && (*indexes[k as usize]).indpred.is_null());
        // over several indexes, option C (as `generic_order_given`): with a generic parameter
        // driving the estimate, the unordered plans wait, offered only if no plan gives the
        // whole order under a known k
        let generic = !single && crate::scale::ENABLE_GENERIC_ORDER_PUSHDOWN.get() && lateral.is_null() && generic_drives(root, rel, op);
        let (mut waiting, mut pushed) = (Vec::new(), false);
        for mut m in plans {
            // the bitmaps this plan reads are its custom_paths, in source order
            let mut children = Vec::new();
            for k in m.bitmaps() {
                if let Source::Bitmap { plan, .. } = &mut m.sources[k as usize] {
                    *plan = children.len() as u16;
                }
                children.push(bitmap_paths[k as usize]);
            }
            let mut tree = tree.clone();
            tree.implied = multi::implied_for(&tree, &m.form, &m.sources);
            let (startup, total, rows) = crate::scan::cost::multi_cost(root, rel, &tree, &built.leaf_exprs, &m, &indexes, &costs, false, -1);
            warn(|| format!("the ==> predicates combine {}: {}", names.join(", "), match &m.form {
                Form::Intersect { driving } => format!("intersect driven by {}", driving.iter().map(|&k| names[k as usize].clone()).collect::<Vec<_>>().join(", ")),
                Form::Union => "union".into(),
            }));
            let ordered = match (&m.form, score_pk) {
                (Form::Intersect { .. }, Some(pk)) if nra_ok && m.probed(&tree).is_empty() => Some((MultiPlan { nra: true, ..m.clone() }, vec![SortKey::Score], vec!["score DESC".to_string()], list1(pk))),
                // TA probes every stream for the rows the others return
                (Form::Union, Some(pk)) if nra_ok && multi::atoms_hold_every_leaf(&tree, &m.sources) && m.streamed(&tree).iter().all(|&k| plain(k)) => Some((MultiPlan { nra: true, ..m.clone() }, vec![SortKey::Score], vec!["score DESC".to_string()], list1(pk))),
                (Form::Intersect { driving }, None) => driving.iter().copied().filter(|&k| matches!(m.sources[k as usize], Source::Index { .. })).find_map(|k| column_keys(k).map(|(keys, names, pks)| (MultiPlan { key_source: Some(k), ..m.clone() }, keys, names, pks))),
                _ => None,
            };
            if let Some((om, keys, key_names, pks)) = ordered {
                let k = if lateral.is_null() { limit_hint(root, &pks) } else { -1 };
                pushed |= generic && k > 0;
                let (startup, total, rows) = crate::scan::cost::multi_cost(root, rel, &tree, &built.leaf_exprs, &om, &indexes, &costs, true, k);
                add_path_with(rel, Private { keys, key_names, tree: tree.clone(), multi: Some(om), ..base.clone() }, &built, pks, rows, (startup, total), lateral, &children);
            }
            let p = Private { tree, multi: Some(m), ..base.clone() };
            if generic {
                waiting.push((p, rows, (startup, total), children));
            } else if unordered {
                add_path_with(rel, p, &built, std::ptr::null_mut(), rows, (startup, total), lateral, &children);
            }
        }
        if !pushed {
            for (p, rows, cost, children) in waiting {
                add_path_with(rel, p, &built, std::ptr::null_mut(), rows, cost, lateral, &children);
            }
        }
        note("paths");
        if added || single {
            return added;
        }
        // neither form: the matcher with one batch search per source (the exact form for every tree)
        if !ENABLE_MATCHER_SCAN.get() {
            crate::diag::Diag::new("matcher-scan-disabled", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "the matcher scan is turned off, and this query's ==> predicates need several bitbm25 indexes")
                .detail(format!("The ==> predicates on table {} are answered by {}; a query over several indexes that neither intersects nor unites them runs as a matcher scan.", name_of((*rte).relid), names.join(", ")))
                .hint("SET bitbm25.enable_matcher_scan = on, or create one bitbm25 index over every column the query searches: CREATE INDEX ON <table> USING bitbm25 (<col1>, <col2>, ...).")
                .raise();
        }
        // as the one-index matcher: index expressions would run on rows row-level security hides
        if secured(root, rel) && indexes.iter().any(|&i| !(*i).indexprs.is_null() || !(*i).indpred.is_null()) {
            unsupported("a matcher scan over an expression or partial index under row-level security");
        }
        warn(|| format!("the ==> predicates need several bitbm25 indexes ({}): a matcher scan tests every row", names.join(", ")));
        let mut tree = tree.clone();
        tree.implied.clear();
        let all = (*rel).tuples.max(1.0);
        add_path(rel, Private { mode: Mode::Matcher, tree, ..base }, &built, std::ptr::null_mut(), all, (0.0, crate::scan::cost::matcher(rel) * indexes.len() as f64), lateral);
        true
    }
}

/// Whether no plan reading a bitmap source could be chosen over the paths `rel` has, by a lower
/// bound on its cost (ruling 23): the bitmap it reads, at least `c_bitmap_row()` for each row its
/// clause selects (`rel`'s own estimate of the restriction, cached in its RestrictInfo), before its
/// first row; then `rel`'s rows fetched, in heap order or as an ordered plan prices them, whichever
/// is cheaper. Under a LIMIT on this relation alone (the query's only one) a path in the query's
/// order costs what the Limit above it will (the fraction it reads): the bound losing to that is
/// final, whatever sorts above the plan; else the paths are judged as `add_path` would
/// (`add_path_precheck`). Plans reading no bitmap aren't offered beside one index. Unbounded (no
/// skip): an OR of residuals, a residual inside an OR, LATERAL. A lower bound while the plan's
/// candidates (its sources' selectivities multiplied) are no fewer than `rel`'s rows: only
/// extended statistics across two bitmap columns can make them fewer (ledger, ruling 23).
unsafe fn bitmaps_cannot_win(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, built: &crate::scan::pred::Built) -> bool {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        if !(*rel).lateral_relids.is_null() {
            return false;
        }
        let restrictions = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        // the cheapest bitmap any plan reads
        let mut rows = f64::INFINITY;
        for group in crate::scan::multi::bitmap_groups(&built.tree.pred) {
            let [c] = group.as_slice() else { return false };
            let node = built.residual_nodes[*c as usize].0;
            let Some(r) = restrictions.ptrs().find(|&r| (*r).clause.cast::<pg_sys::Node>() == node) else { return false };
            let sel = pg_sys::clause_selectivity(root, r.cast(), 0, pg_sys::JoinType::JOIN_INNER, std::ptr::null_mut());
            rows = rows.min(sel * (*rel).tuples);
        }
        if !rows.is_finite() {
            return false;
        }
        let startup = rows * crate::scan::cost::c_bitmap_row();
        let (rows_out, pages) = ((*rel).rows, (*rel).pages);
        let heap = crate::scan::cost::heap_in_order(rows_out, pages as f64).min(pg_sys::index_pages_fetched(rows_out, pages, pages as f64, root) * pg_sys::random_page_cost);
        let total = startup + heap + rows_out * pg_sys::cpu_tuple_cost;
        if (*root).limit_tuples >= 1.0 && pg_sys::bms_membership((*root).all_baserels) == pg_sys::BMS_Membership::BMS_SINGLETON {
            // a path in the query's order: its Limit's cost (adjust_limit_rows_costs); a plan
            // reading a bitmap can't return a row before it has read it
            let best = PgList::<pg_sys::Path>::from_pg((*rel).pathlist)
                .ptrs()
                .filter(|&p| (*p).param_info.is_null() && pg_sys::pathkeys_contained_in((*root).query_pathkeys, (*p).pathkeys))
                .map(|p| (*p).startup_cost + ((*root).limit_tuples / (*p).rows.max(1.0)).min(1.0) * ((*p).total_cost - (*p).startup_cost))
                .fold(f64::INFINITY, f64::min);
            if startup > best * 1.01 {
                return true; // (STD_FUZZ_FACTOR)
            }
        }
        let score = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).at(0).filter(|&pk| score_desc(pk, rel)).map(list1);
        let accepted = |pathkeys: *mut pg_sys::List| {
            #[cfg(feature = "pg18")]
            return pg_sys::add_path_precheck(rel, 0, startup, total, pathkeys, std::ptr::null_mut());
            #[cfg(feature = "pg17")]
            return pg_sys::add_path_precheck(rel, startup, total, pathkeys, std::ptr::null_mut());
        };
        !accepted(std::ptr::null_mut()) && score.is_none_or(|pk| !accepted(pk))
    }
}

/// The `bitbm25.match_bound` join clauses of `rel` bound to `index`, grouped by the outer
/// relations each references (united with `rel`'s lateral references).
/// The indexes `rel`'s `bitbm25.match_bound` join clauses are bound to.
unsafe fn join_bound_indexes(rel: *mut pg_sys::RelOptInfo) -> Vec<pg_sys::Oid> {
    // (no join clauses, nothing to look up: the oid lookups cost every plan, Task 22's gate)
    // SAFETY: the planner's relation.
    if unsafe { (*rel).joininfo.is_null() } {
        return Vec::new();
    }
    let Some(mb) = crate::scan::shape::match_bound_oids() else { return Vec::new() };
    let mut out = Vec::new();
    // SAFETY: the planner's join clauses of this relation.
    unsafe {
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).ptrs() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if tag(c) != pg_sys::NodeTag::T_FuncExpr || !mb.contains(&(*c.cast::<pg_sys::FuncExpr>()).funcid) {
                continue;
            }
            match PgList::<pg_sys::Node>::from_pg((*c.cast::<pg_sys::FuncExpr>()).args).at(2) {
                Some(ix) if tag(ix) == pg_sys::NodeTag::T_Const => out.push(pg_sys::Oid::from((*ix.cast::<pg_sys::Const>()).constvalue.value() as u32)),
                // an index not known at planning: no path holds the leaf
                _ => out.push(pg_sys::InvalidOid),
            }
        }
    }
    out
}

unsafe fn join_outers(rel: *mut pg_sys::RelOptInfo, index: pg_sys::Oid) -> Vec<*mut pg_sys::Bitmapset> {
    // SAFETY: the planner's relation.
    if unsafe { (*rel).joininfo.is_null() } {
        return Vec::new();
    }
    let Some(mb) = crate::scan::shape::match_bound_oids() else { return Vec::new() };
    let mut out: Vec<*mut pg_sys::Bitmapset> = Vec::new();
    // SAFETY: the planner's join clauses of this relation.
    unsafe {
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).ptrs() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if tag(c) != pg_sys::NodeTag::T_FuncExpr || !mb.contains(&(*c.cast::<pg_sys::FuncExpr>()).funcid) {
                continue;
            }
            let ix = PgList::<pg_sys::Node>::from_pg((*c.cast::<pg_sys::FuncExpr>()).args).at(2).unwrap();
            if tag(ix) != pg_sys::NodeTag::T_Const || pg_sys::Oid::from((*ix.cast::<pg_sys::Const>()).constvalue.value() as u32) != index {
                continue;
            }
            let outer = pg_sys::bms_union(pg_sys::bms_difference((*r).clause_relids, (*rel).relids), (*rel).lateral_relids);
            if !outer.is_null() && !out.iter().any(|&o| pg_sys::bms_equal(o, outer)) {
                out.push(outer);
            }
        }
    }
    out
}

/// Parameterized paths (Task 15): per set of outer relations the relation's `match_bound` join
/// clauses on `index` reference, a scan whose tree also holds those clauses as leaves, their
/// query text the outer row's (a nestloop parameter, re-evaluated on each rescan), so the join's
/// inner side is searched and scored per outer row.
unsafe fn param_paths(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &crate::descriptor::Descriptor, op: MatchOps, base: &Private) {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        for outer in join_outers(rel, (*index).indexoid) {
            let ppi = pg_sys::get_baserel_parampathinfo(root, rel, outer);
            let extra: Vec<*mut pg_sys::RestrictInfo> = PgList::<pg_sys::RestrictInfo>::from_pg((*ppi).ppi_clauses).ptrs().collect();
            let built = crate::scan::pred::build(root, rel, index, desc, op, &extra);
            if built.tree.admits_every_row_given(desc.base.indexes_every_row) {
                continue;
            }
            let est = crate::scan::cost::estimate(root, rel, index, tree_restrictions(rel, &built.tree), &crate::scan::pred::key_filters(root, &built.tree, &built.exprs, desc));
            let private = Private { scan_key: next_key(), tree: built.tree.clone(), ..base.clone() };
            add_path(rel, private.clone(), &built, std::ptr::null_mut(), (*rel).rows, crate::scan::cost::row_scan(&est, false, -1, false), ppi);
            if let Some((keys, names, pathkeys)) = supported_pathkeys(root, rel, index, desc) {
                let p = Private { keys, key_names: names, k: -1, ..private };
                let cost = crate::scan::cost::row_scan(&est, true, -1, p.eightfold());
                add_path(rel, p, &built, pathkeys, (*rel).rows, cost, ppi);
            }
        }
    }
}

/// A relation with no `==>` of its own but `match_bound` join clauses on one of its bitbm25
/// indexes: parameterized scans beside Postgres's paths (the lowest-oid live index the calls
/// name).
unsafe fn join_only_paths(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry, op: MatchOps) {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        if (*rte).inh || !(*rte).tablesample.is_null() || (*rel).joininfo.is_null() {
            return;
        }
        let am = crate::am::bitbm25_am();
        let mut live: Vec<*mut pg_sys::IndexOptInfo> = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist)
            .ptrs()
            .filter(|&i| (*i).relam == am && ((*i).indpred.is_null() || (*i).predOK) && !crate::options::is_retired(&PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE)))
            .filter(|&i| !join_outers(rel, (*i).indexoid).is_empty())
            .collect();
        live.sort_by_key(|&i| (*i).indexoid.to_u32());
        let Some(&index) = live.first() else { return };
        check_built_with((*index).indexoid);
        let r = PgRelation::with_lock((*index).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
        let desc = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
        let built = crate::scan::pred::build(root, rel, index, &desc, op, &[]);
        let scores = bind_scores(root, rel, &built.tree, &desc);
        // as in set_rel_pathlist (review I1): no score that drops a join-bound leaf on another index
        let scores = if join_bound_indexes(rel).iter().all(|&o| o == (*index).indexoid) { scores } else { Default::default() };
        let base = Private::row_scan(index, built.tree, scores, parent_oid(root, rel));
        param_paths(root, rel, index, &desc, op, &base);
    }
}

/// Filter-only paths: a table with no `==>` whose restrictions push filters into a covering
/// bitbm25 index gets bitbm25 scans beside its other paths, competing on cost.
unsafe fn filter_only_paths(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry, op: MatchOps) {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        if (*rte).inh || (*rel).baserestrictinfo.is_null() || !(*rte).tablesample.is_null() || !(*rel).lateral_relids.is_null() {
            return;
        }
        let am = crate::am::bitbm25_am();
        for i in PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).ptrs() {
            if (*i).relam != am || !((*i).indpred.is_null() || (*i).predOK) {
                continue;
            }
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            if crate::options::is_retired(&r) {
                continue;
            }
            let meta = crate::page::meta::read_meta(&r);
            let desc = crate::descriptor::read_descriptor(&r, &meta);
            if desc.base.columns.is_empty() && desc.paths.is_empty() {
                continue;
            }
            let built = crate::scan::pred::build(root, rel, i, &desc, op, &[]);
            if count_filters(&built.tree.pred) == 0 || !built.tree.pred.candidate(&Default::default(), &Default::default()).narrows() {
                continue;
            }
            // values held as another type than the column's: no error, as the table's other paths answer
            if !as_built(&r, &meta).columns {
                continue;
            }
            (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, (*i).indexoid);
            let est = crate::scan::cost::estimate(root, rel, i, tree_restrictions(rel, &built.tree), &crate::scan::pred::key_filters(root, &built.tree, &built.exprs, &desc));
            // (no score binding: with no ==> a score would be 0 or an error depending on the plan)
            let base = Private::row_scan(i, built.tree.clone(), Default::default(), parent_oid(root, rel));
            add_path(rel, base.clone(), &built, std::ptr::null_mut(), (*rel).rows, crate::scan::cost::row_scan(&est, false, -1, false), std::ptr::null_mut());
            if let Some((keys, names, pathkeys)) = supported_pathkeys(root, rel, i, &desc) {
                let mut p = Private { keys, key_names: names, k: limit_hint(root, &pathkeys), ..base };
                p.first = crate::scan::cost::first_refill(&est, p.k);
                let cost = crate::scan::cost::row_scan(&est, true, p.k, p.eightfold());
                add_path(rel, p, &built, pathkeys, (*rel).rows, cost, std::ptr::null_mut());
            }
            return;
        }
    }
}

/// The restrictions the tree holds (not wholly residual), for the estimate; the tree's top-level
/// And lists them in `baserestrictinfo`'s order.
pub(crate) unsafe fn tree_restrictions(rel: *mut pg_sys::RelOptInfo, tree: &Tree) -> *mut pg_sys::List {
    // SAFETY: the planner's restrictions for this relation.
    unsafe {
        let PlanPred::And(top) = &tree.pred else { return (*rel).baserestrictinfo };
        let all = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        let mut kept = PgList::<pg_sys::RestrictInfo>::new();
        for (r, p) in all.ptrs().zip(top) {
            if !matches!(p, PlanPred::Residual { .. }) {
                kept.push(r);
            }
        }
        kept.into_pg()
    }
}

/// Adds one of our paths: `private`, then the tree's expressions, then its leaves' `==>`
/// expressions (for the qual rewrite) in `custom_private`.
unsafe fn add_path(rel: *mut pg_sys::RelOptInfo, private: Private, built: &crate::scan::pred::Built, pathkeys: *mut pg_sys::List, rows: f64, cost: (f64, f64), param: *mut pg_sys::ParamPathInfo) {
    // SAFETY: as add_path_with's.
    unsafe { add_path_with(rel, private, built, pathkeys, rows, cost, param, &[]) }
}

/// `add_path` with child paths (a multi-source plan's bitmap sources) in `custom_paths`.
#[allow(clippy::too_many_arguments)]
unsafe fn add_path_with(rel: *mut pg_sys::RelOptInfo, private: Private, built: &crate::scan::pred::Built, pathkeys: *mut pg_sys::List, rows: f64, cost: (f64, f64), param: *mut pg_sys::ParamPathInfo, children: &[*mut pg_sys::Path]) {
    // SAFETY: a path made for `rel`, as Postgres's add_path takes it.
    unsafe { pg_sys::add_path(rel, make_path(rel, private, built, pathkeys, rows, cost, param, children).cast()) }
}

/// A CustomPath of `rel` (not parallel-safe: palloc0's, so a serial scan never runs under a
/// Gather, where its scores would be read in the leader).
#[allow(clippy::too_many_arguments)]
unsafe fn make_path(rel: *mut pg_sys::RelOptInfo, private: Private, built: &crate::scan::pred::Built, pathkeys: *mut pg_sys::List, rows: f64, (startup, total): (f64, f64), param: *mut pg_sys::ParamPathInfo, children: &[*mut pg_sys::Path]) -> *mut pg_sys::CustomPath {
    // SAFETY: a CustomPath made as makeNode makes it.
    unsafe {
        let p = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomPath>()).cast::<pg_sys::CustomPath>();
        (*p).path.type_ = pg_sys::NodeTag::T_CustomPath;
        (*p).path.pathtype = pg_sys::NodeTag::T_CustomScan;
        (*p).path.parent = rel;
        (*p).path.pathtarget = (*rel).reltarget;
        (*p).path.rows = rows;
        (*p).path.startup_cost = startup;
        (*p).path.total_cost = total;
        (*p).path.pathkeys = pathkeys;
        (*p).path.param_info = param;
        if !param.is_null() {
            (*p).path.rows = (*param).ppi_rows.min(rows).max(1.0);
        }
        let mut l = PgList::<pg_sys::Node>::from_pg(private.to_list());
        let mut exprs = PgList::<pg_sys::Node>::new();
        built.exprs.iter().for_each(|&e| exprs.push(e));
        l.push(exprs.into_pg().cast());
        let mut leaves = PgList::<pg_sys::Node>::new();
        built.leaf_exprs.iter().for_each(|&e| leaves.push(e));
        l.push(leaves.into_pg().cast());
        let several = private.mode == Mode::Multi || !private.sources.is_empty();
        #[cfg(any(test, feature = "pg_test"))]
        LAST_PATHS.with(|l| l.borrow_mut().push(path_text(&private, !pathkeys.is_null())));
        #[cfg(any(test, feature = "pg_test"))]
        LAST_PATH_COSTS.with(|l| l.borrow_mut().push((path_text(&private, !pathkeys.is_null()), startup, total)));
        (*p).custom_private = l.into_pg();
        let mut c = PgList::<pg_sys::Path>::new();
        children.iter().for_each(|&x| c.push(x));
        (*p).custom_paths = c.into_pg();
        (*p).methods = if several { &raw const MULTI_PATH_METHODS } else { &raw const PATH_METHODS };
        p
    }
}

/// Whether a bitbm25 scan of `rel` could plan a worker: Postgres considers the relation for
/// parallel query and `worker_cap()` allows one. False at the registered default
/// (`bitbm25.max_parallel_workers = 0`), where the partial paths' preparation is skipped.
unsafe fn workers_possible(rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: the planner's relation.
    unsafe { (*rel).consider_parallel && crate::scale::worker_cap() > 0 }
}

/// The index's expressions and predicate are parallel safe, as `plan_create_index_workers` asks
/// before a parallel build: `is_parallel_safe` under a planner state of its own, since the
/// query's (whose `maxParallelHazard` never saw them) would pass them unread.
unsafe fn index_parallel_safe(index: *mut pg_sys::IndexOptInfo) -> bool {
    // SAFETY: zeroed planner nodes in the planner's memory, as plan_create_index_workers makes
    // them; the index's planner copy of its expressions and predicate.
    unsafe {
        let glob = pg_sys::palloc0(std::mem::size_of::<pg_sys::PlannerGlobal>()).cast::<pg_sys::PlannerGlobal>();
        (*glob).type_ = pg_sys::NodeTag::T_PlannerGlobal;
        let root = pg_sys::palloc0(std::mem::size_of::<pg_sys::PlannerInfo>()).cast::<pg_sys::PlannerInfo>();
        (*root).type_ = pg_sys::NodeTag::T_PlannerInfo;
        (*root).glob = glob;
        pg_sys::is_parallel_safe(root, (*index).indexprs.cast()) && pg_sys::is_parallel_safe(root, (*index).indpred.cast())
    }
}

/// Whether `rel` may have partial paths (spec §3 "Paths", R6, R14): Postgres considers it for
/// parallel query, bitbm25 scans may have workers, the scan is expected to read at least
/// `bitbm25.parallel_min_matches` matches (`matches`), no `max_score` is bound to it (a
/// whole-relation computation each participant would repeat), and its bound calls, if any, are
/// evaluated in the participants' scans: the relation is the query's only one and no upper node
/// flattens them (`bound_call_flattened`). A partition or inheritance child carrying scores gets
/// none (spec §4: Parallel Append over children carrying the score column is left for later).
unsafe fn may_be_partial(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, base: &Private, matches: f64) -> bool {
    // SAFETY: the planner's structures.
    unsafe {
        workers_possible(rel)
            && matches >= crate::scale::PARALLEL_MIN_MATCHES.get() as f64
            && !base.scores.max
            && (base.scores.is_empty()
                || ((*rel).reloptkind == pg_sys::RelOptKind::RELOPT_BASEREL
                    && pg_sys::bms_membership((*root).all_baserels) == pg_sys::BMS_Membership::BMS_SINGLETON
                    && !bound_call_flattened(root, rel, &base.scores.keys)))
    }
}

/// The partial paths of a single-index row scan (spec §3 "Paths"): the unordered scan, and the
/// ordered one when the query's order is the scan's, each with `min(segments − 1,
/// worker_cap())` workers, every participant claiming parts. Never parameterized (the caller
/// offers none beside a parameterized plan). The relation's bound calls go into its target first
/// (R6), so the participants' scans evaluate them and Gather carries their values.
unsafe fn add_partial_paths(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, base: &Private, built: &crate::scan::pred::Built, est: &crate::scan::cost::Estimate, ordered: Option<(Vec<SortKey>, Vec<String>, *mut pg_sys::List)>, unordered: bool) {
    // SAFETY: the planner's structures.
    unsafe {
        let workers = (est.segments as i32 - 1).min(crate::scale::worker_cap());
        if workers < 1 || !may_be_partial(root, rel, base, est.matches) {
            return;
        }
        bind_into_target(root, rel, &base.scores.keys);
        if unordered {
            let (startup, total, rows) = crate::scan::cost::partial_row_scan(est, false, -1, false, workers);
            add_partial(rel, base.clone(), built, std::ptr::null_mut(), rows, (startup, total), workers);
        }
        if let Some((keys, names, pathkeys)) = ordered {
            let mut p = Private { keys, key_names: names, k: limit_hint(root, &pathkeys), ..base.clone() };
            p.first = crate::scan::cost::first_refill(est, p.k);
            let (startup, total, rows) = crate::scan::cost::partial_row_scan(est, true, p.k, p.eightfold(), workers);
            add_partial(rel, p, built, pathkeys, rows, (startup, total), workers);
        }
    }
}

/// A matcher scan's partial path (spec §3 "Matcher scans in parallel"): Postgres's parallel heap
/// scan divides the heap's blocks, with `compute_parallel_worker`'s workers over its pages,
/// capped by `worker_cap()`.
unsafe fn add_partial_matcher(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, matcher: Private, built: &crate::scan::pred::Built) {
    // SAFETY: the planner's structures.
    unsafe {
        if !may_be_partial(root, rel, &matcher, (*rel).tuples) {
            return;
        }
        let workers = pg_sys::compute_parallel_worker(rel, (*rel).pages as f64, -1.0, pg_sys::max_parallel_workers_per_gather).min(crate::scale::worker_cap());
        if workers < 1 {
            return;
        }
        bind_into_target(root, rel, &matcher.scores.keys);
        let (startup, total, rows) = crate::scan::cost::partial_matcher(rel, workers);
        add_partial(rel, matcher, built, std::ptr::null_mut(), rows, (startup, total), workers);
    }
}

/// Adds a parallel-aware, parallel-safe path with `workers` workers to `rel`'s partial paths.
#[allow(clippy::too_many_arguments)]
unsafe fn add_partial(rel: *mut pg_sys::RelOptInfo, private: Private, built: &crate::scan::pred::Built, pathkeys: *mut pg_sys::List, rows: f64, cost: (f64, f64), workers: i32) {
    // SAFETY: a path made for `rel`, as Postgres's add_partial_path takes it.
    unsafe {
        let p = make_path(rel, private, built, pathkeys, rows, cost, std::ptr::null_mut(), &[]);
        #[cfg(any(test, feature = "pg_test"))]
        LAST_PATH_COSTS.with(|l| l.borrow_mut().last_mut().unwrap().0.push_str(" partial"));
        (*p).path.parallel_aware = true;
        (*p).path.parallel_safe = true;
        (*p).path.parallel_workers = workers;
        pg_sys::add_partial_path(rel, p.cast());
    }
}

/// `rel`'s bound scoring calls in `nodes` whose key is one of `keys`: what a scan answers from its
/// own row (`score_bound`, `score_variant_bound`, `explain_score_bound`, `max_score_bound`).
unsafe fn bound_calls(nodes: &[*mut pg_sys::Node], rel: *mut pg_sys::RelOptInfo, keys: &[i64]) -> Vec<*mut pg_sys::FuncExpr> {
    let fns = [super::score_bound_function(), super::score_variant_bound_function(), super::explain_score_bound_function(), super::max_score_bound_function()];
    // SAFETY: planner nodes; a bound call's second argument is its key, a constant.
    unsafe {
        ctid_calls(nodes, rel, false)
            .into_iter()
            .filter(|&f| {
                let k = PgList::<pg_sys::Node>::from_pg((*f).args).at(1);
                fns.contains(&Some((*f).funcid))
                    && k.is_some_and(|k| tag(k) == pg_sys::NodeTag::T_Const && !(*k.cast::<pg_sys::Const>()).constisnull && keys.contains(&((*k.cast::<pg_sys::Const>()).constvalue.value() as i64)))
            })
            .collect()
    }
}

/// R6: whether a bound call of `keys` would be evaluated above a Gather, in the leader, whose own
/// scan never returned the row: the query has aggregates, GROUP BY, grouping sets, HAVING or
/// window functions (`make_group_input_target` and `make_window_input_target` flatten every
/// column they don't group, partition or order by into its Vars), or a target entry holding one
/// is volatile, set-returning or costs more than 10 × cpu_operator_cost (`make_sort_input_target`
/// postpones it above the sort).
unsafe fn bound_call_flattened(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, keys: &[i64]) -> bool {
    // SAFETY: the planner's query and target list.
    unsafe {
        let parse = (*root).parse;
        if (*parse).hasAggs || (*parse).hasWindowFuncs || !(*parse).groupClause.is_null() || !(*parse).groupingSets.is_null() || !(*parse).havingQual.is_null() {
            return true;
        }
        PgList::<pg_sys::TargetEntry>::from_pg((*root).processed_tlist).ptrs().any(|te| {
            let e = (*te).expr.cast::<pg_sys::Node>();
            if bound_calls(&[e], rel, keys).is_empty() {
                return false;
            }
            let mut cost = pg_sys::QualCost::default();
            pg_sys::cost_qual_eval_node(&mut cost, e, root);
            pg_sys::contain_volatile_functions(e) || pg_sys::expression_returns_set(e) || cost.per_tuple > 10.0 * pg_sys::cpu_operator_cost
        })
    }
}

/// R6: each of the query's bound calls of `keys` becomes a column of `rel`'s target, evaluated
/// by the scan's projection in whichever process runs the scan; above it, setrefs makes it a Var
/// of the scan's (and the Gather's) output.
unsafe fn bind_into_target(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, keys: &[i64]) {
    if keys.is_empty() {
        return;
    }
    // SAFETY: the planner's target list and the relation's target, extended as Postgres does.
    unsafe {
        let tlist: Vec<*mut pg_sys::Node> = PgList::<pg_sys::TargetEntry>::from_pg((*root).processed_tlist).ptrs().map(|te| (*te).expr.cast()).collect();
        for call in bound_calls(&tlist, rel, keys) {
            let target = (*rel).reltarget;
            if !PgList::<pg_sys::Node>::from_pg((*target).exprs).ptrs().any(|e| pg_sys::equal(e.cast(), call.cast())) {
                pg_sys::add_column_to_pathtarget(target, call.cast(), 0);
            }
        }
    }
}

/// The residuals' texts and why each stays a heap qual.
fn residual_reasons(t: &Tree) -> Vec<(String, crate::scan::pred::Rule)> {
    fn walk(p: &PlanPred, t: &Tree, out: &mut Vec<(String, crate::scan::pred::Rule)>) {
        match p {
            PlanPred::Residual { clause, rule } => out.push((t.residuals[*clause as usize].clone(), *rule)),
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().for_each(|c| walk(c, t, out)),
            PlanPred::Not(c) => walk(c, t, out),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&t.pred, t, &mut out);
    out
}

/// `text` without the parentheses around all of it, if it has them (a deparsed clause's).
fn unwrap_parens(text: &str) -> String {
    let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else { return text.to_string() };
    let mut depth = 0i32;
    for ch in inner.chars() {
        depth += match ch {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        if depth < 0 {
            return text.to_string(); // "(a) OR (b)": the outer ones aren't a pair
        }
    }
    inner.to_string()
}

/// Whether pathkey `pk` sorts descending.
unsafe fn descending(pk: *mut pg_sys::PathKey) -> bool {
    // SAFETY: a planner PathKey.
    unsafe {
        #[cfg(feature = "pg17")]
        return (*pk).pk_strategy == pg_sys::BTGreaterStrategyNumber as i32;
        #[cfg(not(feature = "pg17"))]
        return (*pk).pk_cmptype == pg_sys::CompareType::COMPARE_GT;
    }
}

/// The members of `ec` that `rel`'s paths may sort by: `ec_members`, and on Postgres 18 also the
/// class's child members of `rel` (18 keeps a partition's apart from `ec_members`, in
/// `ec_childmembers`; 17 lists them in `ec_members`).
unsafe fn members_of(ec: *mut pg_sys::EquivalenceClass, rel: *mut pg_sys::RelOptInfo) -> impl Iterator<Item = *mut pg_sys::EquivalenceMember> {
    // SAFETY: a planner equivalence class; 18's child lists are indexed by relid below their size.
    unsafe {
        #[cfg(feature = "pg18")]
        let children = if !(*ec).ec_childmembers.is_null() && ((*rel).relid as i32) < (*ec).ec_childmembers_size { *(*ec).ec_childmembers.add((*rel).relid as usize) } else { std::ptr::null_mut() };
        #[cfg(not(feature = "pg18"))]
        let children = {
            let _ = rel;
            std::ptr::null_mut()
        };
        list_cells::<pg_sys::EquivalenceMember>((*ec).ec_members).chain(list_cells(children))
    }
}

/// The pointers a planner List holds, read in place (a PgList's iterator borrows its PgList, so
/// it can't be returned; collecting one costs an allocation per call on every plan).
unsafe fn list_cells<T>(l: *mut pg_sys::List) -> impl Iterator<Item = *mut T> {
    // SAFETY: a List's `elements` holds `length` cells; NIL is an empty list.
    let (cells, n) = unsafe { if l.is_null() { (std::ptr::null_mut(), 0) } else { ((*l).elements, (*l).length as usize) } };
    // SAFETY: as above, the planner's list outliving the walk.
    (0..n).map(move |i| unsafe { (*cells.add(i)).ptr_value.cast::<T>() })
}

/// Pushes every member's expression of every equivalence class onto `v`: `ec_members`, and on
/// Postgres 18 every class's child members too.
unsafe fn push_ec_exprs(root: *mut pg_sys::PlannerInfo, v: &mut Vec<*mut pg_sys::Node>) {
    // SAFETY: the planner's equivalence classes; 18's child lists hold `ec_childmembers_size`.
    unsafe {
        for ec in PgList::<pg_sys::EquivalenceClass>::from_pg((*root).eq_classes).ptrs() {
            for m in PgList::<pg_sys::EquivalenceMember>::from_pg((*ec).ec_members).ptrs() {
                v.push((*m).em_expr.cast());
            }
            #[cfg(feature = "pg18")]
            if !(*ec).ec_childmembers.is_null() {
                for i in 0..(*ec).ec_childmembers_size.max(0) as usize {
                    for m in PgList::<pg_sys::EquivalenceMember>::from_pg(*(*ec).ec_childmembers.add(i)).ptrs() {
                        v.push((*m).em_expr.cast());
                    }
                }
            }
        }
    }
}

/// Whether `e` is `bitbm25.score(<rel>.ctid)` or its bound form (over partitions too).
pub(crate) unsafe fn is_score_of(e: *mut pg_sys::Node, rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: planner nodes.
    unsafe {
        if e.is_null() || tag(e) != pg_sys::NodeTag::T_FuncExpr {
            return false;
        }
        let f = (*e.cast::<pg_sys::FuncExpr>()).funcid;
        if Some(f) != super::score_function() && Some(f) != super::score_bound_function() && Some(f) != super::score_bound_part_function() {
            return false;
        }
        let args = PgList::<pg_sys::Node>::from_pg((*e.cast::<pg_sys::FuncExpr>()).args);
        args.at(0).is_some_and(|a| {
            tag(a) == pg_sys::NodeTag::T_Var
                && (*a.cast::<pg_sys::Var>()).varno as u32 == (*rel).relid
                && (*a.cast::<pg_sys::Var>()).varlevelsup == 0
                && (*a.cast::<pg_sys::Var>()).varattno == pg_sys::SelfItemPointerAttributeNumber as i16
        })
    }
}

/// The scoring function the query's `ORDER BY` reads on this relation's rows, if any.
unsafe fn orders_by_score(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> Option<&'static str> {
    // SAFETY: the planner's pathkeys and their equivalence classes.
    unsafe {
        PgList::<pg_sys::PathKey>::from_pg((*root).sort_pathkeys).ptrs().find_map(|pk| {
            members_of((*pk).pk_eclass, rel).into_iter().find_map(|m| {
                let e = (*m).em_expr.cast::<pg_sys::Node>();
                // (a column, the usual sort key, holds no call)
                if e.is_null() || tag(e) == pg_sys::NodeTag::T_Var { None } else { scoring_read(&[e], rel, false) }
            })
        })
    }
}

/// The planning refusal's test only (`is_score_of` is the order a scan can take): the scoring
/// function on `rel`'s ctid anywhere in `nodes` — `score` with or without options, `max_score`,
/// `explain_score` — also inside another call on the ctid.
unsafe fn scoring_read(nodes: &[*mut pg_sys::Node], rel: *mut pg_sys::RelOptInfo, inside: bool) -> Option<&'static str> {
    // SAFETY: planner nodes.
    let calls = unsafe { ctid_calls(nodes, rel, inside) };
    if calls.is_empty() {
        return None; // (no oid lookups for a sort key with no call on the ctid)
    }
    let named = [
        (super::score_function(), "bitbm25.score"),
        (super::score_options_function(), "bitbm25.score"),
        (super::max_score_function(), "bitbm25.max_score"),
        (super::explain_score_function(), "bitbm25.explain_score"),
    ];
    // SAFETY: planner nodes; ctid_calls returns FuncExprs.
    unsafe { calls.into_iter().find_map(|f| named.iter().find(|(o, _)| *o == Some((*f).funcid)).map(|(_, n)| *n).or_else(|| scoring_read(&[f.cast()], rel, true))) }
}

/// Whether `pk` is this relation's score, descending.
unsafe fn score_desc(pk: *mut pg_sys::PathKey, rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: a planner PathKey and its equivalence class.
    unsafe { descending(pk) && members_of((*pk).pk_eclass, rel).into_iter().any(|m| is_score_of((*m).em_expr.cast(), rel)) }
}

fn list1(pk: *mut pg_sys::PathKey) -> *mut pg_sys::List {
    let mut l = PgList::<pg_sys::PathKey>::new();
    l.push(pk);
    l.into_pg()
}

/// The prefix of the query's sort keys this scan supplies (at most 3): score descending, or a
/// covered scalar column in its default btree order and NULL placement (keyword only under the
/// C or POSIX collation). None when it supplies no key.
unsafe fn supported_pathkeys(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &crate::descriptor::Descriptor) -> Option<(Vec<SortKey>, Vec<String>, *mut pg_sys::List)> {
    // SAFETY: the planner's query pathkeys and their equivalence classes.
    unsafe {
        let (mut keys, mut names, mut pks) = (Vec::new(), Vec::new(), PgList::<pg_sys::PathKey>::new());
        for pk in PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).ptrs().take(3) {
            let ec = (*pk).pk_eclass;
            let mut found = None;
            for m in members_of(ec, rel) {
                let e = (*m).em_expr.cast::<pg_sys::Node>();
                if is_score_of(e, rel) {
                    if descending(pk) {
                        found = Some((SortKey::Score, "score DESC".to_string()));
                    }
                    break;
                }
                let mut e = e;
                while tag(e) == pg_sys::NodeTag::T_RelabelType {
                    e = (*e.cast::<pg_sys::RelabelType>()).arg.cast();
                }
                let Some(c) = (0..(*index).nkeycolumns).find(|&c| pg_sys::match_index_to_operand(e, c, index)) else { continue };
                let Some(j) = desc.base.columns.iter().position(|d| d.column == c as i16 + 1) else { continue };
                let d = &desc.base.columns[j];
                if d.multi {
                    continue;
                }
                let ty = if d.kind == bitbm25::ColumnKind::Keyword { pg_sys::TEXTOID } else { d.pg_type };
                let class = pg_sys::GetDefaultOpClass(ty, pg_sys::BTREE_AM_OID);
                if class == pg_sys::InvalidOid || pg_sys::get_opclass_family(class) != (*pk).pk_opfamily {
                    continue;
                }
                if d.kind == bitbm25::ColumnKind::Keyword && !((*ec).ec_collation == pg_sys::C_COLLATION_OID || (*ec).ec_collation == pg_sys::Oid::from(951)) {
                    continue;
                }
                let name = pg_sys::get_attname((*index).indexoid, c as i16 + 1, true);
                let name = if name.is_null() { format!("column {}", c + 1) } else { CStr::from_ptr(name).to_string_lossy().into_owned() };
                let (desc_order, nulls_first) = (descending(pk), (*pk).pk_nulls_first);
                found = Some((SortKey::Column { col: j as u16, desc: desc_order, nulls_first }, format!("{name}{}", if desc_order { " DESC" } else { "" })));
                break;
            }
            let Some((key, name)) = found else { break };
            keys.push(key);
            names.push(name);
            pks.push(pk);
        }
        (!keys.is_empty()).then(|| (keys, names, pks.into_pg()))
    }
}

/// Decision 25 (option C, `bitbm25.enable_generic_order_pushdown`): whether the scan's ordered path
/// (`ordered`, from `supported_pathkeys`) is a top k a generic plan's parameter prices: it gives
/// the query's whole order under a constant LIMIT + OFFSET it may stop by (`limit_hint`: no WITH
/// TIES or row locks, no GROUP BY, DISTINCT, aggregate, window or set-returning function between
/// them, the relation the query's only one; I-1), and the estimate is a parameter's
/// (`generic_drives`, M-3). Without a known k the ordered scan reads every match in refills, and
/// the unordered one stays.
unsafe fn generic_order_given(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, op: MatchOps, ordered: Option<&(Vec<SortKey>, Vec<String>, *mut pg_sys::List)>) -> bool {
    // SAFETY: the planner's structures for the query and the relation.
    unsafe { ordered.is_some_and(|(_, _, pathkeys)| limit_hint(root, pathkeys) > 0) && generic_drives(root, rel, op) }
}

/// Whether a generic plan's parameter drives `rel`'s estimate (decision 25, M-3): of `rel`'s
/// restrictions holding a `==>` outside any NOT, the most selective by Postgres's selectivity
/// (each RestrictInfo's, cached when the relation's rows were estimated) holds a `==>` whose query
/// reads an external parameter anywhere (`$1`, `lower($1)`, `$1 || ''`, a cast, `==> ANY ($1)`):
/// a generic plan's, priced at the default selectivity. A rarer literal `==>` bounds the matches
/// by its own estimate, and a negated `==>` only removes rows. A tie goes to the parameter.
pub(crate) unsafe fn generic_drives(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, op: MatchOps) -> bool {
    // (whether `n` holds a `==>` outside NOT, and whether one of those reads a parameter)
    unsafe fn walk(n: *mut pg_sys::Node, op: MatchOps, found: &mut (bool, bool)) {
        // SAFETY: planner expression nodes, read by their tags.
        unsafe {
            if n.is_null() {
                return;
            }
            let query = match (*n).type_ {
                pg_sys::NodeTag::T_OpExpr if op.has((*n.cast::<pg_sys::OpExpr>()).opno) => PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::OpExpr>()).args).at(1),
                pg_sys::NodeTag::T_ScalarArrayOpExpr if op.has((*n.cast::<pg_sys::ScalarArrayOpExpr>()).opno) => PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::ScalarArrayOpExpr>()).args).at(1),
                pg_sys::NodeTag::T_BoolExpr if (*n.cast::<pg_sys::BoolExpr>()).boolop != pg_sys::BoolExprType::NOT_EXPR => {
                    PgList::<pg_sys::Node>::from_pg((*n.cast::<pg_sys::BoolExpr>()).args).ptrs().for_each(|a| walk(a, op, found));
                    return;
                }
                _ => return,
            };
            found.0 = true;
            found.1 |= query.is_some_and(|q| reads_param(q));
        }
    }
    // SAFETY: the relation's restrictions, as the planner leaves them.
    unsafe {
        let mut best: Option<(f64, bool)> = None;
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).ptrs() {
            let mut found = (false, false);
            walk((*r).clause.cast(), op, &mut found);
            if !found.0 {
                continue;
            }
            let sel = pg_sys::clause_selectivity(root, r.cast(), 0, pg_sys::JoinType::JOIN_INNER, std::ptr::null_mut());
            if best.is_none_or(|(s, p)| sel < s || (sel == s && found.1 && !p)) {
                best = Some((sel, found.1));
            }
        }
        best.is_some_and(|(_, p)| p)
    }
}

/// Whether the expression `n` reads an external parameter (`$n`) anywhere.
unsafe fn reads_param(n: *mut pg_sys::Node) -> bool {
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(n: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol over planner expression nodes.
        unsafe {
            if n.is_null() {
                return false;
            }
            if (*n).type_ == pg_sys::NodeTag::T_Param && (*n.cast::<pg_sys::Param>()).paramkind == pg_sys::ParamKind::PARAM_EXTERN {
                return true;
            }
            pg_sys::expression_tree_walker_impl(n, Some(walk), cx)
        }
    }
    // SAFETY: as above.
    unsafe { walk(n, std::ptr::null_mut()) }
}

/// LIMIT + OFFSET when the scan may stop by them (spec "Two cursor modes"): a constant limit with
/// no WITH TIES, this relation alone in the query, no row locks, and the scan supplying the whole
/// query order. Otherwise -1.
unsafe fn limit_hint(root: *mut pg_sys::PlannerInfo, pathkeys: &*mut pg_sys::List) -> i64 {
    // SAFETY: the planner's query state.
    unsafe {
        let parse = (*root).parse;
        let full = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).len();
        let ours = PgList::<pg_sys::PathKey>::from_pg(*pathkeys).len();
        let ok = (*root).limit_tuples > 0.0
            && (*parse).limitOption != pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES
            && pg_sys::bms_membership((*root).all_baserels) == pg_sys::BMS_Membership::BMS_SINGLETON
            && (*parse).rowMarks.is_null()
            && full > 0
            && ours == full;
        if ok { (*root).limit_tuples.min(i64::MAX as f64) as i64 } else { -1 }
    }
}

/// LIMIT + OFFSET for an ordered scan below inner joins on foreign keys (A7, spec §7), with
/// `bitbm25.enable_join_limit_hint`: every `limit_hint` condition but the single relation holds,
/// no outer, semi or anti join, and every other base relation is a plain table joined to `rel` by
/// a validated, non-deferrable (enforced) foreign key from NOT NULL columns of `rel` to its key,
/// fully matched by the join's quals (each column pair an equivalence class of the two alone), with
/// no other join clause, no restriction of its own and no row-level security (R28). Each of the
/// scan's rows then joins exactly one row, so the LIMIT reads the scan's first k. A hint only: the
/// cursor refills past them (a foreign key violated under `session_replication_role = replica`).
/// Else -1.
unsafe fn join_limit_hint(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, pathkeys: &*mut pg_sys::List) -> i64 {
    if !crate::scale::ENABLE_JOIN_LIMIT_HINT.get() {
        return -1;
    }
    // SAFETY: the planner's query state, read; catalog lookups released.
    unsafe {
        let parse = (*root).parse;
        let full = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).len();
        let ours = PgList::<pg_sys::PathKey>::from_pg(*pathkeys).len();
        if !((*root).limit_tuples > 0.0 && (*parse).limitOption != pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES && (*parse).rowMarks.is_null() && full > 0 && ours == full) {
            return -1;
        }
        if !(*root).join_info_list.is_null() {
            return -1; // an outer, semi or anti join
        }
        let relid = (*rel).relid;
        let rte_of = |i: u32| *(*root).simple_rte_array.add(i as usize);
        let heap = (*rte_of(relid)).relid;
        let fkeys: Vec<*mut pg_sys::ForeignKeyOptInfo> = PgList::<pg_sys::ForeignKeyOptInfo>::from_pg((*root).fkey_list).ptrs().collect();
        let mut others = 0;
        let mut o = -1;
        loop {
            o = pg_sys::bms_next_member((*root).all_baserels, o);
            if o < 0 {
                break;
            }
            let o = o as u32;
            if o == relid {
                continue;
            }
            others += 1;
            let (orel, orte) = (*(*root).simple_rel_array.add(o as usize), rte_of(o));
            if orel.is_null() || (*orte).rtekind != pg_sys::RTEKind::RTE_RELATION || !(*orel).baserestrictinfo.is_null() || !(*orel).joininfo.is_null() {
                return -1;
            }
            if pg_sys::check_enable_rls((*orte).relid, pg_sys::InvalidOid, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 {
                return -1;
            }
            let Some(&fk) = fkeys.iter().find(|&&fk| (*fk).con_relid == relid && (*fk).ref_relid == o && (*fk).nmatched_ec == (*fk).nkeys && (*fk).nconst_ec == 0) else { return -1 };
            let n = (*fk).nkeys as usize;
            if (&(*fk).conkey)[..n].iter().any(|&a| !pg_sys::bms_is_member(a as i32, (*rel).notnullattnums)) || !trusted_fkey(heap, (*orte).relid, fk) {
                return -1;
            }
            // the join's only clauses: every equivalence class over the other relation one of the
            // key's, of its two columns alone
            for ec in PgList::<pg_sys::EquivalenceClass>::from_pg((*root).eq_classes).ptrs() {
                if pg_sys::bms_is_member(o as i32, (*ec).ec_relids) && (!(&(*fk).eclass)[..n].contains(&ec) || PgList::<pg_sys::EquivalenceMember>::from_pg((*ec).ec_members).len() != 2 || (*ec).ec_has_const) {
                    return -1;
                }
            }
        }
        if others == 0 {
            return -1; // one relation: `limit_hint`'s
        }
        (*root).limit_tuples.min(i64::MAX as f64) as i64
    }
}

/// Whether the foreign key `fk` of `heap` (to `refd`) is validated, not deferrable and enforced:
/// one the rows are known to keep at every statement's end (`pg_constraint`, through the
/// relation's foreign key list and the syscache).
unsafe fn trusted_fkey(heap: pg_sys::Oid, refd: pg_sys::Oid, fk: *mut pg_sys::ForeignKeyOptInfo) -> bool {
    // SAFETY: the planner holds a lock on the table; relcache and syscache entries released.
    unsafe {
        let r = PgRelation::with_lock(heap, pg_sys::NoLock as pg_sys::LOCKMODE);
        let n = (*fk).nkeys as usize;
        for c in PgList::<pg_sys::ForeignKeyCacheInfo>::from_pg(pg_sys::RelationGetFKeyList(r.as_ptr())).ptrs() {
            if (*c).confrelid != refd || (*c).nkeys as usize != n || (&(*c).conkey)[..n] != (&(*fk).conkey)[..n] || (&(*c).confkey)[..n] != (&(*fk).confkey)[..n] {
                continue;
            }
            let t = pg_sys::SearchSysCache1(pg_sys::SysCacheIdentifier::CONSTROID as i32, pg_sys::Datum::from((*c).conoid));
            if t.is_null() {
                continue;
            }
            let h = (*t).t_data;
            let form = h.cast::<u8>().add((*h).t_hoff as usize).cast::<pg_sys::FormData_pg_constraint>();
            #[cfg(feature = "pg18")]
            let enforced = (*form).conenforced;
            #[cfg(not(feature = "pg18"))]
            let enforced = true;
            let ok = (*form).convalidated && !(*form).condeferrable && enforced;
            pg_sys::ReleaseSysCache(t);
            if ok {
                return true;
            }
        }
        false
    }
}

/// Binds `rel`'s scoring calls to this scan in place, one K per relation, in every list the
/// planner holds them in (target lists, quals, equivalence classes, PlaceHolderVars, append-rel
/// translations), so the planner's copies stay `equal()`:
/// - `bitbm25.score(ctid)` becomes `bitbm25.score_bound(ctid, K)` when its options are all NULL,
///   or when the relation's policy drives the scan (`dense_ratio`, no term edits) and it scores
///   with the fields' own `k1` and `b`; any other becomes `score_variant_bound(ctid, K, V)`, its
///   options variant V of the scan (spec "Scoring controls"). A constant `k1` (or `b`) equal to
///   every scored field's own is dropped first.
/// - `max_score(ctid)` becomes `max_score_bound(ctid, K)`; `explain_score(ctid)` becomes
///   `explain_score_bound(ctid, K, V)`, V the policy's variant (-1: the default policy).
///
/// The bound call's arguments replace the call's. Constant options are checked here (domain,
/// one policy per relation, conflicts); parameters when the scan starts. Returns what the
/// relation's calls bound (no key without a scoring call).
///
/// A partition or an inheritance child (spec §4 "Scores") binds for its whole family at once, at
/// the first child planned: every call on the ctid of the top parent or of any relation under it
/// (Postgres has copied the parent's equivalence-class members to each child, 18 in
/// `ec_childmembers`) becomes `score_bound_part(ctid, tableoid, K)`,
/// `score_variant_bound_part(ctid, tableoid, K, V)` or `explain_score_bound_part(ctid, tableoid,
/// K, V)` with that relation's own Vars, one K for the family; the other children find it bound
/// and keep it. Every family member's target carries `tableoid` (`carry_tableoid`). A `k1` or `b`
/// is never dropped there (each partition's index has its own), and `max_score` is refused (R14:
/// one maximum over several collections' scores).
unsafe fn bind_scores(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, tree: &Tree, desc: &crate::descriptor::Descriptor) -> super::variants::Scores {
    use super::variants::{Opt, Scores, Variant};
    let (Some(score), Some(bound)) = (super::score_function(), super::score_bound_function()) else { return Scores::default() };
    // SAFETY: the planner's append relations.
    let members = unsafe { top_parent(root, rel).map(|top| family_of(root, top)) };
    /// Part B's other functions, looked up when a call on the relation's ctid isn't a score, and
    /// the bound forms over partitions (C2).
    #[derive(Clone, Copy)]
    struct Others {
        options: Option<pg_sys::Oid>,
        variant: Option<pg_sys::Oid>,
        max: Option<pg_sys::Oid>,
        max_bound: Option<pg_sys::Oid>,
        explain: Option<pg_sys::Oid>,
        explain_bound: Option<pg_sys::Oid>,
        bound_part: Option<pg_sys::Oid>,
        variant_part: Option<pg_sys::Oid>,
        explain_part: Option<pg_sys::Oid>,
    }
    struct Cx<'a> {
        rel: *mut pg_sys::RelOptInfo,
        /// The relations whose ctid calls this binding takes: `rel`, or a child's family.
        family: &'a [pg_sys::Index],
        /// Binding a family (`score_bound_part` and its kin).
        part: bool,
        score: pg_sys::Oid,
        bound: pg_sys::Oid,
        others: Option<Others>,
        tree: &'a Tree,
        desc: &'a crate::descriptor::Descriptor,
        /// The one `k1` and `b` every scored field has (NaN: they differ, a jsonb path or another
        /// index scores, or a join-bound `==>` may join the tree), found for the first call with
        /// options.
        own: Option<(f32, f32)>,
        scores: Scores,
        /// The `explain_score_bound` calls bound in this pass: their V is set once every policy
        /// is known.
        explains: Vec<*mut pg_sys::FuncExpr>,
        rebind: bool,
    }
    impl Cx<'_> {
        fn own(&mut self) -> (f32, f32) {
            // each partition's index has its own k1 and b: none is the family's
            if self.part {
                return *self.own.get_or_insert((f32::NAN, f32::NAN));
            }
            let (tree, desc, rel) = (self.tree, self.desc, self.rel);
            *self.own.get_or_insert_with(|| {
                // a join-bound ==> joins a parameterized scan's tree (with these scores) on a
                // field whose k1 and b `tree` doesn't show
                // SAFETY: the planner's relation.
                if !unsafe { join_bound_indexes(rel) }.is_empty() {
                    return (f32::NAN, f32::NAN);
                }
                let one = |get: fn(&crate::descriptor::FieldDesc) -> f64| {
                    let mut one = None;
                    for l in &tree.leaves {
                        let x = match (&l.target, l.source) {
                            (super::pred::LeafTarget::Field(f), 0) => desc.base.fields.get(*f as usize).map(|d| get(d) as f32),
                            (super::pred::LeafTarget::Path(..), 0) => desc.base.json.as_ref().map(|d| get(d) as f32),
                            _ => None,
                        };
                        match (x, one) {
                            (None, _) => return f32::NAN,
                            (Some(x), Some(y)) if x != y => return f32::NAN,
                            (x, _) => one = x,
                        }
                    }
                    one.unwrap_or(f32::NAN)
                };
                (one(|d| d.k1), one(|d| d.b))
            })
        }
        fn others(&mut self) -> Others {
            *self.others.get_or_insert_with(|| Others {
                options: super::score_options_function(),
                variant: super::score_variant_bound_function(),
                max: super::max_score_function(),
                max_bound: super::max_score_bound_function(),
                explain: super::explain_score_function(),
                explain_bound: super::explain_score_bound_function(),
                bound_part: super::score_bound_part_function(),
                variant_part: super::score_variant_bound_part_function(),
                explain_part: super::explain_score_bound_part_function(),
            })
        }
        /// The bound form for this binding: `base`'s, or over a family `part`'s (R7: refused
        /// when this database's pg_bitbm25 objects lack it).
        fn form(&mut self, base: Option<pg_sys::Oid>, part: fn(&Others) -> (Option<pg_sys::Oid>, &'static str)) -> pg_sys::Oid {
            if !self.part {
                return base.expect("the bound forms exist with the extension");
            }
            let (f, name) = part(&self.others());
            f.unwrap_or_else(|| part_function_missing(name))
        }
        fn key(&mut self) -> i64 {
            if self.scores.keys.is_empty() {
                self.scores.keys.push(next_key());
            }
            self.scores.keys[0]
        }
        /// Rewrites `f` in place as `func(tid, K[, V])`, over a family `func(tid, tableoid, K[, V])`
        /// with the ctid's relation's `tableoid`.
        unsafe fn rebind(&mut self, f: *mut pg_sys::FuncExpr, func: pg_sys::Oid, v: Option<i32>) {
            let k = self.key();
            // SAFETY: a planner FuncExpr whose first argument is the relation's ctid (a Var).
            unsafe {
                let tid = PgList::<pg_sys::Node>::from_pg((*f).args).at(0).expect("a tid argument");
                let mut args = PgList::<pg_sys::Node>::new();
                args.push(tid);
                if self.part {
                    let t = pg_sys::copyObjectImpl(tid.cast()).cast::<pg_sys::Var>();
                    (*t).varattno = pg_sys::TableOidAttributeNumber as pg_sys::AttrNumber;
                    (*t).vartype = pg_sys::OIDOID;
                    (*t).vartypmod = -1;
                    (*t).varcollid = pg_sys::InvalidOid;
                    if (*t).varnosyn != 0 {
                        (*t).varattnosyn = pg_sys::TableOidAttributeNumber as pg_sys::AttrNumber;
                    }
                    args.push(t.cast());
                }
                args.push(pg_sys::makeConst(pg_sys::INT8OID, -1, pg_sys::InvalidOid, 8, pg_sys::Datum::from(k), false, true).cast());
                if let Some(v) = v {
                    args.push(pg_sys::makeConst(pg_sys::INT4OID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(v), false, true).cast());
                }
                (*f).funcid = func;
                (*f).args = args.into_pg();
            }
        }
        /// A `score` call's options, checked and with an own `k1`/`b` dropped.
        unsafe fn options(&mut self, f: *mut pg_sys::FuncExpr) -> Variant {
            let own = self.own();
            use super::variants::{check_domain, option_node, real, texts};
            // SAFETY: the call's argument list.
            let args = unsafe { PgList::<pg_sys::Node>::from_pg((*f).args) };
            // SAFETY: as above.
            let opts: Vec<Opt<pg_sys::Datum>> = (0..5).map(|i| unsafe { option_node(i, args.at(i + 1).unwrap_or(std::ptr::null_mut()), &mut self.scores.exprs) }).collect();
            let opt = |i: usize| opts[i].clone();
            let num = |i: usize, own: f32| match opt(i) {
                Opt::Null => Opt::Null,
                Opt::Expr(e) => Opt::Expr(e),
                Opt::Value(d) => {
                    let v = real(d);
                    check_domain(super::variants::NAMES[i], v);
                    if v == own { Opt::Null } else { Opt::Value(v) }
                }
            };
            let list = |i: usize| match opt(i) {
                Opt::Null => Opt::Null,
                Opt::Expr(e) => Opt::Expr(e),
                Opt::Value(d) => Opt::Value(texts(d)),
            };
            Variant { dense_ratio: num(0, f32::NAN), k1: num(1, own.0), b: num(2, own.1), term_add: list(3), term_replace: list(4) }
        }
    }
    /// One of the relation's ctid calls, in the walk's order (`c.rebind`: the second pass).
    unsafe fn visit(c: &mut Cx<'_>, f: *mut pg_sys::FuncExpr) {
        // SAFETY: a planner FuncExpr whose first argument is the relation's ctid, changed in place.
        unsafe {
            let func = (*f).funcid;
            let o = if func == c.score || func == c.bound { None } else { Some(c.others()) };
            let is = |x: Option<pg_sys::Oid>| x == Some(func);
            if o.is_some_and(|o| ![o.options, o.variant, o.max, o.max_bound, o.explain, o.explain_bound, o.bound_part, o.variant_part, o.explain_part].contains(&Some(func))) {
                // not ours: the calls in its arguments
                for g in ctid_calls_in(&[f.cast()], c.family, true) {
                    visit(c, g);
                }
                return;
            }
            let part_form = o.is_some_and(|o| is(o.bound_part) || is(o.variant_part) || is(o.explain_part));
            if func == c.bound || part_form || o.is_some_and(|o| is(o.variant) || is(o.max_bound) || is(o.explain_bound)) {
                // bound before: planning the relation again keeps its K and what it bound (a
                // family's later children, the K the first one bound)
                if let Some(k) = PgList::<pg_sys::Node>::from_pg((*f).args).at(if part_form { 2 } else { 1 }) {
                    let k = (*k.cast::<pg_sys::Const>()).constvalue.value() as i64;
                    if c.scores.keys.is_empty() {
                        c.scores = super::variants::recall(k).unwrap_or_else(|| Scores { keys: vec![k], ..Default::default() });
                    }
                }
                if o.is_some_and(|o| is(o.max_bound)) {
                    c.scores.max = true;
                }
                if o.is_some_and(|o| is(o.explain_bound) || is(o.explain_part)) {
                    c.scores.explain = true;
                }
            } else if !c.rebind {
            } else if func == c.score {
                if !c.scores.policies.contains(&Variant::default()) {
                    c.scores.policies.push(Variant::default());
                }
                let to = c.form(Some(c.bound), |o| (o.bound_part, "score_bound_part"));
                c.rebind(f, to, None);
            } else if let Some(o) = o.filter(|o| is(o.options)) {
                let v = c.options(f);
                let p = v.policy();
                if !c.scores.policies.contains(&p) {
                    c.scores.policies.push(p.clone());
                }
                if v == Variant::default() || (v.k1 == Opt::Null && v.b == Opt::Null && p.drives()) {
                    let to = c.form(Some(c.bound), |o| (o.bound_part, "score_bound_part"));
                    c.rebind(f, to, None);
                } else {
                    let i = c.scores.variant(v);
                    let to = c.form(o.variant, |o| (o.variant_part, "score_variant_bound_part"));
                    c.rebind(f, to, Some(i));
                }
            } else if let Some(o) = o.filter(|o| is(o.max)) {
                if c.part {
                    unsupported("bitbm25.max_score over a partitioned table or an inheritance parent");
                }
                c.scores.max = true;
                c.rebind(f, o.max_bound.expect("max_score_bound exists with the extension"), None);
            } else if let Some(o) = o.filter(|o| is(o.explain)) {
                c.scores.explain = true;
                let to = c.form(o.explain_bound, |o| (o.explain_part, "explain_score_bound_part"));
                c.rebind(f, to, Some(-1));
                c.explains.push(f);
            }
        }
    }
    // SAFETY: the planner's lists, walked (and their scoring calls changed) in place.
    unsafe {
        let parse = (*root).parse;
        let mut lists: Vec<*mut pg_sys::Node> = vec![(*root).processed_tlist.cast(), (*parse).targetList.cast(), (*parse).returningList.cast(), (*parse).havingQual, (*parse).jointree.cast()];
        for i in 1..(*root).simple_rel_array_size as usize {
            let r = *(*root).simple_rel_array.add(i);
            if !r.is_null() {
                lists.push((*r).baserestrictinfo.cast());
                lists.push((*r).joininfo.cast());
                if !(*r).reltarget.is_null() {
                    lists.push((*(*r).reltarget).exprs.cast());
                }
            }
        }
        push_ec_exprs(root, &mut lists);
        for a in PgList::<pg_sys::AppendRelInfo>::from_pg((*root).append_rel_list).ptrs() {
            lists.push((*a).translated_vars.cast());
        }
        for ph in PgList::<pg_sys::PlaceHolderInfo>::from_pg((*root).placeholder_list).ptrs() {
            lists.push((*ph).ph_var.cast());
        }
        let part = members.is_some();
        // (a base relation's own relid, in place: no allocation on every plan)
        let own = [(*rel).relid];
        let family: &[pg_sys::Index] = members.as_deref().unwrap_or(&own);
        let calls = ctid_calls_in(&lists, family, false);
        if calls.is_empty() {
            return Scores::default();
        }
        // first an existing binding (planning the relation again keeps its K), then bind the rest
        let mut cx = Cx { rel, family, part, score, bound, others: None, tree, desc, own: None, scores: Scores::default(), explains: Vec::new(), rebind: false };
        for &f in &calls {
            visit(&mut cx, f);
        }
        cx.rebind = true;
        for &f in &calls {
            visit(&mut cx, f);
        }
        let mut scores = cx.scores;
        if scores.keys.is_empty() {
            return scores;
        }
        if part {
            carry_tableoid(root, cx.family);
        }
        if let Some(o) = cx.own.filter(|o| !(o.0.is_nan() && o.1.is_nan())) {
            scores.own = Some(o);
        }
        // one policy per relation; the term edits' conflicts; constants now, parameters at start
        let ps = &scores.policies;
        for (i, a) in ps.iter().enumerate() {
            if let Some(b) = ps[i + 1..].iter().find(|b| super::variants::surely_differ(a, b)) {
                let name = pg_sys::get_rel_name((*(*root).simple_rte_array.add((*rel).relid as usize)).as_ref().map_or(pg_sys::InvalidOid, |r| r.relid));
                let name = if name.is_null() { String::new() } else { CStr::from_ptr(name).to_string_lossy().into_owned() };
                super::variants::differ(&name, a, b);
            }
        }
        let policy = scores.policy();
        if matches!((&policy.term_add, &policy.term_replace), (Opt::Value(_), Opt::Value(_))) {
            super::variants::conflict(true);
        }
        let edits = matches!(policy.term_add, Opt::Value(_)) || matches!(policy.term_replace, Opt::Value(_));
        if edits && has_dismax(&tree.pred) {
            super::variants::conflict(false);
        }
        // leaves on several indexes score through the matcher's sources: no policy there yet
        if tree.leaves.iter().any(|l| l.source != 0) && (policy != Variant::default() || !scores.variants.is_empty() || !cx.explains.is_empty()) {
            unsupported("bitbm25.score's options, and explain_score, on a scan whose leaves are on several indexes");
        }
        if !cx.explains.is_empty() && policy != Variant::default() {
            let v = scores.variant(policy);
            for f in cx.explains {
                let args = PgList::<pg_sys::Node>::from_pg((*f).args);
                let c = args.at(args.len() - 1).expect("a variant argument").cast::<pg_sys::Const>();
                (*c).constvalue = pg_sys::Datum::from(v);
            }
        }
        if scores.needs_execution() {
            super::variants::remember(&scores); // a plain binding needs nothing recalled
        }
        scores
    }
}

/// `top` and every relation under it: its partitions (an intermediate partitioned table's too),
/// or an inheritance parent's children, from the planner's append relations.
unsafe fn family_of(root: *mut pg_sys::PlannerInfo, top: pg_sys::Index) -> Vec<pg_sys::Index> {
    // SAFETY: the planner's append-relation list.
    let links: Vec<(pg_sys::Index, pg_sys::Index)> = unsafe { PgList::<pg_sys::AppendRelInfo>::from_pg((*root).append_rel_list).ptrs().map(|a| ((*a).parent_relid, (*a).child_relid)).collect() };
    let mut family = vec![top];
    let mut i = 0;
    while i < family.len() {
        let p = family[i];
        for &(parent, child) in &links {
            if parent == p && !family.contains(&child) {
                family.push(child);
            }
        }
        i += 1;
    }
    family
}

/// The `tableoid` Var in the target of every relation of a family (the top parent, `family[0]`,
/// the intermediate parents and the children), needed by the query's output, so Append and Merge
/// Append carry it and each child scan emits it: the bound calls over partitions read it (spec §4
/// "Scores"). A child's target is a translation of its parent's, column for column, so the Var
/// goes at the end of every one, unless the top parent's already has it (then so do the others,
/// in the same place). A child may hold its `tableoid` already where the parent holds another
/// form of it (an inherited UPDATE's row identity), hence a column per relation, never a
/// lookup in the child's own list.
unsafe fn carry_tableoid(root: *mut pg_sys::PlannerInfo, family: &[pg_sys::Index]) {
    const TABLEOID: i32 = pg_sys::TableOidAttributeNumber;
    // SAFETY: the planner's relations; a relation's attr_needed covers min_attr..=max_attr.
    unsafe {
        let rel_of = |r: pg_sys::Index| *(*root).simple_rel_array.add(r as usize);
        let carries = |r: pg_sys::Index| {
            let rel = rel_of(r);
            !rel.is_null()
                && !(*rel).reltarget.is_null()
                && PgList::<pg_sys::Node>::from_pg((*(*rel).reltarget).exprs).ptrs().any(|e| {
                    tag(e) == pg_sys::NodeTag::T_Var && (*e.cast::<pg_sys::Var>()).varno as pg_sys::Index == r && (*e.cast::<pg_sys::Var>()).varattno as i32 == TABLEOID && (*e.cast::<pg_sys::Var>()).varlevelsup == 0
                })
        };
        let add = !carries(family[0]);
        for &r in family {
            let rel = rel_of(r);
            if rel.is_null() || (*rel).reltarget.is_null() {
                continue;
            }
            if add {
                let v = pg_sys::makeVar(r as _, TABLEOID as pg_sys::AttrNumber, pg_sys::OIDOID, -1, pg_sys::InvalidOid, 0);
                pg_sys::add_column_to_pathtarget((*rel).reltarget, v.cast(), 0);
                (*(*rel).reltarget).width += std::mem::size_of::<pg_sys::Oid>() as i32;
            }
            if !(*rel).attr_needed.is_null() && (*rel).min_attr as i32 <= TABLEOID {
                let at = (*rel).attr_needed.add((TABLEOID - (*rel).min_attr as i32) as usize);
                *at = pg_sys::bms_add_member(*at, 0);
            }
        }
    }
}

/// R7: a bound form over partitions this database's pg_bitbm25 objects lack (created by an older
/// extension script, or dropped).
fn part_function_missing(name: &str) -> ! {
    crate::diag::Diag::new("query-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("a score over a partitioned table or an inheritance parent needs bitbm25.{name}, which this database's pg_bitbm25 objects lack"))
        .hint("Recreate the extension so its SQL objects match the installed library: DROP EXTENSION pg_bitbm25 CASCADE (which drops its indexes too), CREATE EXTENSION pg_bitbm25, then create the indexes again.")
        .raise()
}

unsafe extern "C-unwind" {
    /// Postgres's expression walker without the guard pgrx's binding of it puts around each call:
    /// for a walk that runs inside one guard (`pg_guard_ffi_boundary`), whose callback is unguarded too.
    #[link_name = "expression_tree_walker_impl"]
    pub(crate) fn unguarded_walker(node: *mut pg_sys::Node, walker: pg_sys::tree_walker_callback, context: *mut c_void) -> bool;
}

/// `rel`'s ctid calls under `nodes` (each node itself too, unless `inside`), in the walker's
/// order, not looking inside one. The walk runs unguarded inside one guard: pgrx's guard on each
/// `pg_sys` call (a sigsetjmp) and on each `#[pg_guard]` callback, twice per node, cost every
/// `==>` statement's planning more than the walk itself (B10's planning gate). Nothing in the walk
/// raises or unwinds (it reads nodes and pushes pointers); an ERROR the walker raises (stack
/// depth) longjmps over its plain frames to the guard, which panics here.
unsafe fn ctid_calls(nodes: &[*mut pg_sys::Node], rel: *mut pg_sys::RelOptInfo, inside: bool) -> Vec<*mut pg_sys::FuncExpr> {
    // SAFETY: the planner's relation; planner nodes, read only.
    unsafe { ctid_calls_in(nodes, &[(*rel).relid], inside) }
}

/// `ctid_calls` on the ctid of any of `relids` (a partitioned table's or an inheritance parent's
/// relations, spec §4 "Scores").
unsafe fn ctid_calls_in(nodes: &[*mut pg_sys::Node], relids: &[pg_sys::Index], inside: bool) -> Vec<*mut pg_sys::FuncExpr> {
    struct Found<'a> {
        relids: &'a [pg_sys::Index],
        calls: Vec<*mut pg_sys::FuncExpr>,
    }
    unsafe extern "C-unwind" fn find(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a Found.
        unsafe {
            if node.is_null() {
                return false;
            }
            let f = &mut *cx.cast::<Found>();
            if tag(node) == pg_sys::NodeTag::T_RestrictInfo {
                return find((*node.cast::<pg_sys::RestrictInfo>()).clause.cast(), cx);
            }
            if ctid_call_relid(node).is_some_and(|r| f.relids.contains(&r)) {
                f.calls.push(node.cast());
                return false;
            }
            unguarded_walker(node, Some(find), cx)
        }
    }
    let mut found = Found { relids, calls: Vec::new() };
    let cx = (&raw mut found).cast::<c_void>();
    // SAFETY: planner nodes, read only.
    unsafe {
        pg_sys::ffi::pg_guard_ffi_boundary(|| {
            for &n in nodes {
                if inside {
                    unguarded_walker(n, Some(find), cx);
                } else {
                    find(n, cx);
                }
            }
        });
    }
    found.calls
}

/// Whether `n` is a function call whose first argument is `rel`'s ctid (a scoring call's shape).
/// Plain reads (no `pg_sys` call, no panic): `ctid_calls` runs it unguarded.
unsafe fn is_ctid_call(n: *mut pg_sys::Node, rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: planner nodes.
    unsafe { ctid_call_relid(n) == Some((*rel).relid) }
}

/// The relation whose ctid is the first argument of `n`, a function call; None for anything else.
unsafe fn ctid_call_relid(n: *mut pg_sys::Node) -> Option<pg_sys::Index> {
    // SAFETY: planner nodes; a List's `elements` holds `length` cells.
    unsafe {
        if n.is_null() || tag(n) != pg_sys::NodeTag::T_FuncExpr {
            return None;
        }
        let args = (*n.cast::<pg_sys::FuncExpr>()).args;
        if args.is_null() || (*args).length < 1 {
            return None;
        }
        let a = (*(*args).elements).ptr_value.cast::<pg_sys::Node>();
        let ok = !a.is_null()
            && tag(a) == pg_sys::NodeTag::T_Var
            && (*a.cast::<pg_sys::Var>()).varlevelsup == 0
            && (*a.cast::<pg_sys::Var>()).varattno == pg_sys::SelfItemPointerAttributeNumber as i16;
        ok.then(|| (*a.cast::<pg_sys::Var>()).varno as pg_sys::Index)
    }
}

/// Whether the predicate holds a dis-max.
fn has_dismax(p: &PlanPred) -> bool {
    match p {
        PlanPred::DisMax(_) => true,
        PlanPred::And(v) | PlanPred::Or(v) => v.iter().any(has_dismax),
        PlanPred::Not(x) => has_dismax(x),
        _ => false,
    }
}

/// Column `i` of `desc`, as Postgres's macro TupleDescAttr finds it (18 keeps them after the compact ones).
unsafe fn attribute(desc: pg_sys::TupleDesc, i: usize) -> *const pg_sys::FormData_pg_attribute {
    // SAFETY: a tuple descriptor with more than `i` columns.
    unsafe {
        #[cfg(feature = "pg17")]
        let all = (*desc).attrs.as_ptr();
        #[cfg(feature = "pg18")]
        let all = desc.cast::<u8>().add(std::mem::offset_of!(pg_sys::TupleDescData, compact_attrs) + (*desc).natts as usize * std::mem::size_of::<pg_sys::CompactAttribute>()).cast::<pg_sys::FormData_pg_attribute>();
        all.add(i)
    }
}

/// What of an index's definition in the catalog is still what it was built with.
#[derive(Clone, Copy)]
struct AsBuilt {
    /// Its covered columns' types, so that the values it holds are the table's.
    columns: bool,
    /// All of it, its options too.
    whole: bool,
}

fn as_built(rel: &PgRelation, meta: &crate::page::meta::Meta) -> AsBuilt {
    // per backend, the catalog's definition is compared once for each content of the index's options
    // (index and per-column), of its columns' types and of its descriptor: a change to one is a new key,
    // so ALTER INDEX is always noticed, and so is an ALTER TABLE that keeps the index's file; planning
    // a query again pays a hash, not a descriptor built from the catalog
    // SAFETY: the open index's relcache entry and its per-column options.
    let key = unsafe {
        let r = rel.as_ptr();
        let mut h = crate::descriptor::Fnv::default();
        let mut bytes = |v: *const pg_sys::varlena| {
            if !v.is_null() {
                h.write(std::slice::from_raw_parts(v.cast::<u8>(), pg_sys::varsize_any(v.cast_mut().cast())));
            }
            h.write(&[0xff]);
        };
        bytes((*r).rd_options.cast());
        let cols = pg_sys::RelationGetIndexAttOptions(r, false);
        for i in 0..(*(*r).rd_index).indnatts as usize {
            bytes((*cols.add(i)).cast());
        }
        for i in 0..(*(*r).rd_index).indnatts as usize {
            let a = attribute((*r).rd_att, i);
            h.write(&(*a).atttypid.to_u32().to_le_bytes());
            h.write(&(*a).atttypmod.to_le_bytes());
        }
        let l = (*r).rd_locator;
        (l.relNumber.to_u32(), meta.incarnation, meta.schema.chain_id, h.finish())
    };
    thread_local! {
        static COMPARED: std::cell::RefCell<std::collections::HashMap<(u32, u64, u64, u64), AsBuilt>> = std::cell::RefCell::new(Default::default());
    }
    if let Some(known) = COMPARED.with(|c| c.borrow().get(&key).copied()) {
        return known;
    }
    let stored = crate::descriptor::read_descriptor(rel, meta);
    let now = crate::descriptor::BaseDescriptor::from_catalog(rel).as_built(&stored.base);
    let found = AsBuilt { columns: crate::descriptor::changed_column(&stored.base, &now).is_none(), whole: now.fingerprint() == stored.base.fingerprint() };
    COMPARED.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 4096 {
            c.clear();
        }
        c.insert(key, found);
    });
    found
}

/// Raises the REINDEX error if the index's options, or its columns' types, were changed since it was built.
pub(crate) fn check_built_with(index: pg_sys::Oid) {
    // SAFETY: the planner holds a lock on the indexes it considers.
    let rel = unsafe { PgRelation::with_lock(index, pg_sys::NoLock as pg_sys::LOCKMODE) };
    let meta = crate::page::meta::read_meta(&rel);
    if !as_built(&rel, &meta).whole {
        let stored = crate::descriptor::read_descriptor(&rel, &meta);
        crate::diag::Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "run REINDEX after changing k1, b, analysis options or a column's type")
            .detail(crate::descriptor::difference(&stored.base, &crate::descriptor::BaseDescriptor::from_catalog(&rel)))
            .hint(format!("REINDEX INDEX {} (rebuilds every row; blocks writes while it runs).", name_of(index)))
            .raise();
    }
}

/// Whether `node` holds a node `rewrite_leaves` could replace: a `==>` (or `==> ANY`), or a
/// `bitbm25.match_bound` call.
unsafe fn holds_leaf_kind(node: *mut pg_sys::Node, op: MatchOps) -> bool {
    #[pg_guard]
    unsafe extern "C-unwind" fn walk(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is the MatchOps.
        unsafe {
            if node.is_null() {
                return false;
            }
            if is_match(node, *cx.cast::<MatchOps>())
                || (tag(node) == pg_sys::NodeTag::T_FuncExpr && crate::scan::shape::match_bound_oids().is_some_and(|m| m.contains(&(*node.cast::<pg_sys::FuncExpr>()).funcid)))
            {
                return true;
            }
            pg_sys::expression_tree_walker_impl(node, Some(walk), cx)
        }
    }
    let mut op = op;
    // SAFETY: as above.
    unsafe { walk(node, (&raw mut op).cast()) }
}

/// Replaces each `==>` of `node` that is one of the scan's leaves by `bitbm25.leaf(S, i)`, each
/// occurrence by its own ordinal (`used`: the ordinals taken, the implied ones first): two equal
/// per-row `==>`s are two evaluations, as a volatile query needs.
unsafe fn rewrite_leaves(node: *mut pg_sys::Node, leaves: &[*mut pg_sys::Node], used: Vec<bool>, scan_key: i64, leaf_fn: pg_sys::Oid) -> *mut pg_sys::Node {
    struct Cx<'a> {
        leaves: &'a [*mut pg_sys::Node],
        used: std::cell::RefCell<Vec<bool>>,
        scan_key: i64,
        leaf_fn: pg_sys::Oid,
    }
    #[pg_guard]
    unsafe extern "C-unwind" fn mutate(node: *mut pg_sys::Node, cx: *mut c_void) -> *mut pg_sys::Node {
        // SAFETY: the mutator protocol; `cx` is a Cx.
        unsafe {
            if node.is_null() {
                return node;
            }
            let c = &*cx.cast::<Cx>();
            let bound = tag(node) == pg_sys::NodeTag::T_FuncExpr && crate::scan::shape::match_bound_oids().is_some_and(|m| m.contains(&(*node.cast::<pg_sys::FuncExpr>()).funcid));
            if matches!(tag(node), pg_sys::NodeTag::T_OpExpr | pg_sys::NodeTag::T_ScalarArrayOpExpr) || bound {
                let equal = |i: &usize| pg_sys::equal(c.leaves[*i].cast(), node.cast());
                let mut used = c.used.borrow_mut();
                let free = (0..c.leaves.len()).filter(|i| !used[*i]).find(equal);
                if let Some(i) = free.or_else(|| (0..c.leaves.len()).find(equal)) {
                    used[i] = true;
                    drop(used);
                    let s = pg_sys::makeConst(pg_sys::INT8OID, -1, pg_sys::InvalidOid, 8, pg_sys::Datum::from(c.scan_key), false, true);
                    let n = pg_sys::makeConst(pg_sys::INT4OID, -1, pg_sys::InvalidOid, 4, pg_sys::Datum::from(i as i32), false, true);
                    let mut args = PgList::<pg_sys::Node>::new();
                    args.push(s.cast());
                    args.push(n.cast());
                    return pg_sys::makeFuncExpr(c.leaf_fn, pg_sys::BOOLOID, args.into_pg(), pg_sys::InvalidOid, pg_sys::InvalidOid, pg_sys::CoercionForm::COERCE_EXPLICIT_CALL).cast();
                }
            }
            pg_sys::expression_tree_mutator_impl(node, Some(mutate), cx)
        }
    }
    let cx = Cx { leaves, used: std::cell::RefCell::new(used), scan_key, leaf_fn };
    // SAFETY: as above.
    unsafe { mutate(node, (&cx as *const Cx).cast_mut().cast()) }
}

/// Whether covered column `c`'s stored value is the heap's, so index-only output can return it
/// (spec §6): integers, floats, `numeric` at its typmod's scale, booleans, uuids, dates,
/// timestamps, keywords (`text`, `varchar`), and ranges of these; not arrays (0b's array
/// conversion drops NULL elements), not a `numeric` without a typmod or a `numrange`.
fn exact_from_index(c: &crate::descriptor::ColumnDesc) -> bool {
    use pg_sys::*;
    !c.multi
        && match c.pg_type {
            INT2OID | INT4OID | INT8OID | FLOAT4OID | FLOAT8OID | BOOLOID | UUIDOID | DATEOID | TIMESTAMPOID | TIMESTAMPTZOID => true,
            NUMERICOID => matches!(c.kind, bitbm25::ColumnKind::Numeric { .. }),
            TEXTOID | VARCHAROID => matches!(c.kind, bitbm25::ColumnKind::Keyword),
            INT4RANGEOID | INT8RANGEOID | DATERANGEOID | TSRANGEOID | TSTZRANGEOID => true,
            _ => false,
        }
}

/// Index-only output (A6, spec §6): when every column of `rel` the plan reads (`tlist`, `quals`)
/// is a covered column whose stored value is the heap's, or `ctid` that only the scan's own
/// `score_bound` calls read (rulings R8), the scan's slot: what each column is, the
/// `custom_scan_tlist` (setrefs points the plan's Vars at it) and `exprs` with each leaf's indexed
/// expression a NULL constant (nothing reads it: every leaf is the engine's, read from its stored
/// truth). None (the heap's tuple, as 0b) unless `enable_indexonlyscan` and
/// `bitbm25.enable_index_only` are on, the plan locks no rows and doesn't write the relation
/// (EvalPlanQual's test tuple has the relation's row type), and the scan searches one index.
unsafe fn index_only_output(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, p: &Private, tlist: *mut pg_sys::List, quals: *mut pg_sys::Node, exprs: *mut pg_sys::List) -> Option<(Vec<IndexOut>, *mut pg_sys::List, *mut pg_sys::List)> {
    use crate::scan::pred::{LeafTarget, PlanPred};
    fn engine_only(p: &PlanPred) -> bool {
        match p {
            PlanPred::And(v) | PlanPred::Or(v) | PlanPred::DisMax(v) => v.iter().all(engine_only),
            PlanPred::Not(x) => engine_only(x),
            PlanPred::Absent(_) => false,
            PlanPred::Filter { json_typed, src, .. } => !json_typed && *src == 0,
            PlanPred::Leaf(_) | PlanPred::Residual { .. } | PlanPred::True | PlanPred::False => true,
        }
    }
    // SAFETY: the planner's nodes for this relation, read; new nodes palloc'd.
    unsafe {
        if !pg_sys::enable_indexonlyscan || !crate::scale::ENABLE_INDEX_ONLY.get() {
            return None;
        }
        let relid = (*rel).relid;
        if p.mode != Mode::Row || !p.sources.is_empty() || p.multi.is_some() || (*rel).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL {
            return None;
        }
        if !(*root).rowMarks.is_null() || pg_sys::bms_is_member(relid as i32, (*root).all_result_relids) {
            return None;
        }
        // the default policy's plain score only (R8): the others are computed from the row (an
        // option's expression is a policy's, which `needs_execution` counts)
        if p.scores.needs_execution() {
            return None;
        }
        // every leaf the engine's, answered by its stored truth (`leaf()` never evaluates one)
        if p.tree.leaves.iter().any(|l| !l.in_tree || l.array || matches!(l.target, LeafTarget::Path(..))) || !engine_only(&p.tree.pred) {
            return None;
        }
        let r = PgRelation::with_lock(p.index, pg_sys::NoLock as pg_sys::LOCKMODE);
        let desc = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
        // each index column's table column (0: an expression, which no Var is)
        let ix = (*r.as_ptr()).rd_index;
        let attnos = std::slice::from_raw_parts((*ix).indkey.values.as_ptr(), (*ix).indnatts as usize);
        let mut out: Vec<IndexOut> = Vec::new();
        let mut vars: Vec<*mut pg_sys::Var> = Vec::new();
        for n in [tlist.cast::<pg_sys::Node>(), quals] {
            for v in PgList::<pg_sys::Node>::from_pg(pg_sys::pull_var_clause(n, pg_sys::PVC_INCLUDE_PLACEHOLDERS as i32)).ptrs() {
                if tag(v) != pg_sys::NodeTag::T_Var {
                    return None; // a PlaceHolderVar
                }
                let v = v.cast::<pg_sys::Var>();
                if (*v).varno as u32 != relid {
                    continue; // another relation's, a parameter by execution
                }
                let a = (*v).varattno;
                let o = if a == pg_sys::SelfItemPointerAttributeNumber as i16 {
                    IndexOut::Tid
                } else {
                    let i = desc.base.columns.iter().position(|c| attnos[c.column as usize - 1] == a && c.pg_type == (*v).vartype && exact_from_index(c))?;
                    IndexOut::Column { attno: a, col: i as u16, ty: (*v).vartype }
                };
                if !out.contains(&o) {
                    out.push(o);
                    vars.push(v);
                }
            }
        }
        // no column at all (`SELECT 1`): the heap path, its plan unchanged
        if out.is_empty() || (out.contains(&IndexOut::Tid) && reads_ctid(root, rel)) {
            return None;
        }
        // the leaves' indexed expressions (the row's text) become NULL: nothing reads them
        let keys: std::collections::BTreeSet<usize> = p.tree.leaves.iter().map(|l| l.key as usize).collect();
        let mut l = PgList::<pg_sys::Node>::new();
        for (i, e) in PgList::<pg_sys::Node>::from_pg(exprs).ptrs().enumerate() {
            if keys.contains(&i) && !e.is_null() {
                l.push(pg_sys::makeNullConst(pg_sys::exprType(e), pg_sys::exprTypmod(e), pg_sys::exprCollation(e)).cast());
            } else if !e.is_null() && pg_sys::bms_is_member(relid as i32, pg_sys::pull_varnos(root, e)) {
                return None; // an expression on the row (a same-row query text)
            } else {
                l.push(e);
            }
        }
        let mut tl = PgList::<pg_sys::TargetEntry>::new();
        for (i, &v) in vars.iter().enumerate() {
            tl.push(pg_sys::makeTargetEntry(pg_sys::copyObjectImpl(v.cast()).cast(), (i + 1) as i16, std::ptr::null_mut(), false));
        }
        Some((out, tl.into_pg(), l.into_pg()))
    }
}

/// Whether the query reads `rel`'s `ctid` other than as the first argument of a `score_bound`
/// call (index-only output gives the row's id as its ctid, which only those calls may read): in
/// every list the planner holds expressions in but `rel`'s own target (the scan's output).
/// Unguarded walk, as `ctid_calls`.
unsafe fn reads_ctid(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo) -> bool {
    struct Cx {
        relid: u32,
        bound: pg_sys::Oid,
        score: pg_sys::Oid,
        rel: *mut pg_sys::RelOptInfo,
    }
    unsafe extern "C-unwind" {
        #[link_name = "expression_tree_walker_impl"]
        fn walker(node: *mut pg_sys::Node, walker: pg_sys::tree_walker_callback, context: *mut c_void) -> bool;
    }
    unsafe extern "C-unwind" fn find(node: *mut pg_sys::Node, cx: *mut c_void) -> bool {
        // SAFETY: the walker protocol; `cx` is a Cx.
        unsafe {
            if node.is_null() {
                return false;
            }
            let c = &*cx.cast::<Cx>();
            match tag(node) {
                pg_sys::NodeTag::T_RestrictInfo => return find((*node.cast::<pg_sys::RestrictInfo>()).clause.cast(), cx),
                pg_sys::NodeTag::T_Query => return true, // not planned yet: assume it does
                pg_sys::NodeTag::T_Var => {
                    let v = node.cast::<pg_sys::Var>();
                    return (*v).varno as u32 == c.relid && (*v).varlevelsup == 0 && (*v).varattno == pg_sys::SelfItemPointerAttributeNumber as i16;
                }
                pg_sys::NodeTag::T_FuncExpr if [c.bound, c.score].contains(&(*node.cast::<pg_sys::FuncExpr>()).funcid) && is_ctid_call(node, c.rel) => {
                    // its other argument, the binding key, is a constant (a `score` call: the
                    // parse tree's copy of one the planner bound, the default policy's alone)
                    return false;
                }
                _ => {}
            }
            walker(node, Some(find), cx)
        }
    }
    let (Some(bound), Some(score)) = (super::score_bound_function(), super::score_function()) else { return true };
    // SAFETY: the planner's lists, read only.
    unsafe {
        let parse = (*root).parse;
        let mut lists: Vec<*mut pg_sys::Node> = vec![(*root).processed_tlist.cast(), (*parse).targetList.cast(), (*parse).returningList.cast(), (*parse).havingQual, (*parse).jointree.cast()];
        for i in 1..(*root).simple_rel_array_size as usize {
            let r = *(*root).simple_rel_array.add(i);
            if !r.is_null() {
                lists.push((*r).baserestrictinfo.cast());
                lists.push((*r).joininfo.cast());
            }
        }
        for ec in PgList::<pg_sys::EquivalenceClass>::from_pg((*root).eq_classes).ptrs() {
            for m in PgList::<pg_sys::EquivalenceMember>::from_pg((*ec).ec_members).ptrs() {
                lists.push((*m).em_expr.cast());
            }
        }
        for ph in PgList::<pg_sys::PlaceHolderInfo>::from_pg((*root).placeholder_list).ptrs() {
            lists.push((*ph).ph_var.cast());
        }
        let mut cx = Cx { relid: (*rel).relid, bound, score, rel };
        let cx = (&raw mut cx).cast::<c_void>();
        pg_sys::ffi::pg_guard_ffi_boundary(|| lists.iter().any(|&n| find(n, cx)))
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn plan_custom_path(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    best: *mut pg_sys::CustomPath,
    tlist: *mut pg_sys::List,
    clauses: *mut pg_sys::List,
    custom_plans: *mut pg_sys::List,
) -> *mut pg_sys::Plan {
    let op = match_operators().expect("planned with the operator");
    // SAFETY: the planner's arguments; a CustomScan node made as makeNode makes it.
    unsafe {
        let cs = pg_sys::palloc0(std::mem::size_of::<pg_sys::CustomScan>()).cast::<pg_sys::CustomScan>();
        (*cs).scan.plan.type_ = pg_sys::NodeTag::T_CustomScan;
        (*cs).scan.plan.targetlist = tlist;
        (*cs).scan.scanrelid = (*rel).relid;
        let all = PgList::<pg_sys::Node>::from_pg((*best).custom_private);
        let private = Private::from_list((*best).custom_private);
        let exprs = all.at(1).unwrap_or(std::ptr::null_mut());
        let leaves: Vec<*mut pg_sys::Node> = PgList::<pg_sys::Node>::from_pg(all.at(2).unwrap_or(std::ptr::null_mut()).cast()).ptrs().collect();
        // implied leaves (a whole top-level restriction that is one ==>) leave the quals, as ==>
        // did before (ruling R1): every row the engine returns satisfies them
        let mut implied: Vec<*mut pg_sys::Node> = private.tree.implied.iter().map(|&i| leaves[i as usize]).collect();
        let mut rest = PgList::<pg_sys::RestrictInfo>::new();
        for r in PgList::<pg_sys::RestrictInfo>::from_pg(clauses).ptrs() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if is_match(c, op) {
                if let Some(at) = implied.iter().position(|&l| pg_sys::equal(l.cast(), c.cast())) {
                    implied.remove(at);
                    continue;
                }
            }
            rest.push(r);
        }
        let mut quals = pg_sys::extract_actual_clauses(rest.into_pg(), false).cast::<pg_sys::Node>();
        // (quals with nothing a leaf can be — none left, or only clauses like `id > 3` — have
        // nothing to rewrite: no copy, no function lookup; Task 22's residual planning)
        if !leaves.is_empty() && holds_leaf_kind(quals, op) {
            let leaf_fn = super::leaf_function().expect("bitbm25.leaf exists with the extension");
            let mut used = vec![false; leaves.len()];
            for &i in &private.tree.implied {
                used[i as usize] = true;
            }
            quals = rewrite_leaves(quals, &leaves, used, private.scan_key, leaf_fn);
        }
        (*cs).scan.plan.qual = quals.cast();
        // the score options' expressions follow the tree's: setrefs fixes them as it does the
        // others, and the scan evaluates them with them, once per execution
        let mut private = private;
        let exprs = if private.scores.exprs.is_empty() {
            exprs
        } else {
            let mut l = PgList::<pg_sys::Node>::from_pg(pg_sys::list_copy(exprs.cast()));
            private.scores.base = l.len() as u16;
            for e in std::mem::take(&mut private.scores.exprs) {
                let c = std::ffi::CString::new(e).expect("nodeToString has no NUL");
                l.push(pg_sys::stringToNode(c.as_ptr()).cast());
            }
            l.into_pg().cast()
        };
        (*cs).custom_exprs = exprs.cast();
        // (a parallel scan fetches every row: its participants' index-only output is left for later)
        let index_only = if (*best).path.parallel_aware { None } else { index_only_output(root, rel, &private, tlist, quals, exprs.cast()) };
        if let Some((out, scan_tlist, exprs)) = index_only {
            private.index_only = out;
            (*cs).custom_scan_tlist = scan_tlist;
            (*cs).custom_exprs = exprs;
        }
        (*cs).custom_private = private.to_list();
        // bitmap sources: each BitmapHeapScan's bitmap qual (its index scans) is the child the
        // scan runs; the heap scan itself never runs (the scan fetches the candidates)
        let mut children = PgList::<pg_sys::Plan>::new();
        for c in PgList::<pg_sys::Plan>::from_pg(custom_plans).ptrs() {
            children.push((*c).lefttree);
        }
        (*cs).custom_plans = children.into_pg();
        let several = private.mode == Mode::Multi || !private.sources.is_empty();
        (*cs).methods = if several { &raw const MULTI_SCAN_METHODS } else { &raw const SCAN_METHODS };
        cs.cast()
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn create_state(cscan: *mut pg_sys::CustomScan) -> *mut pg_sys::Node {
    // SAFETY: a CustomScanState as Postgres expects one; the executor fills in the rest.
    unsafe {
        let s = pg_sys::palloc0(std::mem::size_of::<super::exec::ScanState>()).cast::<pg_sys::CustomScanState>();
        (*s).ss.ps.type_ = pg_sys::NodeTag::T_CustomScanState;
        (*s).methods = &raw const super::exec::EXEC_METHODS;
        // the heap AM fetches into buffer-heap slots; the default would be a virtual one
        // ponytail: heap tables only; another table AM would need its own slot callbacks
        // (index-only output, A6, the only plan with a custom_scan_tlist: values the scan puts
        // in a virtual slot, a fetched row's copied there)
        (*s).slotOps = if (*cscan).custom_scan_tlist.is_null() { &raw const pg_sys::TTSOpsBufferHeapTuple } else { &raw const pg_sys::TTSOpsVirtual };
        s.cast()
    }
}

/// The tree as EXPLAIN shows it: leaves by number, filters by column, residuals by their text.
fn predicate_text(p: &Private) -> String {
    let t = &p.tree;
    fn d(t: &Tree, p: &PlanPred) -> String {
        match p {
            PlanPred::And(v) => v.iter().map(|c| d(t, c)).collect::<Vec<_>>().join(" AND "),
            PlanPred::Or(v) => format!("({})", v.iter().map(|c| d(t, c)).collect::<Vec<_>>().join(" OR ")),
            PlanPred::DisMax(v) => format!("dis-max({})", v.iter().map(|c| d(t, c)).collect::<Vec<_>>().join(", ")),
            PlanPred::Not(c) => format!("NOT {}", d(t, c)),
            PlanPred::Leaf(i) => format!("Leaf {i}"),
            PlanPred::Absent(i) => format!("Leaf {i} (path not discovered yet)"),
            PlanPred::Filter { kind, col, .. } => format!("filter {kind:?} on column {col}"),
            PlanPred::Residual { clause, .. } => format!("residual {}", t.residuals[*clause as usize]),
            PlanPred::True => "true".into(),
            PlanPred::False => "false".into(),
        }
    }
    d(t, &t.pred)
}

#[pg_guard]
pub(crate) unsafe extern "C-unwind" fn explain(node: *mut pg_sys::CustomScanState, _ancestors: *mut pg_sys::List, es: *mut pg_sys::ExplainState) {
    // SAFETY: our scan's plan node.
    unsafe {
        let cs = (*node).ss.ps.plan.cast::<pg_sys::CustomScan>();
        let p = Private::from_list((*cs).custom_private);
        let text = |label: &CStr, v: String| {
            let v = CString::new(v.replace('\0', " ")).unwrap();
            pg_sys::ExplainPropertyText(label.as_ptr(), v.as_ptr(), es);
        };
        let several = p.mode == Mode::Multi || !p.sources.is_empty();
        if !several {
            text(c"Index", name_of(p.index));
        }
        if p.mode == Mode::Matcher {
            text(c"Mode", "matcher".into());
        }
        if several {
            use crate::scan::multi::{Form, Source};
            let all: Vec<pg_sys::Oid> = std::iter::once(p.index).chain(p.sources.iter().copied()).collect();
            let mut names: Vec<String> = all.iter().map(|&o| name_of(o)).collect();
            let mut each: Vec<String> = all
                .iter()
                .enumerate()
                .map(|(k, _)| {
                    let leaves: Vec<String> = p.tree.leaves.iter().enumerate().filter(|(_, l)| l.source as usize == k).map(|(i, _)| i.to_string()).collect();
                    let filters = crate::scan::multi::has_filter_of(&p.tree.pred, k as u8);
                    let what = match (leaves.is_empty(), filters) {
                        (false, false) => format!("leaves {}", leaves.join(", ")),
                        (false, true) => format!("leaves {}; filters", leaves.join(", ")),
                        _ => "filters".to_string(),
                    };
                    format!("{} ({what})", names[k])
                })
                .collect();
            for s in p.multi.iter().flat_map(|m| &m.sources) {
                if let Source::Bitmap { text: t, indexes, .. } = s {
                    let name = indexes.iter().map(|&o| name_of(o)).collect::<Vec<_>>().join(", ");
                    each.push(format!("{name} (bitmap: {t})"));
                    names.push(name);
                }
            }
            if (*es).format == pg_sys::ExplainFormat::EXPLAIN_FORMAT_TEXT {
                for e in each {
                    text(c"Source", e);
                }
            } else {
                let mut l = PgList::<std::ffi::c_char>::new();
                for e in each {
                    l.push(pg_sys::pstrdup(CString::new(e.replace('\0', " ")).unwrap().as_ptr()));
                }
                pg_sys::ExplainPropertyList(c"Sources".as_ptr(), l.into_pg(), es);
            }
            if let Some(m) = &p.multi {
                match &m.form {
                    Form::Intersect { driving } => {
                        text(c"Combine", "intersect".into());
                        text(c"Driving", driving.iter().map(|&k| names[k as usize].clone()).collect::<Vec<_>>().join(", "));
                        let probed = m.probed(&p.tree);
                        if !probed.is_empty() {
                            text(c"Probed", probed.iter().map(|&k| names[k as usize].clone()).collect::<Vec<_>>().join(", "));
                        }
                    }
                    Form::Union => text(c"Combine", "union".into()),
                }
            }
            if (*es).analyze {
                let inner = (*node.cast::<super::exec::ScanState>()).inner;
                if !inner.is_null() {
                    if let Some((read, probes, pages)) = super::exec::multi_counts(&*inner) {
                        text(c"Rows Read", read.iter().map(|(k, n)| format!("{} {n}", names[*k as usize])).collect::<Vec<_>>().join(", "));
                        pg_sys::ExplainPropertyInteger(c"Probes".as_ptr(), std::ptr::null(), probes as i64, es);
                        if !pages.is_empty() {
                            let one = |(e, l): (u64, u64)| format!("exact {e} pages, lossy {l} pages");
                            text(c"Bitmap", match pages.as_slice() {
                                [(_, e, l)] => one((*e, *l)),
                                _ => pages.iter().map(|(k, e, l)| format!("{}: {}", names[*k as usize], one((*e, *l)))).collect::<Vec<_>>().join("; "),
                            });
                        }
                    }
                }
            }
        }
        text(c"Predicate", predicate_text(&p));
        if !p.index_only.is_empty() {
            let heap = (*cs).scan.scanrelid;
            let rel = pg_sys::exec_rt_fetch(heap, (*node).ss.ps.state);
            let names: Vec<String> = p
                .index_only
                .iter()
                .map(|o| match o {
                    IndexOut::Column { attno, .. } => {
                        let n = pg_sys::get_attname((*rel).relid, *attno, false);
                        std::ffi::CStr::from_ptr(n).to_string_lossy().into_owned()
                    }
                    IndexOut::Tid => "ctid".into(),
                })
                .collect();
            text(c"Output From Index", names.join(", "));
        }
        if !p.keys.is_empty() {
            text(c"Sort Keys", p.key_names.join(", "));
        }
        if p.k > 0 {
            pg_sys::ExplainPropertyInteger(c"Limit Hint".as_ptr(), std::ptr::null(), p.k, es);
        }
        if p.k_hint > 0 {
            pg_sys::ExplainPropertyInteger(c"Join Limit Hint".as_ptr(), std::ptr::null(), p.k_hint, es);
        }
        let unpushed = residual_reasons(&p.tree);
        if !unpushed.is_empty() {
            let mut l = PgList::<std::ffi::c_char>::new();
            for (t, rule) in unpushed {
                l.push(pg_sys::pstrdup(CString::new(format!("{t} ({})", rule.message()).replace('\0', " ")).unwrap().as_ptr()));
            }
            pg_sys::ExplainPropertyList(c"Not Pushed Down".as_ptr(), l.into_pg(), es);
        }
        if !p.agg_note.is_empty() {
            text(c"Aggregate Not Pushed Down", p.agg_note);
        }
        // decided as the scan starts (C3), so shown once it ran
        if (*es).analyze && super::exec::global_statistics(node) {
            text(c"Partition Statistics", "global".into());
        }
        // an aggregate that wrote temporary files, as `show_hashagg_info` shows one
        if let Some(s) = (*es).analyze.then(|| super::count::spill_of(node)).flatten() {
            let (memory, disk) = (s.memory.div_ceil(1024), s.disk.div_ceil(1024));
            if (*es).format == pg_sys::ExplainFormat::EXPLAIN_FORMAT_TEXT {
                text(c"Batches", format!("{}  Memory Usage: {memory}kB  Disk Usage: {disk}kB", s.batches));
            } else {
                let int = |label: &CStr, unit: *const std::ffi::c_char, v: u64| pg_sys::ExplainPropertyInteger(label.as_ptr(), unit, v as i64, es);
                int(c"Batches", std::ptr::null(), s.batches);
                int(c"Peak Memory Usage", c"kB".as_ptr(), memory);
                int(c"Disk Usage", c"kB".as_ptr(), disk);
            }
        }
        // the counters, under ANALYZE on an instrumented node (A4)
        if (*es).analyze {
            if let Some((c, heap, indexes)) = super::exec::counters_of(node).or_else(|| super::count::counters_of(node)) {
                super::exec::explain_counters(es, &c, heap, p.parent, &indexes);
                if super::exec::worker_counters_missing(node) {
                    pg_sys::ExplainPropertyText(c"Worker Engine Counters".as_ptr(), c"not collected".as_ptr(), es);
                }
                if let Some(complete) = super::exec::pending_accounting(node) {
                    let v = if complete { c"complete" } else { c"incomplete" };
                    pg_sys::ExplainPropertyText(c"Pending Accounting".as_ptr(), v.as_ptr(), es);
                }
            }
        }
    }
}

thread_local! {
    /// The last tree the planner built in this backend (tests: `bitbm25.test_tree`).
    pub(crate) static LAST_TREE: std::cell::RefCell<Option<Tree>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// The paths `set_rel_pathlist` added for the last relation it planned (tests).
    pub(crate) static LAST_PATHS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Every path made, as `LAST_PATHS` lists it (" partial" after a partial path's), with its
    /// startup and total costs (tests).
    pub(crate) static LAST_PATH_COSTS: std::cell::RefCell<Vec<(String, f64, f64)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The planner warnings given (tests).
    pub(crate) static WARNINGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A path as `LAST_PATHS` lists it: its methods' name, mode, order, and a multi plan's form.
#[cfg(any(test, feature = "pg_test"))]
fn path_text(p: &Private, ordered: bool) -> String {
    let several = p.mode == Mode::Multi || !p.sources.is_empty();
    let form = match &p.multi {
        Some(m) => match &m.form {
            crate::scan::multi::Form::Intersect { driving } => format!(" intersect {driving:?}"),
            crate::scan::multi::Form::Union => " union".into(),
        },
        None => String::new(),
    };
    format!("{} {:?}{}{form}", if several { "bitbm25 multi" } else { "bitbm25" }, p.mode, if ordered { " ordered" } else { "" })
}
