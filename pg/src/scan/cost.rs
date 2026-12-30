//! Selectivity and costs (plan Task 15): `==>`'s selectivity from the index's document
//! frequencies, cached per backend by (index, generation), and the costs of every bitbm25 path.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{FieldStats, Query};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};
use crate::scan::Elements;

/// `DEFAULT_TS_MATCH_SEL`'s value: a `==>` whose query isn't known at planning, or whose index
/// statistics the user may not see.
pub(crate) const DEFAULT_MATCH_SEL: f64 = 0.005;

/// Statistics read from an index's segments for estimates (for tests: a cache hit reads none).
pub(crate) static PART_OPENS: AtomicU64 = AtomicU64::new(0);

type Key = (u32, u32, u32, u64, u64); // relfilelocator, incarnation, generation

thread_local! {
    /// Per index state: its segments' count, and each (field, query text)'s matching fraction.
    static CACHE: RefCell<HashMap<Key, (u64, HashMap<(u16, String), (f64, f64)>)>> = RefCell::new(HashMap::new());
    /// Per `partition_by` index: its segments with their live rows, whose key bounds the
    /// estimate prunes by (spec §5).
    static SEGMENTS: RefCell<HashMap<Key, std::rc::Rc<Vec<(u64, bitbm25::Segment)>>>> = RefCell::new(HashMap::new());
}

/// Lets go of the estimate's segments of the index at `rel` (its locator) from any other
/// incarnation or generation: called as a view of the index opens at (`incarnation`,
/// `generation`), so the planner keeps no merged-away segment (its cache file mapped) past the
/// backend's next open of the index, as the view keeps none.
pub(crate) fn forget_segments(rel: (u32, u32, u32), incarnation: u64, generation: u64) {
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| (k.0, k.1, k.2) != rel || (k.3, k.4) == (incarnation, generation)));
}

/// Lets go of everything the estimates hold of the indexes that were stored at `gone`.
pub(crate) fn forget_indexes(gone: &std::collections::HashSet<(u32, u32, u32)>) {
    SEGMENTS.with(|c| c.borrow_mut().retain(|k, _| !gone.contains(&(k.0, k.1, k.2))));
    CACHE.with(|c| c.borrow_mut().retain(|k, _| !gone.contains(&(k.0, k.1, k.2))));
}

/// Tests: the storage the estimates hold anything under.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn storage_held() -> Vec<(u32, u32, u32)> {
    let mut out: Vec<_> = SEGMENTS.with(|c| c.borrow().keys().map(|k| (k.0, k.1, k.2)).collect());
    CACHE.with(|c| out.extend(c.borrow().keys().map(|k| (k.0, k.1, k.2))));
    out
}

/// Tests: the generations of the index `oid` whose segments the estimate holds.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn segments_cached(oid: pg_sys::Oid) -> Vec<u64> {
    // SAFETY: the test's own index, opened for its locator.
    let l = unsafe { (*PgRelation::open(oid).as_ptr()).rd_locator };
    let mut out: Vec<u64> = SEGMENTS.with(|c| c.borrow().keys().filter(|k| (k.0, k.1, k.2) == (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32())).map(|k| k.4).collect());
    out.sort_unstable();
    out
}

/// The fraction of a field's rows `q` matches, from its statistics, the terms independent (plan
/// answer (b)): Term df/N, And the product, Or 1 − Π(1 − p), Not 1 − p, a phrase as its AND (an
/// upper bound), a pattern the OR over the matching terms the statistics list.
pub(crate) fn fraction(q: &Query, f: &FieldStats, n: f64) -> f64 {
    let df = |t: &str| f.df.get(t).copied().unwrap_or(0) as f64 / n;
    let or = |ps: &mut dyn Iterator<Item = f64>| 1.0 - ps.fold(1.0, |acc, p| acc * (1.0 - p));
    let p = match q {
        Query::Term(t) => df(t),
        Query::Phrase(ts) => ts.iter().map(|t| df(t)).product(),
        Query::And(qs) => qs.iter().map(|q| fraction(q, f, n)).product(),
        Query::Or(qs) => or(&mut qs.iter().map(|q| fraction(q, f, n))),
        Query::Not(q) => 1.0 - fraction(q, f, n),
        Query::Boost(q, _) => fraction(q, f, n),
        // at least `min` of the kids' independent events; min 0: every row with a term, as all
        Query::AtLeast { min: 0, .. } => 1.0,
        Query::AtLeast { min, kids } => {
            let ps: Vec<f64> = kids
                .iter()
                .map(|k| {
                    interrupt();
                    fraction(k, f, n)
                })
                .collect();
            at_least(&ps, *min as usize)
        }
        // a pattern: what the statistics list for it is what the search expanded it to
        Query::Prefix(p) => or(&mut f.df.iter().filter(|(t, _)| t.starts_with(p.as_str())).map(|(_, &d)| d as f64 / n)),
        _ => or(&mut f.df.values().map(|&d| d as f64 / n)),
    };
    p.clamp(0.0, 1.0)
}

/// A query cancel or a backend's termination, at a safe point of a long planning loop (a no-op in
/// the plain unit tests, which run outside Postgres).
fn interrupt() {
    #[cfg(not(test))]
    pgrx::check_for_interrupts();
}

/// Above this many kid x min steps the exact recurrence gives way to the normal approximation:
/// an estimate needs no more, and a text of hundreds of thousands of items must plan quickly.
const AT_LEAST_EXACT_STEPS: usize = 65_536;

/// P(at least `min` of independent events with probabilities `ps`): exact while
/// `ps.len() x min` is at most `AT_LEAST_EXACT_STEPS`, else the normal approximation.
fn at_least(ps: &[f64], min: usize) -> f64 {
    match min {
        0 => 1.0,
        m if m > ps.len() => 0.0,
        m if ps.len().saturating_mul(m) <= AT_LEAST_EXACT_STEPS => at_least_exact(ps, m),
        m => at_least_normal(ps, m),
    }
}

/// The O(len x min) recurrence over "j matched so far" (capped at `min`).
fn at_least_exact(ps: &[f64], min: usize) -> f64 {
    let mut at = vec![0f64; min + 1]; // at[j]: P(j so far), at[min]: P(at least min)
    at[0] = 1.0;
    for &p in ps {
        interrupt();
        for j in (0..=min).rev() {
            let stay = if j == min { at[j] } else { at[j] * (1.0 - p) };
            at[j] = stay + if j > 0 { at[j - 1] * p } else { 0.0 };
        }
    }
    at[min]
}

/// The normal approximation to the Poisson-binomial: mean Σp, variance Σp(1 − p), P[X ≥ min]
/// with the continuity correction, clamped to [0, 1].
fn at_least_normal(ps: &[f64], min: usize) -> f64 {
    let (mean, var) = ps.iter().fold((0.0, 0.0), |(m, v), &p| (m + p, v + p * (1.0 - p)));
    if var <= 0.0 {
        return if mean + 0.5 >= min as f64 { 1.0 } else { 0.0 };
    }
    let z = (min as f64 - 0.5 - mean) / var.sqrt();
    (0.5 * erfc(z / std::f64::consts::SQRT_2)).clamp(0.0, 1.0)
}

/// The complementary error function (Numerical Recipes' `erfcc` Chebyshev fit: fractional error
/// below 1.2e-7 everywhere), enough for an estimate.
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -z * z - 1.26551223
        + t * (1.00002368 + t * (0.37409196 + t * (0.09678418 + t * (-0.18628806 + t * (0.27886807 + t * (-1.13520398 + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277))))))));
    let r = t * poly.exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

