//! Selectivity and costs (plan Task 15): `==>`'s selectivity from the index's document
//! frequencies, cached per backend by (index, generation), and the costs of every bitbm25 path.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bitbm25::{FieldStats, Query};
use pgrx::prelude::*;
use pgrx::{PgList, PgRelation};

/// `DEFAULT_TS_MATCH_SEL`'s value: a `==>` whose query isn't known at planning, or whose index
/// statistics the user may not see.
pub(crate) const DEFAULT_MATCH_SEL: f64 = 0.005;

/// Statistics read from an index's segments for estimates (for tests: a cache hit reads none).
pub(crate) static PART_OPENS: AtomicU64 = AtomicU64::new(0);

type Key = (u32, u32, u32, u64, u64); // relfilelocator, incarnation, generation

thread_local! {
    /// Per index state: its segments' count, and each (field, query text)'s matching fraction.
    static CACHE: RefCell<HashMap<Key, (u64, HashMap<(u16, String), f64>)>> = RefCell::new(HashMap::new());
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
        // a pattern: what the statistics list for it is what the search expanded it to
        Query::Prefix(p) => or(&mut f.df.iter().filter(|(t, _)| t.starts_with(p.as_str())).map(|(_, &d)| d as f64 / n)),
        _ => or(&mut f.df.values().map(|&d| d as f64 / n)),
    };
    p.clamp(0.0, 1.0)
}

/// The engine field `left` is in `index` (an index column that is a text field), if any.
unsafe fn field_of(index: *mut pg_sys::IndexOptInfo, desc: &crate::descriptor::Descriptor, left: *mut pg_sys::Node) -> Option<u16> {
    // SAFETY: the planner's index info.
    unsafe {
        let c = (0..(*index).nkeycolumns).find(|&c| pg_sys::match_index_to_operand(left, c, index))?;
        desc.base.fields.iter().position(|f| f.column == c as i16 + 1).map(|f| f as u16)
    }
}

