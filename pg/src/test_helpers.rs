//! Helpers several pg_test modules share: VACUUM's index side called as VACUUM calls it (a pg_test
//! runs in one transaction, where VACUUM itself can't), the pending-delta fixture, high-entropy
//! text, and twin comparisons (two indexes, or two tables, that must answer alike).

use std::collections::HashSet;

use pgrx::prelude::*;

use crate::testing::open_named;

/// VACUUM's index cleanup of `index`: the pending rows flushed, merges, recycling.
pub(crate) fn cleanup(index: &str) {
    let rel = open_named(index);
    let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), ..Default::default() };
    // SAFETY: the arguments VACUUM passes: the open index, no earlier result.
    unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
}

/// Flushes `index`'s pending list under the structure lock, as a VACUUM does.
pub(crate) fn flush_all(index: &str) {
    let rel = open_named(index);
    let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
    crate::pending::flush_all(&rel, &guard);
}

/// The manifests this backend decoded, and the pages of page chains it read, while `f` ran.
pub(crate) fn manifest_reads(f: impl FnOnce()) -> (u64, u64) {
    use crate::mutations::{ops_done, Op};
    crate::page::alloc::work::take();
    let pages = ops_done(Op::Page);
    f();
    (crate::page::alloc::work::take().decodes, ops_done(Op::Page) - pages)
}

/// What a callback is asked, and the ids it calls dead.
struct Asked {
    dead: HashSet<u64>,
    seen: Vec<u64>,
}

#[pg_guard]
unsafe extern "C-unwind" fn callback(tid: pg_sys::ItemPointer, state: *mut std::ffi::c_void) -> bool {
    // SAFETY: the TID bulk_delete passes and the test's Asked.
    unsafe {
        let a = &mut *state.cast::<Asked>();
        let id = crate::ids::pack(*tid);
        a.seen.push(id);
        a.dead.contains(&id)
    }
}

/// Runs `ambulkdelete` on `index` with these ids dead; (ids asked about, live rows, removed rows).
pub(crate) fn bulk_delete(index: &str, dead: &HashSet<u64>) -> (Vec<u64>, f64, f64) {
    let index = open_named(index);
    let mut asked = Asked { dead: dead.clone(), seen: Vec::new() };
    let mut info = pg_sys::IndexVacuumInfo { index: index.as_ptr(), ..Default::default() };
    // SAFETY: the arguments VACUUM passes: the open index, no earlier result, a callback.
    let stats = unsafe { &*crate::vacuum::bulk_delete(&mut info, std::ptr::null_mut(), Some(callback), (&mut asked as *mut Asked).cast()) };
    (asked.seen, stats.num_index_tuples, stats.tuples_removed)
}

/// Each row of `sql`: its id and, if it selects one, its score's bits.
pub(crate) fn rows(sql: &str) -> Vec<(i32, Option<u32>)> {
    Spi::connect(|c| {
        let t = c.select(sql, None, &[]).unwrap();
        let scored = t.columns().unwrap() > 1;
        t.map(|r| (r.get::<i32>(1).unwrap().unwrap(), scored.then(|| r.get::<f32>(2).unwrap().unwrap().to_bits()))).collect()
    })
}

/// pd(id, body): 1,000 rows built, an index whose pending rows never flush on their own.
pub(crate) fn pd_table() {
    Spi::run(
        "CREATE TABLE pd (id int, body text);
         INSERT INTO pd SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100 FROM generate_series(1, 1000) g;
         CREATE INDEX pd_idx ON pd USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864)",
    )
    .unwrap();
}

/// Fifty more rows of pd, from `from`.
pub(crate) fn pd_batch(from: i32) {
    Spi::run(&format!("INSERT INTO pd SELECT g, 'w' || g % 100 || ' w' || g * 3 % 100 || ' z' || g % 7 FROM generate_series({from}, {}) g", from + 49)).unwrap();
}

/// Each query's answer over `index`'s view equals the exactness reference's
/// (`bitbm25.test_reference_check`): the view's own parts with its pending rows built afresh, under
/// the descriptor and metapage it captured. Panics with the first difference.
pub(crate) fn reference_ok(index: &str, queries: &[&str]) {
    for q in queries {
        let r = reference_check(index, q);
        assert!(r == "ok" || r.starts_with("ok "), "{index}, {q:?}: {r}");
    }
}

/// `bitbm25.test_reference_check(index, q)`: 'ok <answer>' or the first difference.
pub(crate) fn reference_check(index: &str, q: &str) -> String {
    Spi::get_one::<String>(&format!("SELECT bitbm25.test_reference_check('{index}'::regclass, {})", pgrx::spi::quote_literal(q))).unwrap().unwrap()
}

/// The engine ids (`ids::pack`) of `table`'s rows where `filter`.
pub(crate) fn row_ids(table: &str, filter: &str) -> Vec<u64> {
    Spi::connect(|c| c.select(&format!("SELECT ctid FROM {table} WHERE {filter}"), None, &[]).unwrap().map(|r| crate::ids::pack(r.get::<pg_sys::ItemPointerData>(1).unwrap().unwrap())).collect())
}

/// An exclusion swap of rows 1 to 5 of `table` from `index`'s first segment
/// (`test_exclusion_swap`): the generation moves, the pending endpoints don't.
pub(crate) fn exclusion_swap(index: &str, table: &str) {
    let chain = crate::testing::manifest_of(index).segments[0].chain.chain_id;
    let list = row_ids(table, "id <= 5").iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    Spi::run(&format!("SELECT bitbm25.test_exclusion_swap('{index}'::regclass, {chain}, ARRAY[{list}]::int8[])")).unwrap();
}