/// The postings `q` reads, as a fraction of the field's rows: every term's df/N, whatever
/// combines them (an AND of common terms matches few rows and reads many postings).
pub(crate) fn postings(q: &Query, f: &FieldStats, n: f64) -> f64 {
    let df = |t: &str| f.df.get(t).copied().unwrap_or(0) as f64 / n;
    match q {
        Query::Term(t) => df(t),
        Query::Phrase(ts) => ts.iter().map(|t| df(t)).sum(),
        Query::And(qs) | Query::Or(qs) => qs.iter().map(|q| postings(q, f, n)).sum(),
        Query::Not(q) | Query::Boost(q, _) => postings(q, f, n),
        Query::AtLeast { kids, .. } => kids
            .iter()
            .map(|q| {
                interrupt();
                postings(q, f, n)
            })
            .sum(),
        Query::Prefix(p) => f.df.iter().filter(|(t, _)| t.starts_with(p.as_str())).map(|(_, &d)| d as f64 / n).sum(),
        _ => f.df.values().map(|&d| d as f64 / n).sum(),
    }
}

/// The engine field `left` binds to in `index` (`bind_on`: a text key), if any.
unsafe fn field_of(index: *mut pg_sys::IndexOptInfo, desc: &crate::descriptor::Descriptor, left: *mut pg_sys::Node) -> Option<u16> {
    // SAFETY: the planner's index info.
    unsafe {
        let crate::scan::pred::KeyBind::Text(k) = crate::scan::pred::bind_on(index, left)? else { return None };
        desc.base.fields.iter().position(|f| f.column == k as i16 + 1).map(|f| f as u16)
    }
}

/// `==>`'s selectivity and postings fraction for `left ==> text` on `rel`, when an eligible
/// bitbm25 index holds `left`; None to use the default.
unsafe fn selectivity(rel: *mut pg_sys::RelOptInfo, left: *mut pg_sys::Node, text: &str) -> Option<(f64, f64)> {
    // SAFETY: the planner's structures for the relation.
    unsafe {
        let am = crate::am::bitbm25_am();
        for i in PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).ptrs() {
            if (*i).relam != am {
                continue;
            }
            let r = PgRelation::with_lock((*i).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
            if crate::options::is_retired(&r) {
                continue;
            }
            let meta = crate::page::meta::read_meta(&r);
            let desc = crate::descriptor::read_descriptor(&r, &meta);
            let Some(field) = field_of(i, &desc, left) else { continue };
            let l = (*r.as_ptr()).rd_locator;
            let key = (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, meta.generation);
            if let Some(p) = CACHE.with(|c| c.borrow().get(&key).and_then(|e| e.1.get(&(field, text.to_string())).copied())) {
                return Some(p);
            }
            // a miss: the segments' statistics for the query's terms (never the pending rows'
            // segment: pending rows count toward N, with no terms)
            let schema = crate::descriptor::engine_schema_of(&desc);
            let f = &schema.fields[field as usize];
            let Ok((q, _)) = crate::tinql::parse(f, text) else { return None };
            PART_OPENS.fetch_add(1, Relaxed);
            let (parts, segments) = crate::view::segment_parts(&r);
            let pred = bitbm25::Pred::Leaf { field, query: q.clone(), weight: bitbm25::Weighting::Bm25 };
            let st = bitbm25::Search::in_schema(schema.clone(), parts, pred).and_then(|s| s.stats()).ok()?;
            let fs = st.fields.get(&field).cloned().unwrap_or_default();
            let n = (fs.rows + meta.pending.rows) as f64;
            let p = if n < 1.0 { (0.0, 0.0) } else { (fraction(&q, &fs, n).clamp(1.0 / n, 1.0), postings(&q, &fs, n).max(1.0 / n)) };
            CACHE.with(|c| {
                let mut c = c.borrow_mut();
                c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2) || *k == key);
                c.entry(key).or_insert_with(|| (segments, HashMap::new())).1.insert((field, text.to_string()), p);
            });
            return Some(p);
        }
        None
    }
}

/// The table whose row-level security and privileges govern a scan of `heap` read through
/// `parent`, its topmost table ancestor (a partition or an inheritance child, `relation_root`;
/// InvalidOid: none): the parent, since Postgres checks a child scanned through its parent against
/// the parent's policies and grants alone, and a child's own only when the query names it (spec §4,
/// R19, R38). Every check of what
/// a scan, or a call bound to one, may show goes through here; a function that names an index
/// directly (`score_inspect`, `explain_query`, `inspect`) checks that index's own table, as
/// Postgres checks a partition named directly.
pub(crate) fn governing(heap: pg_sys::Oid, parent: pg_sys::Oid) -> pg_sys::Oid {
    if parent == pg_sys::InvalidOid { heap } else { parent }
}

