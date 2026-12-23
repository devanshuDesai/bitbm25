//! Tests of the maintenance trace (measure builds; write-path R18, I14, I24, M5): one operation per
//! (index, transaction), its lines as VACUUM's callbacks and validation's run. A pg_test is one
//! transaction, so the callbacks are called as VACUUM calls them (`test_helpers`), with
//! `PROC_IN_VACUUM` raised where a VACUUM is meant, and the transaction's end is the callback's
//! own function, called here.

#[pgrx::pg_schema]
mod tests {
    use std::collections::HashSet;

    use pgrx::prelude::*;

    use crate::test_helpers::{bulk_delete, cleanup, field, log_lines, pd_batch, pd_table};
    use crate::testing::{manifest_of, meta_of, open_named};

    const PREFIX: &str = "bitbm25 maintenance:";

    /// `f` as a VACUUM's backend runs it: `PROC_IN_VACUUM` raised for its duration (this backend's
    /// own flag; the shared mirror, which the snapshot code reads, is left alone).
    fn as_vacuum<T>(f: impl FnOnce() -> T) -> T {
        // SAFETY: this backend's own PGPROC.
        unsafe { (*pg_sys::MyProc).statusFlags |= pg_sys::PROC_IN_VACUUM as u8 };
        let out = f();
        // SAFETY: as above.
        unsafe { (*pg_sys::MyProc).statusFlags &= !(pg_sys::PROC_IN_VACUUM as u8) };
        out
    }

    /// This transaction's operation id as the trace prints it: its process number and local
    /// transaction id, which `pg_locks` shows as the virtual transaction `<procNumber>/<lxid>`.
    fn op_id() -> u64 {
        let v: String = Spi::get_one("SELECT virtualtransaction FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'virtualxid'").unwrap().unwrap();
        let (p, l) = v.split_once('/').unwrap();
        p.parse::<u64>().unwrap() << 32 | l.parse::<u64>().unwrap()
    }

    fn table_oid(name: &str) -> u32 {
        Spi::get_one::<pg_sys::Oid>(&format!("SELECT '{name}'::regclass::oid")).unwrap().unwrap().to_u32()
    }

    fn phases(lines: &[String]) -> Vec<&str> {
        lines.iter().map(|l| field(l, "phase")).collect()
    }

