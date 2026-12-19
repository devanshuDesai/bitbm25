//! The trace of VACUUM's and validation's index callbacks (measure builds; write-path R18, I14,
//! I24): `bitbm25 maintenance:` LOG lines, one operation per (index, local transaction), so a
//! harness can replay the swaps of an interval against the operations that made them.
//!
//! An operation begins at its first callback (`ambulkdelete`, or `amvacuumcleanup` with none:
//! cleanup only) and logs `start`, then each callback's `<callback>-start` and `<callback>-end`
//! (the end with what the callback returned). A VACUUM ends in the transaction's commit callback
//! (`end` if its cleanup ended, else `incomplete`) or abort callback (`abort`); the one
//! `XactCallback` drains every entry the map holds, since the map only ever holds this
//! transaction's. A validation pass (`CREATE INDEX CONCURRENTLY`, which calls `ambulkdelete` and
//! never `amvacuumcleanup`) ends where its bulk delete returns: its `end` is logged then and its
//! entry leaves the map, so the callback can't log it `incomplete` too.
//!
//! Logged only with `bitbm25.trace_swaps` on, like every line of the trace.
//!
//! The op id is `(procNumber << 32) | lxid` printed as one decimal: the swap lines carry it as
//! `op=`, and 0 for a swap made outside an operation. The entry's `generation` and `segments` are
//! the last observed, at each callback, and the terminal lines repeat them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use pgrx::prelude::*;
use pgrx::PgRelation;

/// What runs the callbacks: a VACUUM (its backend has `PROC_IN_VACUUM` set), or the validation
/// pass of `CREATE INDEX CONCURRENTLY`, which has not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Vacuum,
    Validate,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Vacuum => "vacuum",
            Kind::Validate => "validate",
        }
    }
}

/// The callback a line is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Callback {
    BulkDelete,
    Cleanup,
}

impl Callback {
    fn name(self) -> &'static str {
        match self {
            Callback::BulkDelete => "bulkdelete",
            Callback::Cleanup => "cleanup",
        }
    }
}

/// What a callback returned (`IndexBulkDeleteResult`), as its `-end` line prints it.
struct Returned {
    num_pages: u32,
    num_index_tuples: f64,
    estimated_count: bool,
    tuples_removed: f64,
    pages_free: u32,
}

impl Returned {
    fn of(r: &pg_sys::IndexBulkDeleteResult) -> Returned {
        Returned { num_pages: r.num_pages, num_index_tuples: r.num_index_tuples, estimated_count: r.estimated_count, tuples_removed: r.tuples_removed, pages_free: r.pages_free }
    }

    fn text(&self) -> String {
        format!(" num_pages={} num_index_tuples={} estimated_count={} tuples_removed={} pages_free={}", self.num_pages, self.num_index_tuples, self.estimated_count, self.tuples_removed, self.pages_free)
    }
}

/// One operation on one index.
struct Op {
    op: u64,
    table: u32,
    kind: Kind,
    cleanup_ended: bool,
    generation: u64,
    segments: u64,
}

/// An operation's key: the index and the local transaction id of the process running it.
type Key = (u32, u32);

thread_local! {
    static OPS: RefCell<BTreeMap<Key, Op>> = const { RefCell::new(BTreeMap::new()) };
    static REGISTERED: Cell<bool> = const { Cell::new(false) };
}

/// The key of an operation on `index` run by this process now. `lxid` is the process's current
/// local transaction id (a VACUUM of each table, and each phase of validation, is a transaction).
fn key(index: u32) -> Key {
    // SAFETY: plain reads of this process's PGPROC.
    (index, unsafe { (*pg_sys::MyProc).vxid.lxid })
}

fn op_id(lxid: u32) -> u64 {
    // SAFETY: a plain read of this process's number.
    (u64::from(unsafe { pg_sys::MyProcNumber } as u32) << 32) | u64::from(lxid)
}

fn kind_now() -> Kind {
    // SAFETY: a plain read of this process's flags.
    if unsafe { (*pg_sys::MyProc).statusFlags } & pg_sys::PROC_IN_VACUUM as u8 != 0 {
        Kind::Vacuum
    } else {
        Kind::Validate
    }
}

/// The id of the operation this process is running on `index`, 0 if none (what `op=` prints).
pub(crate) fn current_op(index: u32) -> u64 {
    OPS.with(|o| o.borrow().get(&key(index)).map_or(0, |o| o.op))
}