/// Whether row-level security restricts the caller's rows of a scan of `heap` read through
/// `parent` (`governing`'s table), so the statistics of every row are hidden from it, as
/// `pg_stats` hides a table's (R38).
pub(crate) fn rls_restricts(heap: pg_sys::Oid, parent: pg_sys::Oid) -> bool {
    // SAFETY: a catalog check for the current user.
    unsafe { pg_sys::check_enable_rls(governing(heap, parent), pg_sys::InvalidOid, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 }
}

/// `may_see_stats` for a scan of `heap` read through its topmost table ancestor `parent`
/// (`governing`'s table), the parent's columns found by name (spec §4, R19).
pub(crate) unsafe fn may_see_stats_through(heap: pg_sys::Oid, parent: pg_sys::Oid, attnos: &[i16]) -> bool {
    // SAFETY: catalog checks for the current user.
    unsafe {
        let table = governing(heap, parent);
        if table == heap {
            return may_see_stats(heap, attnos);
        }
        may_see_stats(table, &attnos.iter().map(|&a| parent_attno(heap, table, a)).collect::<Vec<_>>())
    }
}

/// Column `attno` of table `child` as its parent `parent`'s column of the same name (a partition's
/// and an inheritance child's columns are their parent's, by name); 0 when there is none.
unsafe fn parent_attno(child: pg_sys::Oid, parent: pg_sys::Oid, attno: i16) -> i16 {
    // SAFETY: syscache lookups; the name is palloc'd.
    unsafe {
        if attno <= 0 {
            return 0;
        }
        let name = pg_sys::get_attname(child, attno, true);
        if name.is_null() {
            return 0;
        }
        pg_sys::get_attnum(parent, name).max(0)
    }
}

/// Whether the user may see statistics of table `heap`'s rows read through columns `attnos` (heap
/// attribute numbers), by `stats_visible`'s rule where no `PlannerInfo` is at hand (EXPLAIN's
/// engine counters, R19): row-level security not enabled for the user, and SELECT on the table or
/// on every column in `attnos` (none: the table). Its security quals, which a finished plan no
/// longer holds, need no test of their own: row-level security's are tested as such, and a
/// security-barrier view's hide nothing from a user who may read the columns directly.
pub(crate) unsafe fn may_see_stats(heap: pg_sys::Oid, attnos: &[i16]) -> bool {
    // SAFETY: catalog checks for the current user.
    unsafe {
        let user = pg_sys::GetUserId();
        if pg_sys::check_enable_rls(heap, user, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 {
            return false;
        }
        pg_sys::pg_class_aclcheck(heap, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK
            || (!attnos.is_empty() && attnos.iter().all(|&a| a > 0 && pg_sys::pg_attribute_aclcheck(heap, a, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK))
    }
}

/// Whether the planner may use statistics of `rel`'s rows for `left`: no security quals on it,
/// row-level security not enabled for the user, and SELECT on the table or on every column `left`
/// reads (Postgres's own rule for its statistics, examine_variable's `acl_ok`). A partition or an
/// inheritance child is read through its topmost table ancestor (`relation_root`, a flattened
/// UNION ALL's subquery above it being no table): no security quals on any ancestor, and that
/// table's row-level security and privileges, its columns found by name (spec §4).
unsafe fn stats_visible(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, relid: i32, left: *mut pg_sys::Node) -> bool {
    // SAFETY: the planner's expression.
    unsafe {
        stats_visible_attrs(root, rel, relid, || {
            let mut attrs: *mut pg_sys::Bitmapset = std::ptr::null_mut();
            pg_sys::pull_varattnos(left, relid as pg_sys::Index, &mut attrs);
            attrs
        })
    }
}

/// `stats_visible` for the heap columns `attrs` gives (`pull_varattnos`' numbering), asked only
/// when SELECT on the table isn't granted (as Postgres's `examine_variable` reads the columns only
/// then): a table-level grant, the usual case, pays for no walk.
unsafe fn stats_visible_attrs(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, relid: i32, attrs: impl FnOnce() -> *mut pg_sys::Bitmapset) -> bool {
    // SAFETY: the planner's range table and catalog checks.
    unsafe {
        let rte = *(*root).simple_rte_array.add(relid as usize);
        if rte.is_null() || (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION || crate::scan::plan::secured(root, rel) {
            return false;
        }
        let parent = crate::scan::plan::parent_oid(root, rel);
        let table = if parent == pg_sys::InvalidOid { (*rte).relid } else { parent };
        let user = if (*rel).userid != pg_sys::InvalidOid { (*rel).userid } else { pg_sys::GetUserId() };
        if pg_sys::check_enable_rls(table, user, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 {
            return false;
        }
        if pg_sys::pg_class_aclcheck(table, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK {
            return true;
        }
        let attrs = attrs();
        let mut col = -1;
        let mut any = false;
        loop {
            col = pg_sys::bms_next_member(attrs, col);
            if col < 0 {
                return any;
            }
            let attno = (col + pg_sys::FirstLowInvalidHeapAttributeNumber) as pg_sys::AttrNumber;
            let attno = if parent == pg_sys::InvalidOid { attno } else { parent_attno((*rte).relid, parent, attno) };
            if attno <= 0 || pg_sys::pg_attribute_aclcheck(table, attno, user, pg_sys::ACL_SELECT as pg_sys::AclMode) != pg_sys::AclResult::ACLCHECK_OK {
                return false;
            }
            any = true;
        }
    }
}

/// `bitbm25_match_sel(internal, oid, internal, int4)`: `==>`'s restriction selectivity.
pub(crate) unsafe fn match_sel(root: *mut pg_sys::PlannerInfo, args: *mut pg_sys::List, var_relid: i32) -> f64 {
    // SAFETY: the planner's arguments to a restriction estimator.
    unsafe { leaf_estimate(root, args, var_relid).0 }
}

/// A `==>`'s (selectivity, postings fraction); the default for both when the query isn't known
/// at planning or the user may not see the statistics.
unsafe fn leaf_estimate(root: *mut pg_sys::PlannerInfo, args: *mut pg_sys::List, var_relid: i32) -> (f64, f64) {
    const DEFAULT: (f64, f64) = (DEFAULT_MATCH_SEL, DEFAULT_MATCH_SEL);
    // SAFETY: the planner's arguments to a restriction estimator.
    unsafe {
        let a = PgList::<pg_sys::Node>::from_pg(args);
        let (Some(left), Some(right)) = (a.at(0), a.at(1)) else { return DEFAULT };
        let right = pg_sys::estimate_expression_value(root, right);
        if (*right).type_ != pg_sys::NodeTag::T_Const {
            return DEFAULT;
        }
        let c = right.cast::<pg_sys::Const>();
        if (*c).constisnull {
            return (0.0, 0.0);
        }
        let relids = pg_sys::pull_varnos(root, left);
        let mut relid = var_relid;
        if relid == 0 && pg_sys::bms_get_singleton_member(relids, &mut relid) == false {
            return DEFAULT;
        }
        if relid <= 0 || relid >= (*root).simple_rel_array_size {
            return DEFAULT;
        }
        let rel = *(*root).simple_rel_array.add(relid as usize);
        if rel.is_null() {
            return DEFAULT;
        }
        // the index's statistics only for a user who may see every row they count (as
        // examine_variable's acl_ok): else estimates would tell whether a term occurs in rows
        // row-level security or column privileges hide (the CVE-2017-7484 class)
        if !stats_visible(root, rel, relid, left) {
            return DEFAULT;
        }
        let text = <&str as FromDatum>::from_polymorphic_datum((*c).constvalue, false, pg_sys::TEXTOID).unwrap_or("");
        selectivity(rel, left, text).unwrap_or(DEFAULT)
    }
}

/// What the matches in an aggregate's FILTERs cost beside its scan: the postings of each
/// (document, query) of `matches` over `rel`'s rows.
pub(crate) unsafe fn filter_searches(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, matches: impl Iterator<Item = (*mut pg_sys::Node, *mut pg_sys::Node)>) -> f64 {
    matches
        .map(|(document, query)| {
            // SAFETY: the planner's relation and expressions of it.
            unsafe {
                let mut args = PgList::<pg_sys::Node>::new();
                args.push(document);
                args.push(query);
                let rows = (*rel).tuples;
                let postings = rows * leaf_estimate(root, args.into_pg(), (*rel).relid as i32).1;
                posting_blocks(postings, rows) * c_block() + postings * c_row()
            }
        })
        .sum()
}

/// The postings fraction the `==>`s under `node` read (0 without one).
unsafe fn node_postings(root: *mut pg_sys::PlannerInfo, relid: i32, node: *mut pg_sys::Node, ops: &crate::scan::MatchOps) -> f64 {
    // SAFETY: planner expression nodes, read by tag.
    unsafe {
        if node.is_null() {
            return 0.0;
        }
        match (*node).type_ {
            pg_sys::NodeTag::T_OpExpr if ops.0.contains(&(*node.cast::<pg_sys::OpExpr>()).opno) => leaf_estimate(root, (*node.cast::<pg_sys::OpExpr>()).args, relid).1,
            pg_sys::NodeTag::T_BoolExpr => PgList::<pg_sys::Node>::from_pg((*node.cast::<pg_sys::BoolExpr>()).args).ptrs().map(|a| node_postings(root, relid, a, ops)).sum(),
            _ => 0.0,
        }
    }
}

// The cost constants (spec §8, plan Task D4), in units of cpu_operator_cost. Calibrated on
// 2026-12-11 by open-search-bench's `bench.calibrate` over synthetic-500000 (500,000 rows, cached),
// release Postgres 18.7 at the wave gate's settings, on an arm64 laptop (10 cores, macOS 27.2): each
// run's time divided by the same run's milliseconds per cost unit (Postgres's seq and btree index
// scans against their EXPLAIN costs: 0.000507), then a non-negative least-squares fit per path on
// A4's EXPLAIN counters. Each constant comes from the path whose time it is: a block and a row of
// the search from the count (no heap, every page all-visible), a segment from the top 10 (an open
// and a bounded search), a probe from the multi scan probing a source, the matcher's row from the
// matcher. Ledger: piece-es-d's progress.md, "D4 Steps 2-4".
const C_SEGMENT_OPS: f64 = 1100.0;
const C_BLOCK_OPS: f64 = 12.0;
const C_ROW_OPS: f64 = 0.16;
const C_PROBE_OPS: f64 = 6000.0;
const C_MATCHER_ROW_OPS: f64 = 11000.0;

/// Opening a segment of the index's view for a search.
fn c_segment() -> f64 {
    // SAFETY: plain reads of the planner's cost GUCs.
    C_SEGMENT_OPS * unsafe { pg_sys::cpu_operator_cost }
}
/// Scoring or counting one 64-row block of postings (`posting_blocks`).
fn c_block() -> f64 {
    C_BLOCK_OPS * unsafe { pg_sys::cpu_operator_cost }
}
/// One posting of the search.
fn c_row() -> f64 {
    C_ROW_OPS * unsafe { pg_sys::cpu_operator_cost }
}

/// An analysis of a row's field and one Matcher run: a probed leaf's cost per candidate row, and
/// `match_bound`'s per call.
pub(crate) fn c_probe() -> f64 {
    C_PROBE_OPS * unsafe { pg_sys::cpu_operator_cost }
}

/// The 64-row blocks a search of `postings` postings over `rows` rows scores (the engine scores a
/// block once, whatever its rows): the blocks holding at least one, the postings spread at random
/// (`rows / 64` blocks, each missed with probability `(1 − postings / rows)^64`); at least one.
pub(crate) fn posting_blocks(postings: f64, rows: f64) -> f64 {
    let blocks = (rows / 64.0).ceil().max(1.0);
    let p = if rows > 0.0 { (postings / rows).clamp(0.0, 1.0) } else { 1.0 };
    (blocks * (1.0 - (1.0 - p).powi(64))).max(1.0)
}

/// A bitmap source's cost per row it returns, past its index paths' (`cost_bitmap_tree_node`):
/// the bitmap's iteration into ids and their merge with the other sources'. Calibrated (ruling
/// 23) on a cached 100,000-row table: `body ==> w AND author_id < X` counts ran faster by 0b's
/// search-then-filter than by the intersect from X = 2,000-3,000 (20-30% of the rows) for
/// 'history' (13% of the rows) and 'war' (7%); 50 puts both cost crossovers in that range (from
/// 0.111 to 0.158 a row did). It weighs the bitmap against heap pages priced as reads, so a
/// large bitmap loses to fetching more cached rows; piece 5 calibrates it with the rest.
pub(crate) fn c_bitmap_row() -> f64 {
    BITMAP_ROW_OPS * unsafe { pg_sys::cpu_operator_cost }
}
const BITMAP_ROW_OPS: f64 = 50.0;

/// The heap cost of `tuples` rows fetched in heap order from a table of `pages` pages, as Postgres
/// prices a bitmap heap scan (`compute_bitmap_pages`, `cost_bitmap_heap_scan`): Mackert and
/// Lohman's pages for one scan with no re-reads, each from random_page_cost down toward
/// seq_page_cost as the share of the table read grows.
pub(crate) fn heap_in_order(tuples: f64, pages: f64) -> f64 {
    // SAFETY: plain reads of the planner's cost GUCs.
    let (random, seq) = unsafe { (pg_sys::random_page_cost, pg_sys::seq_page_cost) };
    let t = pages.max(1.0);
    let fetched = (2.0 * t * tuples / (2.0 * t + tuples)).ceil().min(t);
    let per_page = if fetched >= 2.0 { random - (random - seq) * (fetched / t).sqrt() } else { random };
    fetched * per_page
}

/// The most rows an ordered scan's batch reads ahead (`exec::Batch`): the backend's share of the
/// buffer pool less the pins it holds (`LimitAdditionalPins`, which bounds a read stream's
/// look-ahead), so the pages read stay in shared buffers until their rows are fetched.
pub(crate) fn batch_cap() -> usize {
    let mut n = u32::MAX;
    // SAFETY: reads the backend's pin counts and the buffer pool's size.
    unsafe { pg_sys::LimitAdditionalPins(&mut n) };
    n as usize
}

/// The heap cost of `rows` rows fetched in batches, each batch in heap order (`heap_in_order`):
/// the first one row, each next batch twice the last, at most `cap`.
pub(crate) fn heap_batched(rows: f64, cap: f64, pages: f64) -> f64 {
    let cap = cap.max(1.0);
    let (mut left, mut b, mut cost) = (rows, 1.0, 0.0);
    while left > 0.0 && b < cap {
        let n = b.min(left);
        cost += heap_in_order(n, pages);
        left -= n;
        b = (b * 2.0).min(cap);
    }
    // the rest in batches of `cap` (the last one's share pro rata)
    cost + if left > 0.0 { left / cap * heap_in_order(cap, pages) } else { 0.0 }
}

/// The fraction of `rel`'s rows source `k`'s search returns (spec "Cost and choice"): intersect,
/// its top-level conjuncts' selectivity (`clauselist_selectivity`); union, the OR of its atoms
/// (each `==>` by its own selectivity, a filter by Postgres's default for an inequality); a bitmap
/// source, its bitmap's (`costs[k]`: `cost_bitmap_tree_node`'s cost and selectivity).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn source_selectivity(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, tree: &crate::scan::pred::Tree, leaf_exprs: &[*mut pg_sys::Node], k: u8, form: &crate::scan::multi::Form, sources: &[crate::scan::multi::Source], costs: &[(f64, f64)]) -> f64 {
    use crate::scan::multi::{self, Form, Source};
    use crate::scan::pred::PlanPred;
    // SAFETY: the planner's structures.
    unsafe {
        if let Source::Bitmap { .. } = &sources[k as usize] {
            return costs[k as usize].1;
        }
        match form {
            Form::Intersect { .. } => {
                let all = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
                let mut l = PgList::<pg_sys::RestrictInfo>::new();
                for (at, _) in multi::owned_conjuncts(tree, k, sources) {
                    if let Some(r) = all.at(at) {
                        l.push(r);
                    }
                }
                if l.is_empty() {
                    return 1.0;
                }
                pg_sys::clauselist_selectivity(root, l.into_pg(), (*rel).relid as i32, pg_sys::JoinType::JOIN_INNER, std::ptr::null_mut())
            }
            Form::Union => {
                let mut none = 1.0;
                if let PlanPred::Or(atoms) = multi::source_pred(tree, k, form, sources) {
                    for a in atoms {
                        let s = match a {
                            PlanPred::Leaf(i) | PlanPred::Absent(i) => match leaf_exprs.get(i as usize) {
                                Some(&e) => pg_sys::clause_selectivity(root, e, (*rel).relid as i32, pg_sys::JoinType::JOIN_INNER, std::ptr::null_mut()),
                                None => DEFAULT_MATCH_SEL,
                            },
                            _ => 1.0 / 3.0, // DEFAULT_INEQ_SEL
                        };
                        none *= 1.0 - s.clamp(0.0, 1.0);
                    }
                }
                1.0 - none
            }
        }
    }
}

/// (startup, total, rows) of a multi-source plan: each streamed source's search (its segments,
/// and the postings its leaves read), each bitmap read (its index paths' cost, `costs`, and
/// `c_bitmap_row()` per row), the candidates' heap fetches (counted once; in heap order unless
/// the plan is ordered), and each probed leaf's `c_probe()` per candidate;
/// candidates multiply the driving selectivities (intersect) or add them, capped at the table's
/// rows (union). Collected before the first row: startup = total. An ordered plan under LIMIT +
/// OFFSET `k` (`limit_hint`'s; -1 none) is priced as one index's ordered scan is (`row_scan`, M-1).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn multi_cost(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, tree: &crate::scan::pred::Tree, leaf_exprs: &[*mut pg_sys::Node], plan: &crate::scan::multi::MultiPlan, indexes: &[*mut pg_sys::IndexOptInfo], costs: &[(f64, f64)], ordered: bool, k: i64) -> (f64, f64, f64) {
    use crate::scan::multi::Form;
    // SAFETY: the planner's structures and cost GUCs.
    unsafe {
        let n = (*rel).tuples.max(1.0);
        let streamed = plan.streamed(tree);
        let mut search = 0.0;
        let mut sels = Vec::new();
        for &k in &streamed {
            let sel = source_selectivity(root, rel, tree, leaf_exprs, k, &plan.form, &plan.sources, costs);
            sels.push(sel);
            let index = indexes[k as usize];
            let frac: f64 = tree
                .leaves
                .iter()
                .enumerate()
                .filter(|(_, l)| l.source == k && l.in_tree)
                .filter_map(|(i, _)| leaf_exprs.get(i))
                .map(|&e| match (*e).type_ {
                    pg_sys::NodeTag::T_OpExpr => leaf_estimate(root, (*e.cast::<pg_sys::OpExpr>()).args, (*rel).relid as i32).1,
                    _ => DEFAULT_MATCH_SEL,
                })
                .sum();
            let postings = if frac > 0.0 { (n * frac).max(1.0) } else { n * sel };
            search += segments(index) * c_segment() + posting_blocks(postings, n) * c_block() + postings * c_row();
        }
        // each bitmap: its index paths, then its rows iterated into ids and merged
        for k in plan.bitmaps() {
            let (cost, sel) = costs[k as usize];
            search += cost + sel * n * c_bitmap_row();
            sels.push(sel);
        }
        let cand = match plan.form {
            Form::Intersect { .. } => n * sels.iter().product::<f64>(),
            Form::Union => (n * sels.iter().sum::<f64>()).min(n),
        }
        .max(1.0);
        let probed: usize = plan.probed(tree).iter().map(|&k| tree.leaves.iter().filter(|l| l.source == k && l.in_tree).count()).sum();
        if !ordered {
            // the candidates are fetched in heap order
            let total = search + heap_in_order(cand, (*rel).pages as f64) + cand * (pg_sys::cpu_tuple_cost + c_probe() * probed as f64);
            return (total, total, (*rel).rows.clamp(1.0, cand));
        }
        let rows = (*rel).rows.clamp(1.0, cand);
        let heap = |n: f64| pg_sys::index_pages_fetched(n, (*rel).pages, (*rel).pages as f64, root) * pg_sys::random_page_cost;
        // an ordered plan (Task 19) streams: its first row after one ranked pass of each stream;
        // reading its rows takes a pass per refill (the cursor's batch grows 8x from 10), and a
        // TA probes each row seen in the other streams. Under LIMIT + OFFSET k, as `row_scan`:
        // the run holds the passes, probes and heap of the candidates read for k rows to pass
        // the residual quals, the rows returned whole and the rejected ones prorated, scaled by
        // rows/k, so a Limit's share of them is whole
        let (read, share, fetched) = if k > 0 {
            // (both rounded as Postgres rounds rows: with no residual, read is k)
            let read = (k as f64 * cand.round_ties_even().max(1.0) / rows.round_ties_even().max(1.0)).min(cand);
            let returned = (k as f64).min(rows).min(read);
            (read, (k as f64 / rows).min(1.0), heap(read).min(heap(returned) + (read - returned).max(0.0) / cand * heap(cand)))
        } else {
            (cand, 1.0, heap(cand))
        };
        let passes = 1.0 + (read / 10.0).max(1.0).log(8.0).ceil();
        let ta = if matches!(plan.form, Form::Union) { read * c_probe() * tree.leaves.iter().filter(|l| l.in_tree).count() as f64 } else { 0.0 };
        (search, search + (search * (passes - 1.0) + fetched + read * c_probe() * probed as f64 + ta) / share + cand * pg_sys::cpu_tuple_cost, rows)
    }
}

/// The segments a search of `index` opens (the pending rows' too), from the per-generation cache.
unsafe fn segments(index: *mut pg_sys::IndexOptInfo) -> f64 {
    // SAFETY: the planner's index info, locked.
    unsafe {
        let r = PgRelation::with_lock((*index).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
        let meta = crate::page::meta::read_meta(&r);
        let l = (*r.as_ptr()).rd_locator;
        let key = (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, meta.generation);
        let cached = CACHE.with(|c| c.borrow().get(&key).map(|e| e.0));
        let n = cached.unwrap_or_else(|| {
            let n = crate::page::reread::from(&r, &meta, |meta| Ok(crate::page::manifest::try_read_manifest(&r, meta)?.segments.len() as u64));
            CACHE.with(|c| {
                let mut c = c.borrow_mut();
                c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2) || *k == key);
                c.entry(key).or_insert_with(|| (n, HashMap::new()));
            });
            n
        });
        (n as f64 + if meta.pending.rows > 0 { 1.0 } else { 0.0 }).max(1.0)
    }
}

/// What a scan of `rel` through `index` is expected to read.
pub(crate) struct Estimate {
    pub(crate) matches: f64,
    /// The relation's rows after every restriction (the residuals' too).
    pub(crate) rows: f64,
    pub(crate) segments: f64,
    /// The heap's pages, and the most rows an ordered scan's batch reads ahead (`batch_cap`).
    pub(crate) pages: f64,
    pub(crate) cap: f64,
    /// The heap's cost when the matches are fetched in heap order (`heap_in_order`).
    pub(crate) heap_in_order: f64,
    /// The postings the search reads, and their blocks: an index search's work.
    pub(crate) postings: f64,
    pub(crate) posting_blocks: f64,
    /// For `heap_random`: the planner, and the index's pages (competing with the heap for cache).
    root: *mut pg_sys::PlannerInfo,
    index_pages: f64,
}

/// The heap's cost when `rows` of the matches are fetched one by one in score or column order: as
/// Postgres prices an index scan's (`index_pages_fetched`, random reads).
fn heap_random(e: &Estimate, rows: f64) -> f64 {
    // SAFETY: the planner's root, during planning; a plain read of the GUC.
    unsafe { pg_sys::index_pages_fetched(rows, e.pages as pg_sys::BlockNumber, e.index_pages, e.root) * pg_sys::random_page_cost }
}

/// The heap an ordered scan of `e` reads for `rows` rows: its batches (`exec::Batch`) grow from
/// one row as its fetches read pages from storage, which random_page_cost prices them as doing
/// (priced as doubling a batch, `heap_batched`; each read doubles the next); at most
/// `heap_random` of the same rows: the batches fetch each row once, so they cost no more than
/// fetching the rows in the scan's order, and Postgres's count of those pages credits the pages
/// a later batch finds cached.
fn batched(e: &Estimate, rows: f64) -> f64 {
    heap_batched(rows, e.cap, e.pages).min(heap_random(e, rows))
}

/// With `partition_by`, the segments of `index` a search with these top-level filters on its key
/// columns reads (those the filters can't settle FALSE by their key bounds, as a search skips
/// the others: `Segment::filter_truth`), and their share of the segments' live rows. None, so
/// that nothing is pruned, when the user may not see the key columns' statistics
/// (`stats_visible`'s rule): the bounds are statistics of rows (R18).
unsafe fn matching(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, r: &PgRelation, meta: &crate::page::meta::Meta, key: Key, filters: &[bitbm25::Filter]) -> Option<(u64, f64)> {
    // SAFETY: the planner's structures for the relation and its index.
    unsafe {
        // the key columns' heap attributes (an expression's columns for an expression column)
        let desc = crate::descriptor::read_descriptor(r, meta);
        let (mut attrs, mut exprs): (*mut pg_sys::Bitmapset, _) = (std::ptr::null_mut(), PgList::<pg_sys::Node>::from_pg((*index).indexprs).ptrs().collect::<Vec<_>>().into_iter());
        let mut nth_expr = Vec::new();
        for c in 0..(*index).ncolumns as usize {
            let heap = *(*index).indexkeys.add(c);
            nth_expr.push(if heap == 0 { exprs.next() } else { None });
        }
        for &c in &desc.base.partition_by {
            let heap = *(*index).indexkeys.add(c as usize - 1);
            if heap != 0 {
                attrs = pg_sys::bms_add_member(attrs, heap - pg_sys::FirstLowInvalidHeapAttributeNumber);
            } else if let Some(Some(e)) = nth_expr.get(c as usize - 1) {
                pg_sys::pull_varattnos(*e, (*rel).relid, &mut attrs);
            }
        }
        if !stats_visible_attrs(root, rel, (*rel).relid as i32, || attrs) {
            return None;
        }
        let segs = SEGMENTS.with(|c| c.borrow().get(&key).cloned()).unwrap_or_else(|| {
            let segs = std::rc::Rc::new(crate::view::segment_rows(r));
            SEGMENTS.with(|c| {
                let mut c = c.borrow_mut();
                c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2));
                c.insert(key, segs.clone());
            });
            segs
        });
        let (mut kept, mut live, mut total) = (0u64, 0u64, 0u64);
        for (rows, seg) in segs.iter() {
            total += rows;
            if filters.iter().all(|f| seg.filter_truth(f) != Some(false)) {
                kept += 1;
                live += rows;
            }
        }
        Some((kept, if total == 0 { 1.0 } else { live as f64 / total as f64 }))
    }
}

/// The estimate for the rows `restrictions` (the tree's non-residual ones) select. With
/// `partition_by`, `key_filters` are the tree's top-level filters on the key columns whose values
/// are constants at planning (`pred::key_filters`; none otherwise): only the segments they can
/// match are counted, and the `==>`s' postings and posting blocks scaled by those segments' share
/// of the rows (spec §5).
pub(crate) unsafe fn estimate(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, restrictions: *mut pg_sys::List, key_filters: &[bitbm25::Filter]) -> Estimate {
    // SAFETY: the planner's structures.
    unsafe {
        let sel = if restrictions.is_null() { 1.0 } else { pg_sys::clauselist_selectivity(root, restrictions, (*rel).relid as i32, pg_sys::JoinType::JOIN_INNER, std::ptr::null_mut()) };
        let matches = ((*rel).tuples * sel).max(1.0);
        let r = PgRelation::with_lock((*index).indexoid, pg_sys::NoLock as pg_sys::LOCKMODE);
        let meta = crate::page::meta::read_meta(&r);
        // the segment count, from the per-generation cache when the estimate filled it
        let l = (*r.as_ptr()).rd_locator;
        let key = (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, meta.generation);
        let cached = CACHE.with(|c| c.borrow().get(&key).map(|e| e.0));
        let n = cached.unwrap_or_else(|| {
            let n = crate::page::reread::from(&r, &meta, |meta| Ok(crate::page::manifest::try_read_manifest(&r, meta)?.segments.len() as u64));
            CACHE.with(|c| {
                let mut c = c.borrow_mut();
                c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2) || *k == key);
                c.entry(key).or_insert_with(|| (n, HashMap::new()));
            });
            n
        });
        // the segments the key filters leave (all of them without), and their share of the rows
        let (n, share) = if key_filters.is_empty() { None } else { matching(root, rel, index, &r, &meta, key, key_filters) }.unwrap_or((n, 1.0));
        let segments = n as f64 + if meta.pending.rows > 0 { 1.0 } else { 0.0 };
        // the postings the ==>s read (a filter-only tree reads its matches' column values)
        let ops = crate::scan::match_operators();
        let frac: f64 = match (&ops, restrictions.is_null()) {
            (Some(ops), false) => PgList::<pg_sys::RestrictInfo>::from_pg(restrictions).ptrs().map(|r| node_postings(root, (*rel).relid as i32, (*r).clause.cast(), ops)).sum(),
            _ => 0.0,
        };
        let postings = if frac > 0.0 { ((*rel).tuples * frac * share).max(1.0) } else { matches };
        let posting_blocks = posting_blocks(postings, (*rel).tuples * share);
        let pages = (*rel).pages as f64;
        let cap = batch_cap() as f64;
        Estimate { matches, rows: (*rel).rows, segments: segments.max(1.0), pages, cap, heap_in_order: heap_in_order(matches, pages), postings, posting_blocks, root, index_pages: (*index).pages as f64 }
    }
}

