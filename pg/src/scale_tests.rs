//! Tests of execution and scale (piece 5): the maintenance options (Task B1). A pg_test runs in one
//! transaction, where VACUUM can't: flushes and merges go through `pending::flush_all` and
//! `vacuum::cleanup` directly (`cleanup` below).

use pgrx::prelude::*;

use crate::testing::open_named;

/// `amvacuumcleanup` on `index` as VACUUM calls it: a flush, `merge_all`, recycling.
pub(crate) fn cleanup(index: &str) {
    let rel = open_named(index);
    let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), ..Default::default() };
    // SAFETY: the arguments VACUUM passes: the open index and no earlier result.
    unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
}

/// The pending list of `index` flushed into one segment.
pub(crate) fn flush(index: &str) {
    let rel = open_named(index);
    let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
    crate::pending::flush_all(&rel, &guard);
}

#[pgrx::pg_schema]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering::Relaxed;

    use pgrx::prelude::*;

    use super::{cleanup, flush};
    use crate::testing::{assert_matches_oracle, manifest_of, open_named};

    /// `n` rows of the oracle's corpus (seed `seed`) appended to `table (id int, body text)`, ids
    /// from `from + 1`.
    fn insert(table: &str, from: usize, n: usize, seed: u64) {
        insert_len(table, from, n, seed, 40);
    }

    /// `insert` with documents of 3 to `max_len + 2` words.
    fn insert_len(table: &str, from: usize, n: usize, seed: u64, max_len: u64) {
        let docs = bitbm25::oracle::corpus(n, seed, max_len);
        for (c, chunk) in docs.chunks(1000).enumerate() {
            let values: Vec<String> = chunk.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", from + c * 1000 + i + 1)).collect();
            Spi::run(&format!("INSERT INTO {table} VALUES {}", values.join(","))).unwrap();
        }
    }

    fn table(name: &str) {
        Spi::run(&format!("CREATE TABLE {name} (id int, body text)")).unwrap();
    }

    /// The segment count `bitbm25.index_info` reports.
    fn segments(index: &str) -> i64 {
        Spi::get_one::<i32>(&format!("SELECT (bitbm25.index_info('{index}'::regclass)->'segments'->>'count')::int")).unwrap().unwrap() as i64
    }

    /// SQLSTATE, message, detail and hint of the error `sql` raises.
    fn fields(sql: &str) -> Vec<String> {
        let block = format!(
            "CREATE OR REPLACE FUNCTION pg_temp.diag() RETURNS text[] LANGUAGE plpgsql AS $f$
             DECLARE s text; m text; d text; h text;
             BEGIN
               EXECUTE {};
               RETURN NULL;
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT, d = PG_EXCEPTION_DETAIL, h = PG_EXCEPTION_HINT;
               RETURN ARRAY[s, m, d, h];
             END $f$",
            pgrx::spi::quote_literal(sql)
        );
        Spi::run(&block).unwrap();
        Spi::get_one::<Vec<Option<String>>>("SELECT pg_temp.diag()").unwrap().unwrap_or_else(|| panic!("no error from {sql}")).into_iter().map(|f| f.unwrap_or_default()).collect()
    }

    /// Every matching row's (id, score bits) of `q` on `table`.
    fn scored(table: &str, q: &str) -> BTreeMap<i32, u32> {
        let sql = format!("SELECT id, bitbm25.score(ctid) FROM {table} WHERE body ==> {}", pgrx::spi::quote_literal(q));
        Spi::connect(|c| c.select(&sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect())
    }

    const WS: &str = "tokenizer = 'whitespace'";

    // ---- Task B1: target_segment_count and max_merged_segment_size ----

    /// Both options are set and reset with ALTER INDEX and change no stored byte: no REINDEX.
    #[pg_test]
    fn maintenance_options_without_reindex() {
        table("t");
        insert("t", 0, 2_000, 11);
        Spi::run(&format!("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH ({WS})")).unwrap();
        let before = scored("t", "t1 OR t7");
        Spi::run("ALTER INDEX t_idx SET (target_segment_count = 4, max_merged_segment_size = 1024)").unwrap();
        assert_eq!(scored("t", "t1 OR t7"), before, "answered without reindex-required");
        let stored = Spi::get_one::<Vec<String>>("SELECT reloptions FROM pg_class WHERE relname = 't_idx'").unwrap().unwrap();
        assert!(stored.contains(&"target_segment_count=4".into()) && stored.contains(&"max_merged_segment_size=1024".into()), "{stored:?}");
        let o = crate::options::from_relation(&open_named("t_idx"));
        assert_eq!((o.target_segment_count, o.max_merged_segment_kb), (Some(4), Some(1024)));
        Spi::run("ALTER INDEX t_idx RESET (target_segment_count, max_merged_segment_size)").unwrap();
        let o = crate::options::from_relation(&open_named("t_idx"));
        assert_eq!((o.target_segment_count, o.max_merged_segment_kb), (None, None));
        assert_eq!(scored("t", "t1 OR t7"), before);
    }

    /// A build makes `target_segment_count` segments, from many memory-cut files (1 MB, which a
    /// quarter of these rows, about a million words, exceeds) or from the row cuts of ruling R26
    /// (64 MB: one file per quarter of the planner's estimate).
    #[pg_test]
    fn build_into_target_segments() {
        table("t");
        insert_len("t", 0, 20_000, 13, 400);
        Spi::run("ANALYZE t").unwrap();
        for (mem, files) in [("1MB", None), ("64MB", Some(4))] {
            Spi::run(&format!("SET maintenance_work_mem = '{mem}'")).unwrap();
            crate::build::FILES.store(0, Relaxed);
            crate::build::CUTS.store(0, Relaxed);
            Spi::run(&format!("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH ({WS}, target_segment_count = 4)")).unwrap();
            let (written, cuts) = (crate::build::FILES.load(Relaxed), crate::build::CUTS.load(Relaxed));
            match files {
                Some(n) => assert_eq!((written, cuts), (n, 0), "{mem}: the row cuts only"),
                None => assert!(written > 4 && cuts > 0, "{mem}: {written} files, {cuts} at memory"),
            }
            assert_eq!(segments("t_idx"), 4, "{mem}");
            let rows: Vec<u64> = manifest_of("t_idx").segments.iter().map(|s| s.rows).collect();
            assert_eq!(rows.iter().sum::<u64>(), 20_000, "{mem}: {rows:?}");
            if files.is_some() {
                assert_eq!(rows, [5_000; 4], "{mem}: equal parts");
            }
            assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term("t1".into()), 50);
            Spi::run("DROP INDEX t_idx").unwrap();
        }
    }

    /// Merges never take an index below `target_segment_count` (ten flushed segments merge down
    /// to four, not to one), and its rows stay whole.
    #[pg_test]
    fn merges_keep_target() {
        table("t");
        Spi::run(&format!("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH ({WS}, target_segment_count = 4)")).unwrap();
        for i in 0..10 {
            insert("t", i * 200, 200, 100 + i as u64);
            flush("t_idx");
        }
        assert_eq!(segments("t_idx"), 10);
        cleanup("t_idx");
        assert_eq!(segments("t_idx"), 4, "merged down to the target, not below it");
        assert_eq!(manifest_of("t_idx").segments.iter().map(|s| s.rows).sum::<u64>(), 2_000);
        for w in ["t1", "t5", "t30"] {
            assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term(w.into()), 30);
        }
        // and without the option the same flushes merge to one
        Spi::run("ALTER INDEX t_idx RESET (target_segment_count)").unwrap();
        cleanup("t_idx");
        assert_eq!(segments("t_idx"), 1);
    }

    /// `max_merged_segment_size` (kB) bounds a merge's inputs: flushes of about 37 kB never merge
    /// under 64 kB, and smaller ones merge into segments of at most 64 kB.
    #[pg_test]
    fn merged_size_capped() {
        const CAP: u64 = 64 * 1024;
        for (name, rows, merges) in [("big", 1_000, false), ("small", 60, true)] {
            table(name);
            Spi::run(&format!("CREATE INDEX {name}_idx ON {name} USING bitbm25 (body) WITH ({WS}, max_merged_segment_size = 64)")).unwrap();
            let index = format!("{name}_idx");
            for i in 0..10 {
                insert(name, i * rows, rows, 200 + i as u64);
                flush(&index);
            }
            let flushed: Vec<(u64, u64)> = manifest_of(&index).segments.iter().map(|s| (s.chain.chain_id, s.chain.bytes)).collect();
            let (lo, hi) = (flushed.iter().map(|f| f.1).min().unwrap(), flushed.iter().map(|f| f.1).max().unwrap());
            if merges {
                assert!(2 * hi <= CAP, "{name}: flushes of {lo}..{hi} bytes: two fit the cap");
            } else {
                assert!(2 * lo > CAP && hi <= CAP, "{name}: flushes of {lo}..{hi} bytes: no two fit the cap");
            }
            cleanup(&index);
            let after = manifest_of(&index).segments;
            let merged: Vec<u64> = after.iter().filter(|s| !flushed.iter().any(|f| f.0 == s.chain.chain_id)).map(|s| s.chain.bytes).collect();
            assert!(merged.iter().all(|&b| b <= CAP), "{name}: merged segments of {merged:?} bytes");
            assert_eq!(!merged.is_empty(), merges, "{name}: {} segments, merged {merged:?}", after.len());
            assert_eq!(after.iter().map(|s| s.rows).sum::<u64>(), 10 * rows as u64);
            assert_matches_oracle(name, "body", &index, &bitbm25::Query::Term("t1".into()), 30);
        }
    }

    /// Below the minimum: Postgres's own reloption range error (22023).
    #[pg_test]
    fn merged_size_minimum() {
        table("t");
        let f = fields("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (max_merged_segment_size = 63)");
        assert_eq!(f[..2], ["22023", "value 63 out of bounds for option \"max_merged_segment_size\""]);
    }

    #[pg_test]
    fn target_count_minimum() {
        table("t");
        let f = fields("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (target_segment_count = 0)");
        assert_eq!(f[..2], ["22023", "value 0 out of bounds for option \"target_segment_count\""]);
    }

    /// The options change segments, never answers: 20 queries' rows and score bits over an index
    /// with them (four built segments, then flushes and merges) equal those of one without.
    #[pg_test]
    fn options_leave_answers() {
        table("a");
        insert("a", 0, 6_000, 17);
        Spi::run("CREATE TABLE b AS SELECT * FROM a; ANALYZE a; ANALYZE b").unwrap();
        Spi::run(&format!("CREATE INDEX a_idx ON a USING bitbm25 (body) WITH ({WS})")).unwrap();
        Spi::run(&format!("CREATE INDEX b_idx ON b USING bitbm25 (body) WITH ({WS}, target_segment_count = 4, max_merged_segment_size = 64)")).unwrap();
        assert_eq!((segments("a_idx"), segments("b_idx")), (1, 4));
        for (i, t) in ["a", "b"].iter().enumerate() {
            for f in 0..3 {
                insert(t, 6_000 + f * 100, 100, 300 + f as u64);
                flush(&format!("{t}_idx"));
            }
            if i == 1 {
                cleanup("b_idx");
            }
        }
        assert!(segments("b_idx") >= 4);
        let queries: Vec<String> = (0..20).map(|i| match i % 4 {
            0 => format!("t{i}"),
            1 => format!("t{i} OR t{}", i * 7 + 3),
            2 => format!("t{} t{}", i % 5, i % 3),
            _ => format!("[t{i}, t{}] AND NOT t0", i + 1),
        }).collect();
        for q in &queries {
            let (a, b) = (scored("a", q), scored("b", q));
            assert!(!a.is_empty(), "{q} matches");
            assert_eq!(a, b, "{q}");
        }
    }

    /// TIN's `initial_segment_count` stays refused (ruling R21), its HINT naming the option that
    /// sets a build's segments.
    #[pg_test]
    fn initial_segment_count_hint() {
        table("t");
        let f = fields("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (initial_segment_count = 4)");
        assert_eq!((f[0].as_str(), f[1].as_str()), ("0A000", "index option initial_segment_count is not supported yet"), "{f:?}");
        assert!(f[3].contains("target_segment_count") && f[3].ends_with("See bitbm25 error option-unsupported."), "{f:?}");
    }
}