fn line(index: u32, o: &Op, phase: &str, returned: Option<&Returned>) {
    if !crate::measure::TRACE_SWAPS.get() {
        return;
    }
    pgrx::log!(
        "bitbm25 maintenance: index={index} table={} op={} kind={} phase={phase} generation={} segments={}{}",
        o.table,
        o.op,
        o.kind.name(),
        o.generation,
        o.segments,
        returned.map_or_else(String::new, Returned::text)
    );
}

/// The index's generation and segment count now, from its metapage and the manifest it names.
fn observe(index: &PgRelation) -> (u64, u64) {
    let meta = crate::page::meta::read_meta(index);
    (meta.generation, crate::page::manifest::read_manifest(index, &meta).segments.len() as u64)
}

/// `callback` begins on `index`: the operation's `start` if this is its first, then the
/// callback's own `-start`.
pub(crate) fn begin(index: &PgRelation, callback: Callback) {
    if !crate::measure::TRACE_SWAPS.get() {
        return;
    }
    register();
    let id = index.oid().to_u32();
    let k = key(id);
    let (generation, segments) = observe(index);
    // SAFETY: the open index's catalog row.
    let table = unsafe { (*(*index.as_ptr()).rd_index).indrelid.to_u32() };
    let fresh = OPS.with(|o| {
        let mut o = o.borrow_mut();
        let fresh = !o.contains_key(&k);
        let kind = if callback == Callback::Cleanup { Kind::Vacuum } else { kind_now() };
        let e = o.entry(k).or_insert(Op { op: op_id(k.1), table, kind, cleanup_ended: false, generation, segments });
        (e.generation, e.segments) = (generation, segments);
        fresh
    });
    OPS.with(|o| {
        let o = o.borrow();
        let e = &o[&k];
        if fresh {
            line(id, e, "start", None);
        }
        line(id, e, &format!("{}-start", callback.name()), None);
    });
}

/// `callback` returned `returned` on `index`: its `-end` line; a cleanup marks the operation's
/// cleanup ended, and a validation pass's bulk delete ends the operation.
pub(crate) fn finish(index: &PgRelation, callback: Callback, returned: *const pg_sys::IndexBulkDeleteResult) {
    let id = index.oid().to_u32();
    let k = key(id);
    // no operation began (the trace was off when the callback did): nothing to end
    if !OPS.with(|o| o.borrow().contains_key(&k)) {
        return;
    }
    let (generation, segments) = observe(index);
    // SAFETY: the result the callback just returned (never null).
    let returned = Returned::of(unsafe { &*returned });
    let ended = OPS.with(|o| {
        let mut o = o.borrow_mut();
        let e = o.get_mut(&k).expect("a callback that ended began");
        (e.generation, e.segments) = (generation, segments);
        e.cleanup_ended |= callback == Callback::Cleanup;
        line(id, e, &format!("{}-end", callback.name()), Some(&returned));
        if e.kind == Kind::Validate {
            line(id, e, "end", None);
            o.remove(&k);
            true
        } else {
            false
        }
    });
    if ended {
        crate::inject::injection_point(c"bitbm25-validate-end-logged");
    }
}

/// Registers the transaction callback, once per process.
fn register() {
    if REGISTERED.replace(true) {
        return;
    }
    // SAFETY: a permanent callback of this library, registered once.
    unsafe { pg_sys::RegisterXactCallback(Some(at_transaction_end), std::ptr::null_mut()) };
}

/// The transaction callback: its commit and abort end the operations (`transaction_ended`).
#[pg_guard]
unsafe extern "C-unwind" fn at_transaction_end(event: pg_sys::XactEvent::Type, _arg: *mut std::ffi::c_void) {
    match event {
        pg_sys::XactEvent::XACT_EVENT_COMMIT => transaction_ended(true),
        pg_sys::XactEvent::XACT_EVENT_ABORT => transaction_ended(false),
        _ => {}
    }
}

/// The transaction ended, committed or not: every operation this process still has open ends with
/// it, `end` if its cleanup ended, else `incomplete`; at abort `abort`. Logs only.
pub(crate) fn transaction_ended(committed: bool) {
    let ops = OPS.with(|o| std::mem::take(&mut *o.borrow_mut()));
    for ((index, _), o) in ops {
        let phase = if !committed {
            "abort"
        } else if o.cleanup_ended {
            "end"
        } else {
            "incomplete"
        };
        line(index, &o, phase, None);
    }
}