/// The passes an ordered scan's engine cursor (`bitbm25::Search::cursor_from`) makes to return
/// `rows` rows: it ranks the top `first`, then `growth` times as many, ..., each pass a search of
/// its own.
pub(crate) fn passes(rows: f64, first: f64, growth: f64) -> f64 {
    if rows <= first { 1.0 } else { (rows / first).log(growth).ceil() + 1.0 }
}

/// (startup, total) of a row scan. Unordered, it searches once and fetches its matches in heap
/// order. Ordered (in score or column order), its cursor ranks the rows it expects to read first
/// (`first_refill` under LIMIT + OFFSET k, else 10), then twice as many (`eightfold`: eight times)
/// per pass, each pass a search (`passes`), and the scan fetches its rows in batches from one row,
/// doubling, each in heap order (`batched`, at most `heap_random`). As for an index scan, the
/// startup is what comes before the first row (the first pass), and the run reads every match's
/// tuples, which a Limit above takes k/rows of (`adjust_limit_rows_costs`), as Postgres prorates an
/// index scan's. Neither the passes nor the heap is linear in the rows: the passes go one, then
/// doubling, and the first k rows share no pages with the matches past them (D4's calibration: its
/// top 10s read 10 heap pages at every count of matches, 94 to 305,043), where k/rows of every
/// match's heap credits them the pages those matches share. So the run holds the passes and the
/// heap k rows make (reading `bounded_rows`), scaled by rows/k, so a Limit's share of them is whole
/// (the rows the residual quals reject on the way prorated: `ordered_heap`). That total is above
/// what Postgres's convention gives a path with the same pathkeys (a btree on the order column
/// beside a filter-only scan, which `add_path` compares with it unprorated), but under a LIMIT
/// Postgres keeps a path whose startup is cheaper (`consider_startup`), and a Limit's cost is a
/// convex mix of startup and total, so a path is dropped only where the other is the cheaper under
/// every LIMIT (M-2; `filter_only_order_beside_a_btree`).
pub(crate) fn row_scan(e: &Estimate, ordered: bool, k: i64, eightfold: bool) -> (f64, f64) {
    // SAFETY: a plain read of the planner's cost GUC.
    let cpu_tuple = unsafe { pg_sys::cpu_tuple_cost };
    let search = e.posting_blocks * c_block() + e.postings * c_row();
    let startup = e.segments * c_segment() + search;
    if !ordered {
        return (e.segments * c_segment(), startup + e.matches * cpu_tuple + e.heap_in_order);
    }
    // an ordered scan scores every match before its first row, so a LIMIT
    // above it pays for the whole search: the cost grows with the postings,
    // and a generic plan (the default selectivity) is dearer than a custom
    // one only for queries reading under 0.005 of the rows' postings
    let (read, refill) = if k > 0 { (bounded_rows(e, k), first_refill(e, k) as f64) } else { (e.matches, 10.0) };
    let searches = search * (passes(read, refill, if eightfold { 8.0 } else { 2.0 }) - 1.0);
    (startup, startup + (searches + ordered_heap(e, k, read)) / limit_share(e, k) + e.matches * cpu_tuple)
}