/// `bytes` bytes of words that hardly repeat (`bitbm25.test_entropy_text`).
pub(crate) fn entropy_text(seed: u64, bytes: usize) -> String {
    crate::testing::entropy_text(seed, bytes)
}

/// 'ok' if `a` and `b` answer every query with the same rows and score bits through their views
/// (`bitbm25.test_twin_bits`), else the first difference.
pub(crate) fn twin_bits(a: &str, b: &str, queries: &[&str]) -> String {
    let list = queries.iter().map(|q| pgrx::spi::quote_literal(q)).collect::<Vec<_>>().join(",");
    Spi::get_one::<String>(&format!("SELECT bitbm25.test_twin_bits('{a}'::regclass, '{b}'::regclass, ARRAY[{list}]::text[])")).unwrap().unwrap()
}

/// Every statement of `sqls`, with `{t}` replaced by each table, gives the same rows on both
/// (each row as text, in the statement's order); the first difference otherwise. Before either
/// runs, its plan is checked (I5): a statement that scans the table must scan it with that table's
/// bitbm25 index and its scan node, so a twin that silently fell back to a heap scan can't pass for
/// an index that answers; a statement with no scan of the table (`SELECT bitbm25.index_info(..)`)
/// is compared as metadata.
pub(crate) fn twin_tables(a: &str, b: &str, sqls: &[&str]) -> Result<(), String> {
    let run = |sql: &str| -> Vec<String> {
        Spi::connect(|c| {
            let t = c.select(&format!("SELECT x::text FROM ({sql}) x"), None, &[]).unwrap();
            t.map(|r| r.get::<String>(1).unwrap().unwrap_or_default()).collect()
        })
    };
    for s in sqls {
        for t in [a, b] {
            plan_uses_index(t, &s.replace("{t}", t))?;
        }
        let (x, y) = (run(&s.replace("{t}", a)), run(&s.replace("{t}", b)));
        if x != y {
            let at = x.iter().zip(&y).position(|(p, q)| p != q).unwrap_or(x.len().min(y.len()));
            return Err(format!("{s}: {a} has {} rows and {b} {}; the first difference, at row {at}: {a} gives {:?}, {b} gives {:?}", x.len(), y.len(), x.get(at), y.get(at)));
        }
    }
    Ok(())
}

/// `table`'s bitbm25 index: the one index of the table that uses the access method.
fn bitbm25_index_of(table: &str) -> String {
    let sql = format!("SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_am m ON m.oid = c.relam WHERE i.indrelid = '{table}'::regclass AND m.amname = 'bitbm25'");
    Spi::get_one::<String>(&sql).unwrap().unwrap_or_else(|| panic!("{table} has no bitbm25 index"))
}

/// `EXPLAIN (FORMAT JSON)` of `sql`: every node that scans `table` is a bitbm25 scan on `table`'s
/// bitbm25 index (a plan with no scan of it passes).
fn plan_uses_index(table: &str, sql: &str) -> Result<(), String> {
    fn scans<'a>(node: &'a serde_json::Value, table: &str, found: &mut Vec<&'a serde_json::Value>) {
        if node["Relation Name"] == table {
            found.push(node);
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            scans(child, table, found);
        }
    }
    let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0;
    let mut found = Vec::new();
    scans(&plan[0]["Plan"], table, &mut found);
    let index = bitbm25_index_of(table);
    for node in found {
        let ours = node["Custom Plan Provider"].as_str().is_some_and(|p| p.starts_with("bitbm25")) && node["Index"] == index.as_str();
        if !ours {
            return Err(format!("{sql}: the plan scans {table} with {} {}, not with its bitbm25 index {index}", node["Node Type"], node["Index Name"]));
        }
    }
    Ok(())
}

thread_local! {
    static PREFIX: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

static mut PREV_EMIT: pg_sys::emit_log_hook_type = None;

#[pg_guard]
unsafe extern "C-unwind" fn note_line(edata: *mut pg_sys::ErrorData) {
    // SAFETY: the report being emitted; the hook that was installed before ours.
    unsafe {
        if !(*edata).message.is_null() {
            let m = std::ffi::CStr::from_ptr((*edata).message).to_string_lossy();
            if m.starts_with(PREFIX.get()) {
                LOGGED.with(|l| l.borrow_mut().push(m.into_owned()));
            }
        }
        if let Some(prev) = PREV_EMIT {
            prev(edata);
        }
    }
}

/// The log lines starting with `prefix` that `f` emits, in order (the server's own emit hook; the
/// measure trace's lines are LOG).
pub(crate) fn log_lines(prefix: &'static str, f: impl FnOnce()) -> Vec<String> {
    // SAFETY: the backend's own hook, restored before returning (a panic fails the test).
    unsafe {
        PREV_EMIT = pg_sys::emit_log_hook;
        pg_sys::emit_log_hook = Some(note_line);
    }
    PREFIX.set(prefix);
    LOGGED.with(|l| l.borrow_mut().clear());
    f();
    // SAFETY: the hook that was installed before ours.
    unsafe { pg_sys::emit_log_hook = PREV_EMIT };
    LOGGED.with(|l| l.take())
}

/// The value of `key` in a `key=value` trace line (a space separates fields; a value has none).
pub(crate) fn field<'a>(line: &'a str, key: &str) -> &'a str {
    line.split(' ').find_map(|kv| kv.strip_prefix(key).and_then(|r| r.strip_prefix('='))).unwrap_or_else(|| panic!("{key} in {line}"))
}

/// An LSN as Postgres prints one (`X/X`), as a number.
pub(crate) fn lsn(text: &str) -> u64 {
    let (hi, lo) = text.split_once('/').unwrap_or_else(|| panic!("an LSN: {text}"));
    u64::from_str_radix(hi, 16).unwrap() << 32 | u64::from_str_radix(lo, 16).unwrap()
}
