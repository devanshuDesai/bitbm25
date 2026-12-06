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

pub(crate) static mut PATH_METHODS: pg_sys::CustomPathMethods =
    pg_sys::CustomPathMethods { CustomName: c"bitbm25".as_ptr(), PlanCustomPath: Some(plan_custom_path), ReparameterizeCustomPathByChild: None };

pub(crate) static mut SCAN_METHODS: pg_sys::CustomScanMethods = pg_sys::CustomScanMethods { CustomName: c"bitbm25".as_ptr(), CreateCustomScanState: Some(create_state) };

/// Registers the scan's methods by name (plans are copied and read back by it), in `_PG_init`.
pub(crate) fn register() {
    // SAFETY: a static that lives as long as the backend.
    unsafe { pg_sys::RegisterCustomScanMethods(&raw const SCAN_METHODS) }
}

pub(crate) static ENABLE_MATCHER_SCAN: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);
pub(crate) static PLANNER_WARNINGS: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);
pub(crate) static DEBUG_TIMING: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(false);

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
    /// The `bitbm25.score` calls bound to this scan: their binding key, policy and variants.
    pub(crate) scores: super::variants::Scores,
    /// This scan's key, for `bitbm25.leaf(S, i)` in its quals.
    pub(crate) scan_key: i64,
    /// Why the statement's aggregates over this scan stay with Postgres (empty: they don't, or
    /// there are none), for EXPLAIN.
    pub(crate) agg_note: String,
    pub(crate) tree: Tree,
    /// Leaves on several indexes (Tasks 16-17): the other indexes, source 1 onward (`index` is
    /// source 0); empty for one index.
    pub(crate) sources: Vec<pg_sys::Oid>,
}

impl Private {
    pub(crate) fn ordered(&self) -> bool {
        !self.keys.is_empty()
    }