/// The heap an ordered scan reading `read` rows is charged (I-2): with no LIMIT, every row's
/// batches (`batched`); under LIMIT + OFFSET k, the rows it returns (at most k) whole, and the
/// rows its residual quals reject on the way each its share of every match's heap, as Postgres
/// prorates an index scan's (rows at Postgres's default selectivity, 0.005 for an equality, would
/// otherwise price a top 10 as 2,000 rows' reads). With no residual, the k rows' batches; never
/// more than `read` rows'.
fn ordered_heap(e: &Estimate, k: i64, read: f64) -> f64 {
    if k <= 0 {
        return batched(e, read);
    }
    let returned = (k as f64).min(e.rows).min(read);
    batched(e, read).min(batched(e, returned) + (read - returned).max(0.0) / e.matches.max(1.0) * batched(e, e.matches))
}

/// Postgres's parallel divisor (`get_parallel_divisor`): the workers, and the leader's share of the
/// work when it participates (1 − 0.3 per worker, none from four workers on).
fn parallel_divisor(workers: i32) -> f64 {
    // SAFETY: a plain read of Postgres's setting.
    let leader = if unsafe { pg_sys::parallel_leader_participation } { (1.0 - 0.3 * workers as f64).max(0.0) } else { 0.0 };
    workers as f64 + leader
}