    /// An analyze-only cleanup: no maintenance, so no operation.
    fn analyze_only_cleanup(index: &str) {
        let rel = open_named(index);
        let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), analyze_only: true, ..Default::default() };
        // SAFETY: the arguments ANALYZE passes: the open index, no earlier result.
        unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
    }

    /// A VACUUM's operation: `start` once, each callback's start and end with what it returned, the
    /// bulk delete's second round adding no second `start`, and the commit's `end`; every line
    /// names the index, its table, one op id and the generation and segments last observed.
    #[pg_test]
    fn vacuum_operation_lines() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        pd_batch(1001);
        let (index, table) = (table_oid("pd_idx"), table_oid("pd"));
        let (gen0, segs0) = (meta_of("pd_idx").generation, manifest_of("pd_idx").segments.len());
        let dead: HashSet<u64> = crate::test_helpers::row_ids("pd", "id <= 5").into_iter().collect();
        let mut removed = 0.0;
        let mut lines = log_lines(PREFIX, || {
            as_vacuum(|| {
                removed = bulk_delete("pd_idx", &dead).2;
                bulk_delete("pd_idx", &dead);
                cleanup("pd_idx");
            });
        });
        assert_eq!(phases(&lines), ["start", "bulkdelete-start", "bulkdelete-end", "bulkdelete-start", "bulkdelete-end", "cleanup-start", "cleanup-end"], "{lines:#?}");
        let op = op_id().to_string();
        for l in &lines {
            assert_eq!((field(l, "index"), field(l, "table"), field(l, "op"), field(l, "kind")), (index.to_string().as_str(), table.to_string().as_str(), op.as_str(), "vacuum"), "{l}");
        }
        // what each line observed: the first lines see the index as it was, the end lines as it is
        let (gen1, segs1) = (meta_of("pd_idx").generation, manifest_of("pd_idx").segments.len());
        assert!(gen1 > gen0, "the bulk delete flushed and excluded");
        assert_eq!((field(&lines[0], "generation"), field(&lines[0], "segments")), (gen0.to_string().as_str(), segs0.to_string().as_str()), "{}", lines[0]);
        assert_eq!((field(&lines[6], "generation"), field(&lines[6], "segments")), (gen1.to_string().as_str(), segs1.to_string().as_str()), "{}", lines[6]);
        // what the callbacks returned
        let end = &lines[2];
        assert_eq!((field(end, "tuples_removed"), field(end, "estimated_count")), (removed.to_string().as_str(), "false"), "{end}");
        assert_eq!(field(&lines[6], "pages_free"), manifest_of("pd_idx").free.len().to_string(), "{}", lines[6]);
        for key in ["num_pages", "num_index_tuples", "tuples_removed", "estimated_count", "pages_free"] {
            assert!(lines[2].contains(&format!(" {key}=")) && lines[6].contains(&format!(" {key}=")), "{key}: {lines:#?}");
        }
        assert!(!lines[0].contains("num_pages"), "only an end line carries the result: {}", lines[0]);
        // the commit ends it, with the last generation and segments
        lines = log_lines(PREFIX, || crate::maintenance::transaction_ended(true));
        assert_eq!(phases(&lines), ["end"], "{lines:#?}");
        assert_eq!((field(&lines[0], "generation"), field(&lines[0], "segments"), field(&lines[0], "op")), (gen1.to_string().as_str(), segs1.to_string().as_str(), op.as_str()));
        assert!(log_lines(PREFIX, || crate::maintenance::transaction_ended(true)).is_empty(), "the entry left the map");
    }

    /// How an operation that doesn't finish ends: `incomplete` at commit if its cleanup never
    /// ended, `abort` at abort whatever it did; a cleanup with no bulk delete is an operation of
    /// its own (cleanup only); ANALYZE's cleanup is none.
    #[pg_test]
    fn vacuum_operation_endings() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let dead: HashSet<u64> = HashSet::new();
        let lines = log_lines(PREFIX, || {
            as_vacuum(|| {
                bulk_delete("pd_idx", &dead);
            });
            crate::maintenance::transaction_ended(true);
        });
        assert_eq!(phases(&lines), ["start", "bulkdelete-start", "bulkdelete-end", "incomplete"], "{lines:#?}");
        let lines = log_lines(PREFIX, || {
            as_vacuum(|| {
                bulk_delete("pd_idx", &dead);
                cleanup("pd_idx");
            });
            crate::maintenance::transaction_ended(false);
        });
        assert_eq!(phases(&lines), ["start", "bulkdelete-start", "bulkdelete-end", "cleanup-start", "cleanup-end", "abort"], "{lines:#?}");
        let lines = log_lines(PREFIX, || {
            as_vacuum(|| cleanup("pd_idx"));
            crate::maintenance::transaction_ended(true);
        });
        assert_eq!(phases(&lines), ["start", "cleanup-start", "cleanup-end", "end"], "cleanup only: {lines:#?}");
        let lines = log_lines(PREFIX, || {
            analyze_only_cleanup("pd_idx");
            crate::maintenance::transaction_ended(true);
        });
        assert!(lines.is_empty(), "ANALYZE alone is no operation: {lines:#?}");
    }

    /// A validation pass (`CREATE INDEX CONCURRENTLY`): a bulk delete in a backend that isn't a
    /// VACUUM. Its `end` is logged where the bulk delete returns and its entry leaves, so the
    /// transaction's end logs nothing for it (I24: no second, `incomplete`, record).
    #[pg_test]
    fn validation_ends_at_its_bulk_delete() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        pd_batch(1001);
        let lines = log_lines(PREFIX, || {
            bulk_delete("pd_idx", &HashSet::new());
        });
        assert_eq!(phases(&lines), ["start", "bulkdelete-start", "bulkdelete-end", "end"], "{lines:#?}");
        for l in &lines {
            assert_eq!(field(l, "kind"), "validate", "{l}");
        }
        assert!(lines[2].contains(" num_pages="), "{}", lines[2]);
        assert!(!lines[3].contains("num_pages"), "{}", lines[3]);
        assert_eq!(crate::maintenance::current_op(table_oid("pd_idx")), 0, "the entry left the map");
        assert!(log_lines(PREFIX, || crate::maintenance::transaction_ended(true)).is_empty(), "no second record");
        assert!(log_lines(PREFIX, || crate::maintenance::transaction_ended(false)).is_empty(), "none at abort");
    }

    /// A validation that fails inside its bulk delete is left in the map and ends `abort`.
    #[pg_test]
    fn validation_that_fails_aborts() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        pd_batch(1001);
        crate::maintenance::begin(&open_named("pd_idx"), crate::maintenance::Callback::BulkDelete);
        assert_ne!(crate::maintenance::current_op(table_oid("pd_idx")), 0);
        let lines = log_lines(PREFIX, || crate::maintenance::transaction_ended(false));
        assert_eq!(phases(&lines), ["abort"], "{lines:#?}");
        assert_eq!(field(&lines[0], "kind"), "validate", "{lines:#?}");
    }

    /// Two bitbm25 indexes of one table, their callbacks interleaved as the rounds of a VACUUM
    /// with little memory do them: two operations sharing one op id, each with its own start and
    /// end, neither losing the other's state (I14).
    #[pg_test]
    fn two_indexes_keep_separate_operations() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        Spi::run("CREATE INDEX pd_idx2 ON pd USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864)").unwrap();
        pd_batch(1001);
        let dead: HashSet<u64> = HashSet::new();
        let lines = log_lines(PREFIX, || {
            as_vacuum(|| {
                bulk_delete("pd_idx", &dead);
                bulk_delete("pd_idx2", &dead);
                bulk_delete("pd_idx", &dead);
                bulk_delete("pd_idx2", &dead);
                cleanup("pd_idx");
                cleanup("pd_idx2");
            });
            crate::maintenance::transaction_ended(true);
        });
        let (a, b) = (table_oid("pd_idx").to_string(), table_oid("pd_idx2").to_string());
        let of = |i: &str| lines.iter().filter(|l| field(l, "index") == i).map(|l| field(l, "phase")).collect::<Vec<_>>();
        let want = ["start", "bulkdelete-start", "bulkdelete-end", "bulkdelete-start", "bulkdelete-end", "cleanup-start", "cleanup-end", "end"];
        assert_eq!((of(&a), of(&b)), (want.to_vec(), want.to_vec()), "{lines:#?}");
        let ops: HashSet<&str> = lines.iter().map(|l| field(l, "op")).collect();
        assert_eq!(ops, HashSet::from([op_id().to_string().as_str()]), "one op id for the table's operation: {lines:#?}");
        let tables: HashSet<&str> = lines.iter().map(|l| field(l, "table")).collect();
        assert_eq!(tables, HashSet::from([table_oid("pd").to_string().as_str()]));
    }

    /// `current_op`: this transaction's op id while an operation on the index is open, 0 for an
    /// index with none.
    #[pg_test]
    fn current_op_names_the_open_operation() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        Spi::run("CREATE INDEX pd_idx2 ON pd USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        let (a, b) = (table_oid("pd_idx"), table_oid("pd_idx2"));
        assert_eq!((crate::maintenance::current_op(a), crate::maintenance::current_op(b)), (0, 0));
        as_vacuum(|| {
            cleanup("pd_idx");
        });
        assert_eq!((crate::maintenance::current_op(a), crate::maintenance::current_op(b)), (op_id(), 0));
        crate::maintenance::transaction_ended(true);
        assert_eq!(crate::maintenance::current_op(a), 0);
    }

    /// A swap made inside a VACUUM's callbacks carries its operation's id and `who=vacuum`; one
    /// made outside any operation carries 0.
    #[pg_test]
    fn swaps_carry_the_operation() {
        pd_table();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        for from in [1001, 1051, 1101] {
            pd_batch(from);
            crate::test_helpers::flush_all("pd_idx");
        }
        let lines = log_lines("bitbm25 ", || {
            as_vacuum(|| cleanup("pd_idx"));
        });
        let op = op_id().to_string();
        let swaps: Vec<&String> = lines.iter().filter(|l| l.starts_with("bitbm25 swap:")).collect();
        assert!(swaps.iter().any(|l| field(l, "kind") == "merge"), "four small segments merge: {lines:#?}");
        for l in &swaps {
            assert_eq!((field(l, "who"), field(l, "op")), ("vacuum", op.as_str()), "{l}");
        }
        // inside the operation's lines: after its start, before nothing that ended it
        let first = lines.iter().position(|l| l.starts_with("bitbm25 maintenance:")).unwrap();
        assert_eq!(field(&lines[first], "phase"), "start");
        assert!(lines.iter().position(|l| l.starts_with("bitbm25 swap:")).unwrap() > first, "{lines:#?}");
        // a flush outside any operation (this one ended with its transaction)
        crate::maintenance::transaction_ended(true);
        pd_batch(1151);
        let outside = log_lines("bitbm25 swap:", || crate::test_helpers::flush_all("pd_idx"));
        assert_eq!((field(&outside[0], "who"), field(&outside[0], "op")), ("other", "0"), "{outside:#?}");
    }

    /// The lines follow `bitbm25.trace_swaps`, as every line of the trace does: off, the callbacks
    /// begin no operation and log none, and `current_op` is 0.
    #[pg_test]
    fn maintenance_lines_follow_trace_swaps() {
        pd_table();
        let index = table_oid("pd_idx");
        let lines = log_lines(PREFIX, || {
            as_vacuum(|| {
                bulk_delete("pd_idx", &HashSet::new());
                cleanup("pd_idx");
            });
            crate::maintenance::transaction_ended(true);
        });
        assert!(lines.is_empty(), "off: {lines:#?}");
        assert_eq!(crate::maintenance::current_op(index), 0);
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let lines = log_lines(PREFIX, || as_vacuum(|| cleanup("pd_idx")));
        assert_eq!(phases(&lines), ["start", "cleanup-start", "cleanup-end"], "on: {lines:#?}");
        // an operation begun with the trace off ends quietly if it is switched on meanwhile
        crate::maintenance::transaction_ended(true);
        Spi::run("SET bitbm25.trace_swaps = off").unwrap();
        as_vacuum(|| cleanup("pd_idx"));
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        crate::maintenance::finish(&open_named("pd_idx"), crate::maintenance::Callback::Cleanup, &pg_sys::IndexBulkDeleteResult::default());
        assert!(log_lines(PREFIX, || crate::maintenance::transaction_ended(true)).is_empty());
    }

    /// The refused merge's LOG line names its output's chain id (M2), or says there was none.
    #[pg_test]
    fn refused_merge_line_names_the_output() {
        let l = crate::vacuum::refused_line("pd_idx", Some(42));
        assert!(l.starts_with("bitbm25 index pd_idx: a merge's swap was refused") && l.ends_with(" output=42"), "{l}");
        assert!(crate::vacuum::refused_line("pd_idx", None).ends_with(" output=none"));
    }
}
