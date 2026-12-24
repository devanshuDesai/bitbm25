//! Tests of execution and scale (piece 5, Part B): the maintenance options (Task B1) and parallel builds
//! (Task B5). A pg_test runs in one transaction, where VACUUM can't: flushes and merges go through
//! `pending::flush_all` and `vacuum::cleanup` directly (`cleanup` below).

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
        // serial builds: the file counts are one scanner's (parallel_build_target_count has workers)
        Spi::run("ANALYZE t; SET max_parallel_maintenance_workers = 0").unwrap();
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

    // ---- Task B5: parallel builds ----

    /// `name (id int, title text, body text, n int, meta jsonb)` with `rows` rows and the table's
    /// `parallel_workers` 2; with `paths_after`, rows past it bring jsonb keys `k0`..`k4` too.
    fn wide(name: &str, rows: usize, paths_after: Option<usize>) {
        let extra = paths_after.map_or(String::new(), |p| format!(" || CASE WHEN i > {p} THEN jsonb_build_object('k' || (i % 5), 'v' || (i % 11)) ELSE '{{}}'::jsonb END"));
        Spi::run(&format!(
            "CREATE TABLE {name} (id int, title text, body text, n int, meta jsonb);
             INSERT INTO {name} SELECT i, 'w' || (i % 50) || ' w' || (i % 13),
                 (SELECT string_agg('t' || ((i::bigint * k * 7919 + k * k) % 300), ' ') FROM generate_series(1, 3 + i % 20) k),
                 i % 1000,
                 jsonb_build_object('color', (ARRAY['red', 'green', 'blue'])[1 + i % 3], 'size', i % 7){extra}
             FROM generate_series(1, {rows}) i;
             ALTER TABLE {name} SET (parallel_workers = 2)"
        ))
        .unwrap();
    }

    fn wide_index(name: &str, with: &str) {
        Spi::run(&format!("CREATE INDEX {name}_idx ON {name} USING bitbm25 (title, body, n, meta) WITH ({WS}, positions = true{with})")).unwrap();
    }

    /// 40 queries over `wide`'s columns: OR, AND, phrases (two words of a row's body), `n`
    /// filters, `meta` paths.
    fn wide_queries() -> Vec<String> {
        let mut q = Vec::new();
        for i in 0..8u64 {
            let (a, b) = (i * 37 % 300, i * 91 % 300 + 1);
            let r = i * 1000 + 17; // its body starts with these two words
            let (p1, p2) = ((r * 7919 + 1) % 300, (r * 2 * 7919 + 4) % 300);
            q.push(format!("body ==> 't{a} OR t{b}'"));
            q.push(format!("body ==> 't{a} AND t{b}'"));
            q.push(format!("body ==> '\"t{p1} t{p2}\"'"));
            q.push(format!("body ==> 't{a} OR t{b}' AND n < {}", 100 + i * 100));
            q.push(format!("title ==> 'w{}' AND meta->>'color' ==> '{}'", i * 6, ["red", "green", "blue"][i as usize % 3]));
        }
        q
    }

    /// Every matching row's (id, score bits) of `cond` on `table`.
    fn scored_where(table: &str, cond: &str) -> BTreeMap<i32, u32> {
        let sql = format!("SELECT id, bitbm25.score(ctid) FROM {table} WHERE {cond}");
        Spi::connect(|c| c.select(&sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect())
    }

    /// Both tables answer `queries` alike, and most of them match something.
    fn same_answers(a: &str, b: &str, queries: &[String]) {
        let mut matched = 0;
        for q in queries {
            let (x, y) = (scored_where(a, q), scored_where(b, q));
            assert_eq!(x, y, "{q}");
            matched += usize::from(!x.is_empty());
        }
        assert!(matched * 4 >= queries.len() * 3, "only {matched} of {} queries match", queries.len());
    }

    /// The summary NOTICE of the last build, taken.
    fn summary() -> Option<String> {
        crate::build::LAST_SUMMARY.lock().unwrap().take()
    }

    fn desc_of(index: &str) -> std::sync::Arc<crate::descriptor::Descriptor> {
        let r = open_named(index);
        crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r))
    }

    /// A parallel build (two workers and the leader) answers as a serial one: 40 queries' rows and
    /// score bits equal; its summary NOTICE names the workers.
    #[pg_test]
    fn parallel_build_equals_serial() {
        wide("b", 30_000, None);
        Spi::run("CREATE TABLE s AS SELECT * FROM b; ANALYZE b; ANALYZE s").unwrap();
        Spi::run("SET maintenance_work_mem = '96MB'; SET bitbm25.build_summary_min_duration = 0; SET max_parallel_maintenance_workers = 2").unwrap();
        summary();
        crate::build::WORKERS_LAUNCHED.store(0, Relaxed);
        wide_index("b", "");
        assert_eq!(crate::build::WORKERS_LAUNCHED.load(Relaxed), 2);
        let notice = summary().expect("a summary");
        assert!(notice.starts_with("bitbm25 build: 30000 rows, ") && notice.contains(", 2 workers, ") && notice.ends_with(" s"), "{notice}");
        Spi::run("SET max_parallel_maintenance_workers = 0").unwrap();
        crate::build::WORKERS_LAUNCHED.store(0, Relaxed);
        wide_index("s", "");
        assert_eq!(crate::build::WORKERS_LAUNCHED.load(Relaxed), 0, "built serially");
        assert!(summary().expect("a summary").contains(", 0 workers, "));
        assert_eq!(manifest_of("b_idx").segments.iter().map(|s| s.rows).sum::<u64>(), 30_000);
        same_answers("b", "s", &wide_queries());
    }

    /// `target_segment_count` holds in a parallel build: the participants' files are dealt into
    /// that many segments. `bitbm25.enable_parallel_build = off` builds serially whatever Postgres
    /// planned.
    #[pg_test]
    fn parallel_build_target_count() {
        wide("b", 30_000, None);
        Spi::run("ANALYZE b; SET maintenance_work_mem = '96MB'; SET max_parallel_maintenance_workers = 2").unwrap();
        for (switch, launched) in [("on", 2), ("off", 0)] {
            Spi::run(&format!("SET bitbm25.enable_parallel_build = {switch}")).unwrap();
            crate::build::WORKERS_LAUNCHED.store(0, Relaxed);
            wide_index("b", ", target_segment_count = 3");
            assert_eq!(crate::build::WORKERS_LAUNCHED.load(Relaxed), launched, "enable_parallel_build = {switch}");
            assert_eq!(segments("b_idx"), 3, "enable_parallel_build = {switch}");
            assert_eq!(manifest_of("b_idx").segments.iter().map(|s| s.rows).sum::<u64>(), 30_000);
            Spi::run("DROP INDEX b_idx").unwrap();
        }
    }

    /// A participant that meets jsonb paths the pre-pass didn't see (it saw 100 rows) restarts the
    /// build serially (R16): the index ends with the serial build's paths and answers.
    #[pg_test]
    fn parallel_build_restart() {
        wide("b", 30_000, Some(100));
        Spi::run("CREATE TABLE s AS SELECT * FROM b; ANALYZE b; ANALYZE s; SET maintenance_work_mem = '96MB'").unwrap();
        crate::build::TEST_PREPASS_ROWS.store(100, Relaxed);
        Spi::run("SET max_parallel_maintenance_workers = 2").unwrap();
        crate::build::WORKERS_LAUNCHED.store(0, Relaxed);
        let restarts = crate::build::RESTARTS.load(Relaxed);
        wide_index("b", "");
        assert_eq!(crate::build::WORKERS_LAUNCHED.load(Relaxed), 2);
        assert_eq!(crate::build::RESTARTS.load(Relaxed), restarts + 1, "restarted once");
        Spi::run("SET max_parallel_maintenance_workers = 0").unwrap();
        wide_index("s", "");
        crate::build::TEST_PREPASS_ROWS.store(-1, Relaxed);
        let paths = |index: &str| -> std::collections::BTreeSet<String> { desc_of(index).paths.iter().map(|p| format!("{p:?}")).collect() };
        assert_eq!(paths("b_idx"), paths("s_idx"));
        let names: std::collections::BTreeSet<String> = desc_of("b_idx").paths.iter().map(|p| p.path.join(".")).collect();
        assert_eq!(names, ["color", "k0", "k1", "k2", "k3", "k4", "size"].map(String::from).into());
        assert_eq!(manifest_of("b_idx").segments.iter().map(|s| s.rows).sum::<u64>(), 30_000);
        let mut queries = wide_queries();
        queries.extend((0..5).map(|k| format!("meta->>'k{k}' ==> 'v{}'", k * 2 + 1)));
        same_answers("b", "s", &queries);
    }

    /// One table gives one index: the same descriptor and segment bytes whatever share of the table
    /// each scanner of a build took, and from REINDEX. Indexes with columns and jsonb paths, with
    /// paths found only during the build (the pre-pass saw 100 rows), of only a jsonb column whose
    /// two keys' texts are about as long (each scanner's rows can say another is the longer), of no
    /// text at all, with `partition_by`, and over HOT chains, whose rows a scan doesn't meet in the
    /// order of the ids they are indexed under.
    /// (`target_segment_count` fixes the number of segments, which depends on the scanners' shares
    /// too.)
    #[pg_test]
    fn builds_of_one_table_are_the_same() {
        wide("b", 20_000, None);
        wide("p", 20_000, Some(5_000)); // every scanner is at work when one meets the first of k0 to k4
        Spi::run(&format!(
            "CREATE TABLE h (id int, body text, note int) WITH (fillfactor = 60);
             INSERT INTO h SELECT i, 'w' || i % 7 || repeat(' f', i % 9), 0 FROM generate_series(1, 20000) i;
             UPDATE h SET note = 1 WHERE id % 3 = 0;
             CREATE TABLE n AS SELECT * FROM b;
             CREATE TABLE j AS SELECT jsonb_build_object('a', repeat('x ', i * 7919 % 1013 % 16), 'b', repeat('y ', i * 7907 % 1019 % 16)) meta FROM generate_series(1, 20000) i;
             ALTER TABLE b SET (parallel_workers = 4); ALTER TABLE p SET (parallel_workers = 4);
             ALTER TABLE h SET (parallel_workers = 4); ALTER TABLE n SET (parallel_workers = 4);
             ALTER TABLE j SET (parallel_workers = 4);
             ANALYZE b; ANALYZE p; ANALYZE h; SET maintenance_work_mem = '256MB'"
        ))
        .unwrap();
        let one = format!("WITH ({WS}, positions = true, target_segment_count = 1)");
        let ranges = format!("WITH ({WS}, partition_by = 'n', target_segment_count = 4)");
        let indexes = [
            ("columns and paths", "b", format!("(title, body, n, meta) {one}"), 1),
            ("paths found during the build", "p", format!("(body, meta) {one}"), 1),
            ("only jsonb", "j", format!("(meta) {one}"), 1),
            ("no text", "b", format!("(n) {one}"), 1),
            ("no text, ranges", "b", format!("(id, n) {ranges}"), 4),
            ("ranges from statistics", "b", format!("(body, n) {ranges}"), 4),
            ("ranges from a sample", "n", format!("(body, n) {ranges}"), 4),
            ("HOT chains", "h", format!("(body) {one}"), 1),
            ("HOT chains, no text", "h", format!("(id) {one}"), 1),
        ];
        let mut other = Vec::new();
        for (what, table, columns, segments) in indexes {
            crate::build::TEST_PREPASS_ROWS.store(if table == "p" { 100 } else { -1 }, Relaxed);
            let built = || (desc_of("i").encode(), crate::testing::segment_bytes(&open_named("i")));
            let mut first = None;
            for workers in [0, 2, 4, 2, 4, 2, 4] {
                Spi::run(&format!("SET max_parallel_maintenance_workers = {workers}")).unwrap();
                crate::build::WORKERS_LAUNCHED.store(0, Relaxed);
                Spi::run(&format!("CREATE INDEX i ON {table} USING bitbm25 {columns}")).unwrap();
                assert_eq!(crate::build::WORKERS_LAUNCHED.load(Relaxed), workers, "{what}");
                let got = built();
                assert_eq!(got.1.len(), segments, "{what}");
                let first = first.get_or_insert_with(|| got.clone());
                if got != *first {
                    other.push(format!("{what}, {workers} workers: {}", if got.0 == first.0 { "segments" } else { "descriptor" }));
                }
                Spi::run("REINDEX INDEX i").unwrap();
                if built() != *first {
                    other.push(format!("{what}, REINDEX with {workers} workers"));
                }
                Spi::run("DROP INDEX i").unwrap();
            }
        }
        crate::build::TEST_PREPASS_ROWS.store(-1, Relaxed);
        assert!(other.is_empty(), "other than the serial build's: {other:#?}");
    }

    /// By default (one minute) a short build says nothing.
    #[pg_test]
    fn build_summary_default_quiet() {
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.build_summary_min_duration").unwrap().as_deref(), Some("1min"));
        table("t");
        insert("t", 0, 1_000, 5);
        summary();
        Spi::run(&format!("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH ({WS})")).unwrap();
        assert_eq!(summary(), None);
    }

    /// `pg_stat_progress_create_index` names the build's subphases.
    #[pg_test]
    fn phase_names() {
        for (n, name) in [(1, "initializing"), (2, "scanning table"), (3, "merging segments"), (4, "publishing segments")] {
            let got = Spi::get_one::<String>(&format!("SELECT pg_indexam_progress_phasename((SELECT oid FROM pg_am WHERE amname = 'bitbm25'), {n})")).unwrap();
            assert_eq!(got.as_deref(), Some(name), "phase {n}");
        }
        let past = Spi::get_one::<String>("SELECT pg_indexam_progress_phasename((SELECT oid FROM pg_am WHERE amname = 'bitbm25'), 5)").unwrap();
        assert_eq!(past, None);
    }
}