/// (startup, total, rows) of one participant of a parallel row scan with `workers` workers (spec
/// §3): `row_scan`'s, as Postgres prices a parallel index scan. The search's CPU (the parts each
/// participant claims) and the per-row CPU are divided by the parallel divisor; the heap's reads
/// are not, nor is opening the view, which each participant does. Ordered, a participant's
/// startup is its share of the first pass, and a Limit's share is taken above the Gather Merge.
pub(crate) fn partial_row_scan(e: &Estimate, ordered: bool, k: i64, eightfold: bool, workers: i32) -> (f64, f64, f64) {
    // SAFETY: a plain read of the planner's cost GUC.
    let cpu_tuple = unsafe { pg_sys::cpu_tuple_cost };
    let d = parallel_divisor(workers);
    let rows = (e.rows / d).round().max(1.0);
    let open = e.segments * c_segment();
    let search = (e.posting_blocks * c_block() + e.postings * c_row()) / d;
    if !ordered {
        return (open, open + search + e.matches * cpu_tuple / d + e.heap_in_order, rows);
    }
    let (read, refill) = if k > 0 { (bounded_rows(e, k), first_refill(e, k) as f64) } else { (e.matches, 10.0) };
    let searches = search * (passes(read, refill, if eightfold { 8.0 } else { 2.0 }) - 1.0);
    let startup = open + search;
    (startup, startup + (searches + ordered_heap(e, k, read)) / limit_share(e, k) + e.matches * cpu_tuple / d, rows)
}