    pub(crate) fn score_used(&self) -> bool {
        !self.scores.is_empty()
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
        self.scores.encode(&mut o);
        o.extend_from_slice(&self.scan_key.to_le_bytes());
        o.extend_from_slice(&(self.agg_note.len() as u32).to_le_bytes());
        o.extend_from_slice(self.agg_note.as_bytes());
        o.extend_from_slice(&(self.sources.len() as u16).to_le_bytes());
        for s in &self.sources {
            o.extend_from_slice(&s.to_u32().to_le_bytes());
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
        let mode = if take(1)[0] == 1 { Mode::Matcher } else { Mode::Row };
        let n = u16::from_le_bytes(take(2).try_into().unwrap());
        let (mut keys, mut key_names) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let k = take(5);
            keys.push(if k[0] == 0 { SortKey::Score } else { SortKey::Column { col: u16::from_le_bytes([k[1], k[2]]), desc: k[3] != 0, nulls_first: k[4] != 0 } });
            let len = u32::from_le_bytes(take(4).try_into().unwrap()) as usize;
            key_names.push(String::from_utf8_lossy(take(len)).into_owned());
        }
        let k = i64::from_le_bytes(take(8).try_into().unwrap());
        let scores = super::variants::Scores::decode(&mut take);
        let scan_key = i64::from_le_bytes(take(8).try_into().unwrap());
        let len = u32::from_le_bytes(take(4).try_into().unwrap()) as usize;
        let agg_note = String::from_utf8_lossy(take(len)).into_owned();
        let ns = u16::from_le_bytes(take(2).try_into().unwrap());
        let sources = (0..ns).map(|_| pg_sys::Oid::from(u32::from_le_bytes(take(4).try_into().unwrap()))).collect();
        let tree = Tree::decode(&b[at..]);
        Private { index, mode, keys, key_names, k, scores, scan_key, agg_note, tree, sources }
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
            let c = PgList::<pg_sys::Node>::from_pg(l).get_ptr(0).expect("a Private").cast::<pg_sys::Const>();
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

fn name_of(oid: pg_sys::Oid) -> String {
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

pub(crate) fn warn(what: String) {
    if PLANNER_WARNINGS.get() {
        NOTICES.fetch_add(1, Relaxed);
        pgrx::notice!("bitbm25: {what}");
    }
}

/// The settings of `index`'s field that `left` searches: (analyzer, search analyzer, k1, b).
unsafe fn field_settings(index: *mut pg_sys::IndexOptInfo, left: *mut pg_sys::Node) -> (String, String, u64, u64) {
    // SAFETY: the planner's index info and a locked index.
    unsafe {
        let r = PgRelation::with_lock((*index).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
        let d = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
        let col = (0..(*index).nkeycolumns).find(|&c| pg_sys::match_index_to_operand(left, c, index)).map(|c| c as i16 + 1);
        match col.and_then(|c| d.base.fields.iter().find(|f| f.column == c)) {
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
unsafe fn choose_index(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry, op: MatchOps, lefts: &[*mut pg_sys::Node]) -> Vec<*mut pg_sys::IndexOptInfo> {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let am = crate::am::bitbm25_am();
        let all: Vec<*mut pg_sys::IndexOptInfo> = PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr().filter(|&i| (*i).relam == am).collect();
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
            return cover;
        }
        if covering.len() == 1 {
            return covering;
        }
        let filters = |i: *mut pg_sys::IndexOptInfo| {
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            let d = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
            count_filters(&crate::scan::pred::build(root, rel, i, &d, op, &[]).tree.pred)
        };
        vec![*covering.iter().max_by_key(|&&i| (filters(i), std::cmp::Reverse((*i).pages), std::cmp::Reverse((*i).indexoid.to_u32()))).unwrap()]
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

/// The hook's work for one base relation (called after any previous hook).
pub(crate) unsafe fn set_rel_pathlist(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry) {
    let Some(op) = match_operators() else { return };
    // SAFETY: the planner's structures for this relation, read as the planner leaves them.
    unsafe {
        if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION || (*rel).reloptkind != pg_sys::RelOptKind::RELOPT_BASEREL {
            return;
        }
        let found = || PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).iter_ptr().flat_map(|r| matches_in((*r).clause.cast(), op)).collect::<Vec<*mut pg_sys::Node>>();
        let mut leaves = found();
        // a ==> a join node or a filter may evaluate (query text from another relation or the
        // same row, any ==> in a join clause) is bound to its index first (ruling 26); the bound
        // ones are match_bound calls then, no longer leaves here
        if crate::scan::shape::bind_matches(root, rel, op, &leaves) > 0 {
            leaves = found();
        }
        // an ==> ANY in a join clause can't be bound (match_bound takes one query text)
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).iter_ptr() {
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
            join_only_paths(root, rel, rte, op);
            filter_only_paths(root, rel, rte, op);
            return;
        }
        // (the parent's own index is no index of its children's rows, and a partitioned table's
        // has no pages at all)
        if (*rte).inh {
            unsupported("==> on a partitioned table or an inheritance parent");
        }
        // (the scan would return every match, not the sample)
        if !(*rte).tablesample.is_null() {
            unsupported("==> with TABLESAMPLE");
        }
        if !(*(*root).parse).onConflict.is_null() {
            unsupported("==> in INSERT ... ON CONFLICT");
        }
        let lefts: Vec<*mut pg_sys::Node> = leaves.iter().filter_map(|&o| crate::scan::pred::match_args(o).map(|a| a.0)).collect();
        let t0 = DEBUG_TIMING.get().then(std::time::Instant::now);
        let mut marks: Vec<(&str, u128)> = Vec::new();
        let mut mark = |n: &'static str| {
            if let Some(t) = t0 {
                marks.push((n, t.elapsed().as_micros()));
            }
        };
        let cover = choose_index(root, rel, rte, op, &lefts);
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
            multi_path(root, rel, rte, &cover, built, scores);
            return;
        }
        let est = crate::scan::cost::estimate(root, rel, index, tree_restrictions(rel, &built.tree));
        mark("estimate");
        let base = Private { index: (*index).indexoid, mode: Mode::Row, keys: Vec::new(), key_names: Vec::new(), k: -1, scores, scan_key: next_key(), agg_note: String::new(), tree: built.tree.clone(), sources: Vec::new() };
        for (text, rule) in residual_reasons(&built.tree) {
            warn(format!("{text} is not pushed down: {}", rule.message()));
        }
        if built.tree.admits_every_row_given(desc.base.indexes_every_row) {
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
            if !(*rte).securityQuals.is_null() && (!(*index).indexprs.is_null() || !(*index).indpred.is_null()) {
                unsupported("a matcher scan over an expression or partial index under row-level security");
            }
            warn("the index can't narrow this query: a matcher scan tests every row".into());
            // until Task 15's formula: a seq scan's cost plus cpu_operator_cost x 100 per row
            let all = (*rel).tuples.max(1.0);
            let lateral = if (*rel).lateral_relids.is_null() { std::ptr::null_mut() } else { pg_sys::get_baserel_parampathinfo(root, rel, (*rel).lateral_relids) };
            add_path(rel, Private { mode: Mode::Matcher, ..base }, &built, std::ptr::null_mut(), all, (0.0, crate::scan::cost::matcher(rel)), lateral);
            return;
        }
        // a relation with lateral references: every path parameterized by at least them
        let lateral = if (*rel).lateral_relids.is_null() { std::ptr::null_mut() } else { pg_sys::get_baserel_parampathinfo(root, rel, (*rel).lateral_relids) };
        add_path(rel, base.clone(), &built, std::ptr::null_mut(), est.matches, crate::scan::cost::row_scan(&est, false), lateral);
        if let Some((keys, names, pathkeys)) = supported_pathkeys(root, rel, index, &desc) {
            let k = limit_hint(root, &pathkeys);
            if k < 0 && (*root).limit_tuples > 0.0 {
                warn("the LIMIT can't stop the scan early here (a join, a lock, DISTINCT or a partial order sits between them)".into());
            }
            add_path(rel, Private { keys, key_names: names, k: if lateral.is_null() { k } else { -1 }, ..base.clone() }, &built, pathkeys, est.matches, crate::scan::cost::row_scan(&est, true), lateral);
        }
        if joined {
            param_paths(root, rel, index, &desc, op, &Private { scores: param_scores, ..base.clone() });
        }
        mark("paths");
        if t0.is_some() {
            pgrx::notice!("bitbm25 planning (us): {}", marks.iter().map(|(n, t)| format!("{n} {t}")).collect::<Vec<_>>().join(", "));
        }
    }
}

/// Leaves on several indexes (Tasks 16-17): one matcher path whose sources are the cover's
/// indexes — each heap row searched under every source's index analysis and statistics, its
/// leaves' values from their sources and its score replayed over the whole tree; the quals decide
/// (no leaf is implied: every row comes back).
/// ponytail: the matcher (O(table)) is the one plan; streamed sources (intersect, union) and
/// bitmap sources are the plan's Tasks 16-19 proper.
unsafe fn multi_path(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, rte: *mut pg_sys::RangeTblEntry, cover: &[*mut pg_sys::IndexOptInfo], built: crate::scan::pred::Built, scores: super::variants::Scores) {
    // SAFETY: the planner's structures for this relation.
    unsafe {
        let names = || cover.iter().map(|&i| name_of((*i).indexoid)).collect::<Vec<_>>().join(", ");
        if !ENABLE_MATCHER_SCAN.get() {
            crate::diag::Diag::new("matcher-scan-disabled", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, "the matcher scan is turned off, and this query's ==> predicates need several bitbm25 indexes")
                .detail(format!("The ==> predicates on table {} are answered by {}; a query over several indexes runs as a matcher scan.", name_of((*rte).relid), names()))
                .hint("SET bitbm25.enable_matcher_scan = on, or create one bitbm25 index over every column the query searches: CREATE INDEX ON <table> USING bitbm25 (<col1>, <col2>, ...).")
                .raise();
        }
        // as the one-index matcher: index expressions would run on rows row-level security hides
        if !(*rte).securityQuals.is_null() && cover.iter().any(|&i| !(*i).indexprs.is_null() || !(*i).indpred.is_null()) {
            unsupported("a matcher scan over an expression or partial index under row-level security");
        }
        for (text, rule) in residual_reasons(&built.tree) {
            warn(format!("{text} is not pushed down: {}", rule.message()));
        }
        warn(format!("the ==> predicates need several bitbm25 indexes ({}): a matcher scan tests every row", names()));
        use crate::scan::shape::MultiForm;
        match crate::scan::shape::DEBUG_MULTI_INDEX.get() {
            MultiForm::Intersect => pgrx::notice!("bitbm25.debug_multi_index = intersect does not apply to this query; planning as auto"),
            MultiForm::Union => pgrx::notice!("bitbm25.debug_multi_index = union does not apply to this query; planning as auto"),
            MultiForm::Auto | MultiForm::Matcher => {}
        }
        let mut tree = built.tree.clone();
        tree.implied.clear();
        let private = Private { index: (*cover[0]).indexoid, mode: Mode::Matcher, keys: Vec::new(), key_names: Vec::new(), k: -1, scores, scan_key: next_key(), agg_note: String::new(), tree, sources: cover[1..].iter().map(|&i| (*i).indexoid).collect() };
        let all = (*rel).tuples.max(1.0);
        let lateral = if (*rel).lateral_relids.is_null() { std::ptr::null_mut() } else { pg_sys::get_baserel_parampathinfo(root, rel, (*rel).lateral_relids) };
        add_path(rel, private, &built, std::ptr::null_mut(), all, (0.0, crate::scan::cost::matcher(rel) * cover.len() as f64), lateral);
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
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).iter_ptr() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if tag(c) != pg_sys::NodeTag::T_FuncExpr || !mb.contains(&(*c.cast::<pg_sys::FuncExpr>()).funcid) {
                continue;
            }
            match PgList::<pg_sys::Node>::from_pg((*c.cast::<pg_sys::FuncExpr>()).args).get_ptr(2) {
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
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).joininfo).iter_ptr() {
            let c = (*r).clause.cast::<pg_sys::Node>();
            if tag(c) != pg_sys::NodeTag::T_FuncExpr || !mb.contains(&(*c.cast::<pg_sys::FuncExpr>()).funcid) {
                continue;
            }
            let ix = PgList::<pg_sys::Node>::from_pg((*c.cast::<pg_sys::FuncExpr>()).args).get_ptr(2).unwrap();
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
            let extra: Vec<*mut pg_sys::RestrictInfo> = PgList::<pg_sys::RestrictInfo>::from_pg((*ppi).ppi_clauses).iter_ptr().collect();
            let built = crate::scan::pred::build(root, rel, index, desc, op, &extra);
            if built.tree.admits_every_row_given(desc.base.indexes_every_row) {
                continue;
            }
            let est = crate::scan::cost::estimate(root, rel, index, tree_restrictions(rel, &built.tree));
            let private = Private { scan_key: next_key(), tree: built.tree.clone(), ..base.clone() };
            add_path(rel, private.clone(), &built, std::ptr::null_mut(), est.matches, crate::scan::cost::row_scan(&est, false), ppi);
            if let Some((keys, names, pathkeys)) = supported_pathkeys(root, rel, index, desc) {
                add_path(rel, Private { keys, key_names: names, k: -1, ..private }, &built, pathkeys, est.matches, crate::scan::cost::row_scan(&est, true), ppi);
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
            .iter_ptr()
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
        let base = Private { index: (*index).indexoid, mode: Mode::Row, keys: Vec::new(), key_names: Vec::new(), k: -1, scores, scan_key: next_key(), agg_note: String::new(), tree: built.tree, sources: Vec::new() };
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
        for i in PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr() {
            if (*i).relam != am || !((*i).indpred.is_null() || (*i).predOK) {
                continue;
            }
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            if crate::options::is_retired(&r) {
                continue;
            }
            let desc = crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r));
            if desc.base.columns.is_empty() && desc.paths.is_empty() {
                continue;
            }
            let built = crate::scan::pred::build(root, rel, i, &desc, op, &[]);
            if count_filters(&built.tree.pred) == 0 || !built.tree.pred.candidate(&Default::default(), &Default::default()).narrows() {
                continue;
            }
            (*(*root).glob).relationOids = pg_sys::lappend_oid((*(*root).glob).relationOids, (*i).indexoid);
            let est = crate::scan::cost::estimate(root, rel, i, tree_restrictions(rel, &built.tree));
            // (no score binding: with no ==> a score would be 0 or an error depending on the plan)
            let base = Private { index: (*i).indexoid, mode: Mode::Row, keys: Vec::new(), key_names: Vec::new(), k: -1, scores: Default::default(), scan_key: next_key(), agg_note: String::new(), tree: built.tree.clone(), sources: Vec::new() };
            add_path(rel, base.clone(), &built, std::ptr::null_mut(), est.matches, crate::scan::cost::row_scan(&est, false), std::ptr::null_mut());
            if let Some((keys, names, pathkeys)) = supported_pathkeys(root, rel, i, &desc) {
                let k = limit_hint(root, &pathkeys);
                add_path(rel, Private { keys, key_names: names, k, ..base }, &built, pathkeys, est.matches, crate::scan::cost::row_scan(&est, true), std::ptr::null_mut());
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
        for (r, p) in all.iter_ptr().zip(top) {
            if !matches!(p, PlanPred::Residual { .. }) {
                kept.push(r);
            }
        }
        kept.into_pg()
    }
}

/// Adds one of our paths: `private`, then the tree's expressions, then its leaves' `==>`
/// expressions (for the qual rewrite) in `custom_private`.
unsafe fn add_path(rel: *mut pg_sys::RelOptInfo, private: Private, built: &crate::scan::pred::Built, pathkeys: *mut pg_sys::List, rows: f64, (startup, total): (f64, f64), param: *mut pg_sys::ParamPathInfo) {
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
        (*p).custom_private = l.into_pg();
        (*p).methods = &raw const PATH_METHODS;
        pg_sys::add_path(rel, p.cast());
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

/// Whether `e` is `bitbm25.score(<rel>.ctid)` or its bound form.
pub(crate) unsafe fn is_score_of(e: *mut pg_sys::Node, rel: *mut pg_sys::RelOptInfo) -> bool {
    // SAFETY: planner nodes.
    unsafe {
        if e.is_null() || tag(e) != pg_sys::NodeTag::T_FuncExpr {
            return false;
        }
        let f = (*e.cast::<pg_sys::FuncExpr>()).funcid;
        if Some(f) != super::score_function() && Some(f) != super::score_bound_function() {
            return false;
        }
        let args = PgList::<pg_sys::Node>::from_pg((*e.cast::<pg_sys::FuncExpr>()).args);
        args.get_ptr(0).is_some_and(|a| {
            tag(a) == pg_sys::NodeTag::T_Var
                && (*a.cast::<pg_sys::Var>()).varno as u32 == (*rel).relid
                && (*a.cast::<pg_sys::Var>()).varlevelsup == 0
                && (*a.cast::<pg_sys::Var>()).varattno == pg_sys::SelfItemPointerAttributeNumber as i16
        })
    }
}

/// The prefix of the query's sort keys this scan supplies (at most 3): score descending, or a
/// covered scalar column in its default btree order and NULL placement (keyword only under the
/// C or POSIX collation). None when it supplies no key.
unsafe fn supported_pathkeys(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, desc: &crate::descriptor::Descriptor) -> Option<(Vec<SortKey>, Vec<String>, *mut pg_sys::List)> {
    // SAFETY: the planner's query pathkeys and their equivalence classes.
    unsafe {
        let (mut keys, mut names, mut pks) = (Vec::new(), Vec::new(), PgList::<pg_sys::PathKey>::new());
        for pk in PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).iter_ptr().take(3) {
            let ec = (*pk).pk_eclass;
            let mut found = None;
            for m in PgList::<pg_sys::EquivalenceMember>::from_pg((*ec).ec_members).iter_ptr() {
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
unsafe fn bind_scores(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, tree: &Tree, desc: &crate::descriptor::Descriptor) -> super::variants::Scores {
    use super::variants::{Opt, Scores, Variant};
    let (Some(score), Some(bound)) = (super::score_function(), super::score_bound_function()) else { return Scores::default() };
    /// Part B's other functions, looked up when a call on the relation's ctid isn't a score.
    #[derive(Clone, Copy)]
    struct Others {
        options: Option<pg_sys::Oid>,
        variant: Option<pg_sys::Oid>,
        max: Option<pg_sys::Oid>,
        max_bound: Option<pg_sys::Oid>,
        explain: Option<pg_sys::Oid>,
        explain_bound: Option<pg_sys::Oid>,
    }
    struct Cx<'a> {
        rel: *mut pg_sys::RelOptInfo,
        score: pg_sys::Oid,
        bound: pg_sys::Oid,
        others: Option<Others>,
        tree: &'a Tree,
        desc: &'a crate::descriptor::Descriptor,
        /// The one `k1` and `b` every scored field has (NaN: they differ, or a jsonb path or
        /// another index scores), found for the first call with options.
        own: Option<(f32, f32)>,
        scores: Scores,
        /// The `explain_score_bound` calls bound in this pass: their V is set once every policy
        /// is known.
        explains: Vec<*mut pg_sys::FuncExpr>,
        rebind: bool,
    }
    impl Cx<'_> {
        fn own(&mut self) -> (f32, f32) {
            let (tree, desc) = (self.tree, self.desc);
            *self.own.get_or_insert_with(|| {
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
            })
        }
        fn key(&mut self) -> i64 {
            if self.scores.keys.is_empty() {
                self.scores.keys.push(next_key());
            }
            self.scores.keys[0]
        }
        /// Rewrites `f` in place as `func(tid, K[, V])`.
        unsafe fn rebind(&mut self, f: *mut pg_sys::FuncExpr, func: pg_sys::Oid, v: Option<i32>) {
            let k = self.key();
            // SAFETY: a planner FuncExpr whose first argument is the relation's ctid.
            unsafe {
                let tid = PgList::<pg_sys::Node>::from_pg((*f).args).get_ptr(0).expect("a tid argument");
                let mut args = PgList::<pg_sys::Node>::new();
                args.push(tid);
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
            let opt = |i: usize| unsafe { option_node(i, args.get_ptr(i + 1).unwrap_or(std::ptr::null_mut())) };
            let num = |i: usize, own: f32| match opt(i) {
                Opt::Null => Opt::Null,
                Opt::Param(p) => Opt::Param(p),
                Opt::Value(d) => {
                    let v = real(d);
                    check_domain(super::variants::NAMES[i], v);
                    if v == own { Opt::Null } else { Opt::Value(v) }
                }
            };
            let list = |i: usize| match opt(i) {
                Opt::Null => Opt::Null,
                Opt::Param(p) => Opt::Param(p),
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
            if o.is_some_and(|o| ![o.options, o.variant, o.max, o.max_bound, o.explain, o.explain_bound].contains(&Some(func))) {
                // not ours: the calls in its arguments
                for g in ctid_calls(&[f.cast()], c.rel, true) {
                    visit(c, g);
                }
                return;
            }
            if func == c.bound || o.is_some_and(|o| is(o.variant) || is(o.max_bound) || is(o.explain_bound)) {
                // bound before: planning the relation again keeps its K and what it bound
                if let Some(k) = PgList::<pg_sys::Node>::from_pg((*f).args).get_ptr(1) {
                    let k = (*k.cast::<pg_sys::Const>()).constvalue.value() as i64;
                    if c.scores.keys.is_empty() {
                        c.scores = super::variants::recall(k).unwrap_or_else(|| Scores { keys: vec![k], ..Default::default() });
                    }
                }
                if o.is_some_and(|o| is(o.max_bound)) {
                    c.scores.max = true;
                }
                if o.is_some_and(|o| is(o.explain_bound)) {
                    c.scores.explain = true;
                }
            } else if !c.rebind {
            } else if func == c.score {
                if !c.scores.policies.contains(&Variant::default()) {
                    c.scores.policies.push(Variant::default());
                }
                c.rebind(f, c.bound, None);
            } else if let Some(o) = o.filter(|o| is(o.options)) {
                let v = c.options(f);
                let p = v.policy();
                if !c.scores.policies.contains(&p) {
                    c.scores.policies.push(p.clone());
                }
                if v == Variant::default() || (v.k1 == Opt::Null && v.b == Opt::Null && p.drives()) {
                    c.rebind(f, c.bound, None);
                } else {
                    let i = c.scores.variant(v);
                    c.rebind(f, o.variant.expect("score_variant_bound exists with the extension"), Some(i));
                }
            } else if let Some(o) = o.filter(|o| is(o.max)) {
                c.scores.max = true;
                c.rebind(f, o.max_bound.expect("max_score_bound exists with the extension"), None);
            } else if let Some(o) = o.filter(|o| is(o.explain)) {
                c.scores.explain = true;
                c.rebind(f, o.explain_bound.expect("explain_score_bound exists with the extension"), Some(-1));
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
        for ec in PgList::<pg_sys::EquivalenceClass>::from_pg((*root).eq_classes).iter_ptr() {
            for m in PgList::<pg_sys::EquivalenceMember>::from_pg((*ec).ec_members).iter_ptr() {
                lists.push((*m).em_expr.cast());
            }
        }
        for a in PgList::<pg_sys::AppendRelInfo>::from_pg((*root).append_rel_list).iter_ptr() {
            lists.push((*a).translated_vars.cast());
        }
        for ph in PgList::<pg_sys::PlaceHolderInfo>::from_pg((*root).placeholder_list).iter_ptr() {
            lists.push((*ph).ph_var.cast());
        }
        let calls = ctid_calls(&lists, rel, false);
        if calls.is_empty() {
            return Scores::default();
        }
        // first an existing binding (planning the relation again keeps its K), then bind the rest
        let mut cx = Cx { rel, score, bound, others: None, tree, desc, own: None, scores: Scores::default(), explains: Vec::new(), rebind: false };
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
                let c = PgList::<pg_sys::Node>::from_pg((*f).args).get_ptr(2).expect("a variant argument").cast::<pg_sys::Const>();
                (*c).constvalue = pg_sys::Datum::from(v);
            }
        }
        if scores.needs_execution() {
            super::variants::remember(&scores); // a plain binding needs nothing recalled
        }
        scores
    }
}

/// `rel`'s ctid calls under `nodes` (each node itself too, unless `inside`), in the walker's
/// order, not looking inside one. The walk runs unguarded inside one guard: pgrx's guard on each
/// `pg_sys` call (a sigsetjmp) and on each `#[pg_guard]` callback, twice per node, cost every
/// `==>` statement's planning more than the walk itself (B10's planning gate). Nothing in the walk
/// raises or unwinds (it reads nodes and pushes pointers); an ERROR the walker raises (stack
/// depth) longjmps over its plain frames to the guard, which panics here.
unsafe fn ctid_calls(nodes: &[*mut pg_sys::Node], rel: *mut pg_sys::RelOptInfo, inside: bool) -> Vec<*mut pg_sys::FuncExpr> {
    struct Found {
        rel: *mut pg_sys::RelOptInfo,
        calls: Vec<*mut pg_sys::FuncExpr>,
    }
    unsafe extern "C-unwind" {
        /// pgrx's binding of it guards each call; this one doesn't.
        #[link_name = "expression_tree_walker_impl"]
        fn walker(node: *mut pg_sys::Node, walker: pg_sys::tree_walker_callback, context: *mut c_void) -> bool;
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
            if is_ctid_call(node, f.rel) {
                f.calls.push(node.cast());
                return false;
            }
            walker(node, Some(find), cx)
        }
    }
    let mut found = Found { rel, calls: Vec::new() };
    let cx = (&raw mut found).cast::<c_void>();
    // SAFETY: planner nodes, read only.
    unsafe {
        pg_sys::ffi::pg_guard_ffi_boundary(|| {
            for &n in nodes {
                if inside {
                    walker(n, Some(find), cx);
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
    // SAFETY: planner nodes; a List's `elements` holds `length` cells.
    unsafe {
        if n.is_null() || tag(n) != pg_sys::NodeTag::T_FuncExpr {
            return false;
        }
        let args = (*n.cast::<pg_sys::FuncExpr>()).args;
        if args.is_null() || (*args).length < 1 {
            return false;
        }
        let a = (*(*args).elements).ptr_value.cast::<pg_sys::Node>();
        !a.is_null()
            && tag(a) == pg_sys::NodeTag::T_Var
            && (*a.cast::<pg_sys::Var>()).varno as u32 == (*rel).relid
            && (*a.cast::<pg_sys::Var>()).varlevelsup == 0
            && (*a.cast::<pg_sys::Var>()).varattno == pg_sys::SelfItemPointerAttributeNumber as i16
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

/// Raises the REINDEX error if the index's options were changed since it was built.
fn check_built_with(index: pg_sys::Oid) {
    // SAFETY: the planner holds a lock on the indexes it considers.
    let rel = unsafe { PgRelation::with_lock(index, pg_sys::NoLock as pg_sys::LOCKMODE) };
    let meta = crate::page::meta::read_meta(&rel);
    // per backend, the catalog's definition is checked once for each content of the index's options
    // (index and per-column) and descriptor: a change to either is a new key, so ALTER INDEX is
    // always checked; planning a query again pays a hash, not a descriptor built from the catalog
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
        let l = (*r).rd_locator;
        (l.relNumber.to_u32(), meta.incarnation, meta.schema.chain_id, h.finish())
    };
    thread_local! {
        static CHECKED: std::cell::RefCell<std::collections::HashSet<(u32, u64, u64, u64)>> = std::cell::RefCell::new(Default::default());
    }
    if CHECKED.with(|c| c.borrow().contains(&key)) {
        return;
    }
    let stored = crate::descriptor::read_descriptor(&rel, &meta);
    let now = crate::descriptor::BaseDescriptor::from_catalog(&rel);
    if now.fingerprint() == stored.base.fingerprint() {
        CHECKED.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() > 4096 {
                c.clear();
            }
            c.insert(key);
        });
    }
    if now.fingerprint() != stored.base.fingerprint() {
        crate::diag::Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, "run REINDEX after changing k1, b or analysis options")
            .detail(crate::descriptor::difference(&stored.base, &now))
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

#[pg_guard]
unsafe extern "C-unwind" fn plan_custom_path(
    _root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    best: *mut pg_sys::CustomPath,
    tlist: *mut pg_sys::List,
    clauses: *mut pg_sys::List,
    _custom_plans: *mut pg_sys::List,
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
        let exprs = all.get_ptr(1).unwrap_or(std::ptr::null_mut());
        let leaves: Vec<*mut pg_sys::Node> = PgList::<pg_sys::Node>::from_pg(all.get_ptr(2).unwrap_or(std::ptr::null_mut()).cast()).iter_ptr().collect();
        // implied leaves (a whole top-level restriction that is one ==>) leave the quals, as ==>
        // did before (ruling R1): every row the engine returns satisfies them
        let mut implied: Vec<*mut pg_sys::Node> = private.tree.implied.iter().map(|&i| leaves[i as usize]).collect();
        let mut rest = PgList::<pg_sys::RestrictInfo>::new();
        for r in PgList::<pg_sys::RestrictInfo>::from_pg(clauses).iter_ptr() {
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
        (*cs).custom_exprs = exprs.cast();
        (*cs).custom_private = private.to_list();
        (*cs).methods = &raw const SCAN_METHODS;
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
        (*s).slotOps = &raw const pg_sys::TTSOpsBufferHeapTuple;
        let _ = cscan;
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
        text(c"Index", name_of(p.index));
        if p.mode == Mode::Matcher {
            text(c"Mode", "matcher".into());
        }
        if !p.sources.is_empty() {
            let all: Vec<pg_sys::Oid> = std::iter::once(p.index).chain(p.sources.iter().copied()).collect();
            let each = all.iter().enumerate().map(|(k, &o)| {
                let leaves: Vec<String> = p.tree.leaves.iter().enumerate().filter(|(_, l)| l.source as usize == k).map(|(i, _)| i.to_string()).collect();
                format!("{} (leaves {})", name_of(o), leaves.join(", "))
            });
            text(c"Sources", each.collect::<Vec<_>>().join(", "));
        }
        text(c"Predicate", predicate_text(&p));
        if !p.keys.is_empty() {
            text(c"Sort Keys", p.key_names.join(", "));
        }
        if p.k > 0 {
            pg_sys::ExplainPropertyInteger(c"Limit Hint".as_ptr(), std::ptr::null(), p.k, es);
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
    }
}

thread_local! {
    /// The last tree the planner built in this backend (tests: `bitbm25.test_tree`).
    pub(crate) static LAST_TREE: std::cell::RefCell<Option<Tree>> = const { std::cell::RefCell::new(None) };
}