/// `==>`'s selectivity for `left ==> text` on `rel`, when an eligible bitbm25 index holds
/// `left`; None to use the default.
unsafe fn selectivity(rel: *mut pg_sys::RelOptInfo, left: *mut pg_sys::Node, text: &str) -> Option<f64> {
    // SAFETY: the planner's structures for the relation.
    unsafe {
        let am = pg_sys::get_index_am_oid(c"bitbm25".as_ptr(), true);
        for i in PgList::<pg_sys::IndexOptInfo>::from_pg((*rel).indexlist).iter_ptr() {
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
            let schema = std::sync::Arc::new(desc.engine_schema());
            let f = &schema.fields[field as usize];
            let Ok(q) = Query::parse_tin(f.search_analyzer.as_ref().unwrap_or(&f.analyzer), text) else { return None };
            PART_OPENS.fetch_add(1, Relaxed);
            let (parts, segments) = crate::view::segment_parts(&r);
            let pred = bitbm25::Pred::Leaf { field, query: q.clone(), weight: bitbm25::Weighting::Bm25 };
            let st = bitbm25::Search::in_schema(schema.clone(), parts, pred).and_then(|s| s.stats()).ok()?;
            let fs = st.fields.get(&field).cloned().unwrap_or_default();
            let n = (fs.rows + meta.pending.rows) as f64;
            let p = if n < 1.0 { 0.0 } else { fraction(&q, &fs, n).clamp(1.0 / n, 1.0) };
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

/// Whether the planner may use statistics of `rel`'s rows for `left`: no security quals on it,
/// row-level security not enabled for the user, and SELECT on the table or on every column `left`
/// reads (Postgres's own rule for its statistics, examine_variable's `acl_ok`).
unsafe fn stats_visible(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, relid: i32, left: *mut pg_sys::Node) -> bool {
    // SAFETY: the planner's range table and catalog checks.
    unsafe {
        let rte = *(*root).simple_rte_array.add(relid as usize);
        if rte.is_null() || (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION || !(*rte).securityQuals.is_null() {
            return false;
        }
        let table = (*rte).relid;
        let user = if (*rel).userid != pg_sys::InvalidOid { (*rel).userid } else { pg_sys::GetUserId() };
        if pg_sys::check_enable_rls(table, user, true) == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32 {
            return false;
        }
        if pg_sys::pg_class_aclcheck(table, user, pg_sys::ACL_SELECT as pg_sys::AclMode) == pg_sys::AclResult::ACLCHECK_OK {
            return true;
        }
        let mut attrs: *mut pg_sys::Bitmapset = std::ptr::null_mut();
        pg_sys::pull_varattnos(left, relid as pg_sys::Index, &mut attrs);
        let mut col = -1;
        let mut any = false;
        loop {
            col = pg_sys::bms_next_member(attrs, col);
            if col < 0 {
                return any;
            }
            let attno = (col + pg_sys::FirstLowInvalidHeapAttributeNumber) as pg_sys::AttrNumber;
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
    unsafe {
        let a = PgList::<pg_sys::Node>::from_pg(args);
        let (Some(left), Some(right)) = (a.get_ptr(0), a.get_ptr(1)) else { return DEFAULT_MATCH_SEL };
        let right = pg_sys::estimate_expression_value(root, right);
        if (*right).type_ != pg_sys::NodeTag::T_Const {
            return DEFAULT_MATCH_SEL;
        }
        let c = right.cast::<pg_sys::Const>();
        if (*c).constisnull {
            return 0.0;
        }
        let relids = pg_sys::pull_varnos(root, left);
        let mut relid = var_relid;
        if relid == 0 && pg_sys::bms_get_singleton_member(relids, &mut relid) == false {
            return DEFAULT_MATCH_SEL;
        }
        if relid <= 0 || relid >= (*root).simple_rel_array_size {
            return DEFAULT_MATCH_SEL;
        }
        let rel = *(*root).simple_rel_array.add(relid as usize);
        if rel.is_null() {
            return DEFAULT_MATCH_SEL;
        }
        // the index's statistics only for a user who may see every row they count (as
        // examine_variable's acl_ok): else estimates would tell whether a term occurs in rows
        // row-level security or column privileges hide (the CVE-2017-7484 class)
        if !stats_visible(root, rel, relid, left) {
            return DEFAULT_MATCH_SEL;
        }
        let text = <&str as FromDatum>::from_polymorphic_datum((*c).constvalue, false, pg_sys::TEXTOID).unwrap_or("");
        selectivity(rel, left, text).unwrap_or(DEFAULT_MATCH_SEL)
    }
}

/// The cost constants piece 5 calibrates.
fn c_segment() -> f64 {
    // SAFETY: plain reads of the planner's cost GUCs.
    1000.0 * unsafe { pg_sys::cpu_operator_cost }
}
fn c_block() -> f64 {
    64.0 * unsafe { pg_sys::cpu_operator_cost }
}
fn c_row() -> f64 {
    unsafe { pg_sys::cpu_index_tuple_cost }
}

/// What a scan of `rel` through `index` is expected to read.
pub(crate) struct Estimate {
    pub(crate) matches: f64,
    pub(crate) segments: f64,
    pub(crate) blocks: f64,
    pub(crate) heap_pages: f64,
}

/// The estimate for the rows `restrictions` (the tree's non-residual ones) select.
pub(crate) unsafe fn estimate(root: *mut pg_sys::PlannerInfo, rel: *mut pg_sys::RelOptInfo, index: *mut pg_sys::IndexOptInfo, restrictions: *mut pg_sys::List) -> Estimate {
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
            let n = crate::page::manifest::read_manifest(&r, &meta).segments.len() as u64;
            CACHE.with(|c| {
                let mut c = c.borrow_mut();
                c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2) || *k == key);
                c.entry(key).or_insert_with(|| (n, HashMap::new()));
            });
            n
        });
        let segments = n as f64 + if meta.pending.rows > 0 { 1.0 } else { 0.0 };
        let blocks = ((*index).pages as f64).min(matches).max(1.0);
        let heap_pages = pg_sys::index_pages_fetched(matches, (*rel).pages, (*rel).pages as f64, root);
        Estimate { matches, segments: segments.max(1.0), blocks, heap_pages }
    }
}

/// (startup, total) of a row scan, unordered or ordered.
pub(crate) fn row_scan(e: &Estimate, ordered: bool) -> (f64, f64) {
    // SAFETY: plain reads of the planner's cost GUCs.
    let (cpu_tuple, random_page) = unsafe { (pg_sys::cpu_tuple_cost, pg_sys::random_page_cost) };
    let search = e.blocks * c_block() + e.matches * c_row();
    // an ordered scan scores every match before its first row, so a LIMIT
    // above it pays for the whole search: the cost grows with the matches,
    // and a generic plan (the default selectivity) is not dearer than a
    // custom one, which keeps prepared statements on their cached plan
    let startup = e.segments * c_segment() + if ordered { search } else { 0.0 };
    let total = e.segments * c_segment() + search + e.matches * cpu_tuple + e.heap_pages * random_page;
    (startup, total.max(startup))
}

/// The cost of a count or aggregate answered in the index.
pub(crate) fn count(e: &Estimate, rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation and cost GUCs.
    unsafe {
        let per_page = ((*rel).tuples / ((*rel).pages as f64).max(1.0)).max(1.0);
        e.segments * c_segment() + e.blocks * c_block() + e.matches * (1.0 - (*rel).allvisfrac) * (pg_sys::cpu_tuple_cost + pg_sys::random_page_cost / per_page)
    }
}

/// The cost of a matcher scan: a sequential scan's, and the batches' analysis.
pub(crate) fn matcher(rel: *mut pg_sys::RelOptInfo) -> f64 {
    // SAFETY: the planner's relation and cost GUCs.
    unsafe {
        let seq = (*rel).pages as f64 * pg_sys::seq_page_cost + (*rel).tuples * pg_sys::cpu_tuple_cost;
        let width = (*(*rel).reltarget).width.max(8) as f64;
        seq + (*rel).tuples * width / 8.0 * pg_sys::cpu_operator_cost
    }
}