/// (startup, total, rows) of one participant of a parallel matcher scan with `workers` workers:
/// `matcher`'s heap reads whole (Postgres's parallel heap scan divides its blocks, but prices
/// their I/O undivided, as `cost_seqscan` does), its per-row CPU divided by the parallel divisor.
pub(crate) unsafe fn partial_matcher(rel: *mut pg_sys::RelOptInfo, workers: i32) -> (f64, f64, f64) {
    // SAFETY: the planner's relation and cost GUCs.
    unsafe {
        let d = parallel_divisor(workers);
        (0.0, (*rel).pages as f64 * pg_sys::seq_page_cost + matcher_rows_cpu(rel) / d, ((*rel).tuples / d).round().max(1.0))
    }
}

/// A matcher scan's CPU over every row: Postgres's per-tuple cost, and each row's analysis and
/// Matcher run (`C_MATCHER_ROW_OPS`, calibrated: the analysis is of the indexed text, whatever
/// columns the query returns).
unsafe fn matcher_rows_cpu(rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation and cost GUCs.
    unsafe { (*rel).tuples * (pg_sys::cpu_tuple_cost + C_MATCHER_ROW_OPS * pg_sys::cpu_operator_cost) }
}

/// The share of an ordered scan's run a Limit of LIMIT + OFFSET k takes (k/rows), 1 with no LIMIT.
fn limit_share(e: &Estimate, k: i64) -> f64 {
    if k > 0 { (k as f64 / e.rows.max(1.0)).min(1.0) } else { 1.0 }
}

/// The matches an ordered scan returns for k rows to pass its residual quals: k over their
/// selectivity, the relation's rows over its matches rounded as Postgres rounds rows (with no
/// residual, the same number: k).
fn bounded_rows(e: &Estimate, k: i64) -> f64 {
    (k as f64 * e.matches.round_ties_even().max(1.0) / e.rows.max(1.0)).min(e.matches)
}

/// An ordered scan's first cursor refill under LIMIT + OFFSET k (`Private::first`): the matches
/// it expects to read for k rows to pass its quals, at least k; -1 with no LIMIT.
pub(crate) fn first_refill(e: &Estimate, k: i64) -> i64 {
    if k > 0 { (bounded_rows(e, k).ceil() as i64).max(k) } else { -1 }
}

/// The heap pages a count reads for the visibility of its matches on pages not all-visible: a page
/// read for each page's worth of them, at most what fetching them in id order costs (the unordered
/// row scan's heap, `heap_in_order`; ruling 23), and their tuples.
unsafe fn count_heap(e: &Estimate, rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation and cost GUCs.
    unsafe {
        let per_page = ((*rel).tuples / ((*rel).pages as f64).max(1.0)).max(1.0);
        let unseen = e.matches * (1.0 - (*rel).allvisfrac);
        (unseen * pg_sys::random_page_cost / per_page).min(heap_in_order(unseen, (*rel).pages as f64)) + unseen * pg_sys::cpu_tuple_cost
    }
}

/// The cost of a count or aggregate answered in the index.
pub(crate) fn count(e: &Estimate, rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation.
    e.segments * c_segment() + e.posting_blocks * c_block() + e.postings * c_row() + unsafe { count_heap(e, rel) }
}

/// The full pages of the visibility map, all of which a count reads however few rows match: on large
/// partitions with few matches each, that is more than their rows' pages.
pub(crate) fn count_map(rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation and cost GUC.
    unsafe { ((*rel).pages / crate::scan::count::VM_BLOCKS_PER_PAGE) as f64 * pg_sys::seq_page_cost }
}

/// What an aggregate over `rows` rows costs more, before its first group and after it, where its states
/// take `bytes` by estimate and may take `budget`: its temporary files, as cost_agg prices a
/// HashAggregate's. Each level of splits writes every row, `width` bytes of it, and reads it again.
pub(crate) fn spill(rows: f64, width: f64, bytes: f64, budget: f64) -> (f64, f64) {
    let batches = (bytes / budget).ceil();
    if batches <= 1.0 {
        return (0.0, 0.0);
    }
    // as many parts a level as a quarter of the budget holds buffers for (`Spiller::fan`)
    let parts = (budget / 4.0 / (1.5 * pg_sys::BLCKSZ as f64)).clamp(4.0, 1024.0);
    let depth = (batches.ln() / parts.ln()).ceil();
    let pages = 2.0 * depth * rows * width / pg_sys::BLCKSZ as f64;
    // SAFETY: the cost settings.
    let (write, read, cpu) = unsafe { (pages * pg_sys::random_page_cost, pages * pg_sys::seq_page_cost, 2.0 * depth * rows * pg_sys::cpu_tuple_cost) };
    (write + cpu, read)
}

/// The cost of a window's count beside its ordered child bounded by k (`count`), less the heap the
/// child is charged (`row_scan`'s under its Limit: its k rows'): the child fetches its rows first,
/// and on pages not all-visible the count then reads the page of every match, theirs among them,
/// which hit.
pub(crate) fn window_count(e: &Estimate, rel: *mut pg_sys::RelOptInfo, k: i64) -> f64 {
    // SAFETY: the planner's relation.
    let (heap, unseen) = unsafe { (count_heap(e, rel), 1.0 - (*rel).allvisfrac) };
    let read = if k > 0 { bounded_rows(e, k) } else { e.matches };
    count(e, rel) - (ordered_heap(e, k, read) * unseen).min(heap)
}

/// The cost of a matcher scan: a sequential scan's pages, and every row's analysis.
pub(crate) fn matcher(rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation and cost GUCs.
    unsafe { (*rel).pages as f64 * pg_sys::seq_page_cost + matcher_rows_cpu(rel) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Query shape's forms estimate as the forms they stand for (Task 10).
    #[test]
    fn fraction_of_new_forms() {
        let f = FieldStats { rows: 100, total_len: 1_000, df: [("a", 50), ("b", 50), ("c", 50)].into_iter().map(|(t, d)| (t.to_string(), d)).collect() };
        let t = |s: &str| Query::Term(s.into());
        let close = |x: f64, y: f64| (x - y).abs() < 1e-12;
        assert!(close(fraction(&Query::AtLeast { min: 2, kids: vec![t("a"), t("b"), t("c")] }, &f, 100.0), 0.5));
        assert!(close(fraction(&Query::AtLeast { min: 0, kids: vec![t("a")] }, &f, 100.0), 1.0));
        assert!(close(fraction(&Query::AtLeast { min: 4, kids: vec![t("a"), t("b"), t("c")] }, &f, 100.0), 0.0));
        assert!(close(fraction(&Query::Boost(Box::new(t("a")), 3.0), &f, 100.0), 0.5));
        assert!(close(postings(&Query::AtLeast { min: 2, kids: vec![t("a"), t("b")] }, &f, 100.0), 1.0));
    }

    /// A wide AT LEAST (10,000 items, min 5,000) estimates in bounded time (no O(kids x min)
    /// work during planning) with a sane selectivity.
    #[test]
    fn wide_at_least_estimates_quickly() {
        let words: Vec<String> = (0..10_000).map(|i| format!("w{i}")).collect();
        let f = FieldStats { rows: 1_000, total_len: 10_000, df: words.iter().enumerate().map(|(i, w)| (w.clone(), (i % 1_000) as u64)).collect() };
        let q = Query::AtLeast { min: 5_000, kids: words.iter().map(|w| Query::Term(w.clone())).collect() };
        let t0 = std::time::Instant::now();
        let p = fraction(&q, &f, 1_000.0);
        assert!(t0.elapsed() < std::time::Duration::from_millis(100), "{:?}", t0.elapsed());
        // the mean (4,995) sits just below 5,000: about 0.46, as the exact recurrence says
        let ps: Vec<f64> = (0..10_000).map(|i| (i % 1_000) as f64 / 1_000.0).collect();
        let exact = at_least_exact(&ps, 5_000);
        assert!((p - exact).abs() <= 0.02 && (0.4..0.5).contains(&p), "normal {p}, exact {exact}");
        let q = Query::AtLeast { min: 50, kids: words.iter().map(|w| Query::Term(w.clone())).collect() };
        let p = fraction(&q, &f, 1_000.0);
        assert!(p > 0.999, "mean ~4,995 is far above 50: {p}");
    }

    /// At the threshold (kids x min = 65,536) the normal approximation stays within 0.02 of the
    /// exact recurrence, on a few mixes of probabilities.
    #[test]
    fn at_least_approximation_near_exact() {
        for (kids, min, mix) in [(256usize, 128u32, 0u64), (256, 120, 1), (512, 128, 2), (1024, 64, 3), (2048, 32, 4)] {
            let mut x = 0x9E37_79B9_7F4A_7C15 ^ mix;
            let ps: Vec<f64> = (0..kids)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    match mix % 3 {
                        0 => 0.5,
                        1 => (x % 1_000) as f64 / 1_000.0,
                        _ => ((x % 1_000) as f64 / 1_000.0).powi(3),
                    }
                })
                .collect();
            let (exact, approx) = (at_least_exact(&ps, min as usize), at_least_normal(&ps, min as usize));
            assert!((exact - approx).abs() <= 0.02, "{kids} kids, min {min}, mix {mix}: exact {exact}, normal {approx}");
        }
    }

    /// A search's posting blocks are the 64-row blocks holding a posting (the engine scores a
    /// block once, whatever its rows), not the index's pages: calibrated on synthetic-500000
    /// (`bench.calibrate`, 2026-12-11), the one-word queries read 93 of 7,813 blocks for 94
    /// postings, 248 for 256 (three words), 7,811 for 147,137; a covering index's pages are
    /// mostly column data, and a two-page index still has 7,813 blocks to read.
    #[test]
    fn posting_blocks_are_64_row_blocks() {
        let close = |got: f64, want: f64| (got - want).abs() <= want * 0.02 + 0.5;
        for (postings, want) in [(94.0, 93.0), (256.0, 248.0), (147_137.0, 7_811.0), (305_043.0, 7_813.0), (610_086.0, 7_813.0)] {
            let got = posting_blocks(postings, 500_000.0);
            assert!(close(got, want), "{postings} postings: {got} blocks, measured {want}");
        }
        assert_eq!(posting_blocks(0.0, 500_000.0), 1.0, "at least one block");
        assert_eq!(posting_blocks(5.0, 3.0), 1.0, "a table under 64 rows is one block");
        assert!(close(posting_blocks(30_000.0, 100_000.0), 1_563.0), "every block of a 100,000-row table");
    }

    /// With no residual quals an ordered scan's first refill under LIMIT k is k: the relation's
    /// rows are its matches as Postgres rounds them (`clamp_row_est`), so their ratio is no
    /// residual's selectivity. A residual passing a third reads three times k.
    #[test]
    fn first_refill_without_residuals_is_k() {
        let est = |matches: f64, rows: f64| Estimate { matches, rows, segments: 1.0, pages: 6_000.0, cap: 10_000.0, heap_in_order: 0.0, postings: matches, posting_blocks: 1.0, root: std::ptr::null_mut(), index_pages: 3_000.0 };
        for m in [1_234.4f64, 1_234.5, 1_235.5, 7_446.000_1, 0.3, 1.0] {
            let rows = m.round_ties_even().max(1.0); // clamp_row_est's rint
            assert_eq!(first_refill(&est(m.max(1.0), rows), 10), 10, "{m} matches");
        }
        assert_eq!(first_refill(&est(3_000.0, 1_000.0), 10), 30);
        assert_eq!(first_refill(&est(3_000.0, 1_000.0), -1), -1);
    }
}
