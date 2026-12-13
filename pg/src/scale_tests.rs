//! Tests of execution and scale (wave 4, Part A): `EXPLAIN ANALYZE`'s counters (A4), read streams
//! (A5), index-only output (A6), the LIMIT hint below foreign-key joins (A7), pending delta reuse
//! (A8), prewarm (A9). A pg_test runs in one transaction, where VACUUM can't: `cleanup` calls its index side as
//! VACUUM does.

#[pgrx::pg_schema]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use pgrx::prelude::*;

    use crate::testing::{manifest_of, meta_of, open_named};

    /// VACUUM's index cleanup of `index`: the pending rows flushed, merges, recycling.
    fn cleanup(index: &str) {
        let rel = open_named(index);
        let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index, no earlier result.
        unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
    }

    /// t(id, body): 2,000 rows of words w0–w99, a bitbm25 index on body.
    fn t_table() {
        Spi::run(
            "CREATE TABLE t (id int, body text);
             INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100 FROM generate_series(1, 2000) g;
             CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace'); ANALYZE t",
        )
        .unwrap();
    }

    const TOP: &str = "SELECT id FROM t WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10";

    /// EXPLAIN's output as text (FORMAT XML's `xml` through PL/pgSQL, which takes it as text).
    fn explain(options: &str, sql: &str) -> String {
        let q = format!("EXPLAIN ({options}) {sql}");
        let q = if options.contains("XML") {
            Spi::run("CREATE OR REPLACE FUNCTION pg_temp.explain_text(q text) RETURNS SETOF text LANGUAGE plpgsql AS $f$ DECLARE r text; BEGIN FOR r IN EXECUTE q LOOP RETURN NEXT r; END LOOP; END $f$").unwrap();
            format!("SELECT pg_temp.explain_text({})", pgrx::spi::quote_literal(&q))
        } else {
            q
        };
        Spi::connect(|c| c.select(&q, None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    fn analyze(sql: &str) -> String {
        explain("ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF", sql)
    }

    /// The first bitbm25 node of `EXPLAIN (ANALYZE, FORMAT JSON)`'s plan.
    fn scan_node(sql: &str) -> serde_json::Value {
        fn find(n: &serde_json::Value) -> Option<serde_json::Value> {
            if n.get("Custom Plan Provider").and_then(|p| p.as_str()).is_some_and(|p| p.starts_with("bitbm25")) {
                return Some(n.clone());
            }
            n.get("Plans")?.as_array()?.iter().find_map(find)
        }
        let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")).unwrap().unwrap().0;
        find(&plan[0]["Plan"]).unwrap_or_else(|| panic!("no bitbm25 node: {plan}"))
    }

    /// The value of `label` in EXPLAIN's text output (`label: n`), if it is there.
    fn property(text: &str, label: &str) -> Option<i64> {
        text.lines().find_map(|l| l.trim().strip_prefix(&format!("{label}: "))?.parse().ok())
    }

    const PROPERTIES: [&str; 12] = [
        "Segments",
        "Segments Pruned",
        "Blocks Scored",
        "Blocks Skipped By Bound",
        "Blocks Skipped By Filter",
        "Rows Scored",
        "Searches",
        "Heap Fetches",
        "Heap Pages",
        "Cache Files Mapped",
        "Cache Files Built",
        "Pending Rows Searched",
    ];

    /// Every counter, in every format, typed: an ordered top 10 fetches 10 rows in one search.
    #[pg_test]
    fn explain_counters_every_format() {
        t_table();
        // the ordered scan's counters are what's checked; at random_page_cost 4 the Sort over the
        // unordered scan prices below it on t's 11 pages (D4's ledger: a pricing loss, 1.3x slower)
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let n = scan_node(TOP);
        for p in PROPERTIES {
            assert!(n[p].is_i64(), "{p}: {n}");
        }
        assert_eq!(n["Heap Fetches"], 10, "{n}");
        assert_eq!(n["Searches"], 1, "{n}");
        assert!(n["Segments"].as_i64().unwrap() >= 1 && n["Rows Scored"].as_i64().unwrap() > 0, "{n}");
        let text = analyze(TOP);
        assert_eq!(property(&text, "Heap Fetches"), Some(10), "{text}");
        assert_eq!(property(&text, "Searches"), Some(1), "{text}");
        let xml = explain("ANALYZE, FORMAT XML", TOP);
        assert!(xml.contains("<Heap-Fetches>10</Heap-Fetches>") && xml.contains("<Searches>1</Searches>"), "{xml}");
        let yaml = explain("ANALYZE, FORMAT YAML", TOP);
        assert!(yaml.contains("Heap Fetches: 10\n") && yaml.contains("Searches: 1\n"), "{yaml}");
        // the heap pages are the fetched rows' distinct blocks
        let pages: i64 = Spi::get_one(&format!("SELECT count(DISTINCT (ctid::text::point)[0]) FROM t WHERE id IN ({TOP})")).unwrap().unwrap();
        assert_eq!(n["Heap Pages"], pages, "{n}");
    }

    /// M-5, beside the pins of `explain_counters_every_format` and `read_ahead_within_buffered`: TOP's
    /// default plan, unpinned (at random_page_cost 4 a Sort over the unordered scan on t's 11 pages,
    /// D4's ledger), returns a top 10 by score: ten distinct rows in score order whose scores are the
    /// ten best of every match's. Which of the rows tied at the tenth score come, and in what order
    /// among themselves, is left to the plan, as SQL leaves it.
    #[pg_test]
    fn top_rows_unpinned() {
        t_table();
        let scores: std::collections::HashMap<i32, f32> = Spi::connect(|c| {
            c.select("SELECT id, bitbm25.score(ctid) FROM t WHERE body ==> 'w1'", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap())).collect()
        });
        let got: Vec<i32> = Spi::connect(|c| c.select(TOP, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        assert_eq!(got.len(), 10, "{got:?}");
        assert_eq!(got.iter().collect::<std::collections::HashSet<_>>().len(), 10, "{got:?}");
        let mine: Vec<f32> = got.iter().map(|id| scores[id]).collect();
        assert!(mine.windows(2).all(|w| w[0] >= w[1]), "in score order: {mine:?}");
        let mut best: Vec<f32> = scores.values().copied().collect();
        best.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(mine.iter().map(|s| s.to_bits()).collect::<Vec<_>>(), best[..10].iter().map(|s| s.to_bits()).collect::<Vec<_>>(), "the ten best scores");
    }

    /// Searches count only under ANALYZE: neither the query alone nor a plain EXPLAIN counts one.
    #[pg_test]
    fn counters_only_when_instrumented() {
        t_table();
        let counted = || crate::scan::exec::COUNTED_SEARCHES.load(Relaxed);
        let before = counted();
        Spi::connect(|c| c.select(TOP, None, &[]).unwrap().len());
        explain("COSTS OFF", TOP);
        assert_eq!(counted(), before);
        analyze(TOP);
        assert_eq!(counted(), before + 1);
        let text = explain("COSTS OFF", TOP);
        assert!(!text.contains("Rows Scored") && !text.contains("Heap Fetches"), "{text}");
    }

    /// The count and the aggregate scans count as the row scan does.
    #[pg_test]
    fn count_and_aggregate_counters() {
        t_table();
        let text = analyze("SELECT count(*) FROM t WHERE body ==> 'w1'");
        assert!(text.contains("Custom Scan (bitbm25 count)"), "{text}");
        assert!(property(&text, "Segments").unwrap() > 0 && property(&text, "Rows Scored").unwrap() > 0, "{text}");
        assert_eq!(property(&text, "Searches"), Some(1), "{text}");
        Spi::run("CREATE INDEX t_idx2 ON t USING bitbm25 (body, id) WITH (tokenizer = 'whitespace'); DROP INDEX t_idx").unwrap();
        let q = "SELECT sum(id), max(id) FROM t WHERE body ==> 'w1'";
        let text = analyze(q);
        assert!(text.contains("Custom Scan (bitbm25 count)"), "{text}");
        assert!(property(&text, "Segments").unwrap() > 0 && property(&text, "Rows Scored").unwrap() > 0, "{text}");
        let sum: i64 = Spi::get_one(q).unwrap().unwrap();
        let want: i64 = Spi::get_one("SELECT sum(id) FROM t WHERE body ~ '(^| )w1( |$)'").unwrap().unwrap();
        assert_eq!(sum, want);
    }

    /// The pending rows a search reads.
    #[pg_test]
    fn pending_rows_searched() {
        t_table();
        assert_eq!(property(&analyze(TOP), "Pending Rows Searched"), Some(0));
        Spi::run("INSERT INTO t SELECT g, 'w1 w2' FROM generate_series(3001, 3030) g").unwrap();
        assert_eq!(meta_of("t_idx").pending.rows, 30);
        let text = analyze(TOP);
        assert_eq!(property(&text, "Pending Rows Searched"), Some(30), "{text}");
        let text = analyze("SELECT count(*) FROM t WHERE body ==> 'w1'");
        assert_eq!(property(&text, "Pending Rows Searched"), Some(30), "{text}");
    }

    /// The cache files a scan maps and builds: every segment's after this backend forgets them,
    /// none the next time; a missing one built. (A plain EXPLAIN first, so the planner's own
    /// reads of the segments' statistics, which map them too and are planning's work, are done.)
    #[pg_test]
    fn cache_files_counters() {
        t_table();
        Spi::run("INSERT INTO t SELECT g, 'w1 w2' FROM generate_series(3001, 3200) g").unwrap();
        cleanup("t_idx");
        let segments = manifest_of("t_idx").segments.len() as i64;
        assert!(segments >= 1);
        explain("COSTS OFF", TOP);
        crate::view::forget(&open_named("t_idx"));
        let text = analyze(TOP);
        assert_eq!(property(&text, "Cache Files Mapped"), Some(segments), "{text}");
        assert_eq!(property(&text, "Cache Files Built"), Some(0), "{text}");
        let text = analyze(TOP);
        assert_eq!(property(&text, "Cache Files Mapped"), Some(0), "{text}");
        let rel = open_named("t_idx");
        crate::view::forget(&rel);
        let e = &manifest_of("t_idx").segments[0];
        std::fs::remove_file(crate::cache::segment_path(&rel, meta_of("t_idx").incarnation, e)).unwrap();
        let text = analyze(TOP);
        assert_eq!(property(&text, "Cache Files Built"), Some(1), "{text}");
        assert_eq!(property(&text, "Cache Files Mapped"), Some(segments), "{text}");
    }

    /// A user who may not see the table's statistics (row-level security; no SELECT on a column
    /// the scan reads) sees the heap counters, not the engine's.
    #[pg_test]
    fn counters_hidden_under_rls() {
        t_table();
        Spi::run(
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON t USING (id % 2 = 0);
             CREATE ROLE bitbm25_policy; GRANT SELECT ON t TO bitbm25_policy; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_policy;
             CREATE ROLE bitbm25_ids; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_ids;
             CREATE VIEW v AS SELECT id FROM t WHERE body ==> 'w1'; GRANT SELECT ON v TO bitbm25_ids; ALTER TABLE t DISABLE ROW LEVEL SECURITY",
        )
        .unwrap();
        let q = "SELECT id FROM t WHERE body ==> 'w1' LIMIT 5";
        let text = analyze(q);
        assert!(property(&text, "Rows Scored").is_some() && !text.contains("Engine Counters"), "{text}");
        Spi::run("ALTER TABLE t ENABLE ROW LEVEL SECURITY; SET ROLE bitbm25_policy").unwrap();
        let text = analyze(q);
        assert!(text.contains("Custom Scan (bitbm25)"), "{text}");
        assert!(text.contains("Engine Counters: hidden (row-level security)") && property(&text, "Rows Scored").is_none() && property(&text, "Pending Rows Searched").is_none(), "{text}");
        assert!(property(&text, "Heap Fetches").is_some_and(|n| n > 0), "{text}");
        Spi::run("RESET ROLE; ALTER TABLE t DISABLE ROW LEVEL SECURITY; GRANT SELECT (id) ON t TO bitbm25_ids; SET ROLE bitbm25_ids").unwrap();
        let text = analyze("SELECT id FROM v LIMIT 5");
        assert!(text.contains("Custom Scan (bitbm25)"), "{text}");
        assert!(text.contains("Engine Counters: hidden (row-level security)") && property(&text, "Rows Scored").is_none(), "{text}");
        assert!(property(&text, "Heap Fetches").is_some(), "{text}");
    }

    /// A multi-source scan: its probes and each source's rows (Query shape's), and the counters.
    #[pg_test]
    fn multi_source_counters() {
        Spi::run(
            "CREATE TABLE c (id int, title text, body text);
             INSERT INTO c SELECT g, 'x' || g % 3, 'y' || g % 5 FROM generate_series(1, 100) g;
             CREATE INDEX ix_t ON c USING bitbm25 (title); CREATE INDEX ix_b ON c USING bitbm25 (body); ANALYZE c",
        )
        .unwrap();
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = Some(vec!["ix_t".into()]));
        let text = analyze("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1'");
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = None);
        Spi::run("RESET bitbm25.debug_multi_index").unwrap();
        assert!(text.contains("Custom Scan (bitbm25 multi)") && text.contains("Combine: intersect"), "{text}");
        assert!(text.contains("Rows Read: ix_t 34") && property(&text, "Probes").is_some(), "{text}");
        // 7 rows match both: each one returned or filtered out was fetched
        let removed = property(&text, "Rows Removed by Filter").unwrap_or(0);
        assert!(property(&text, "Segments").is_some_and(|n| n > 0) && property(&text, "Heap Fetches") == Some(7 + removed), "{text}");
    }

    /// s(id, body, n, x): 2,000 rows (fillfactor 50), a bitbm25 index on (body, n); 500 rows
    /// HOT-updated on x (not indexed), 100 deleted, none vacuumed.
    fn s_table() {
        Spi::run(
            "CREATE TABLE s (id int, body text, n int, x int) WITH (fillfactor = 50);
             INSERT INTO s SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100, g % 37, 0 FROM generate_series(1, 2000) g;
             CREATE INDEX s_idx ON s USING bitbm25 (body, n) WITH (tokenizer = 'whitespace'); ANALYZE s;
             UPDATE s SET x = 1 WHERE id % 4 = 0; DELETE FROM s WHERE id % 20 = 1",
        )
        .unwrap();
        let hot: i64 = Spi::get_one("SELECT n_tup_hot_upd FROM pg_stat_xact_user_tables WHERE relname = 's'").unwrap().unwrap();
        assert!(hot > 0, "no HOT update");
    }

    /// Each row of `sql`: its id and, if it selects one, its score's bits.
    fn rows(sql: &str) -> Vec<(i32, Option<u32>)> {
        Spi::connect(|c| {
            let t = c.select(sql, None, &[]).unwrap();
            let scored = t.columns().unwrap() > 1;
            t.map(|r| (r.get::<i32>(1).unwrap().unwrap(), scored.then(|| r.get::<f32>(2).unwrap().unwrap().to_bits()))).collect()
        })
    }

    /// The same rows, scores and order with the read stream on as off.
    fn stream_equals_fetch(sql: &str) -> usize {
        Spi::run("SET bitbm25.enable_read_stream = off").unwrap();
        let off = rows(sql);
        Spi::run("SET bitbm25.enable_read_stream = on").unwrap();
        let on = rows(sql);
        Spi::run("RESET bitbm25.enable_read_stream").unwrap();
        assert_eq!(on, off, "{sql}");
        on.len()
    }

    /// Unordered, best first with and without a LIMIT, by a covered column, with a leaf in the
    /// quals: the stream fetches what `index_fetch_tuple` does, HOT chains and dead rows included.
    #[pg_test]
    fn read_stream_equals_fetch() {
        s_table();
        let mut n = 0;
        for k in 0..20 {
            let q = format!("body ==> 'w{k}'");
            n += stream_equals_fetch(&format!("SELECT id FROM s WHERE {q}"));
            stream_equals_fetch(&format!("SELECT id, bitbm25.score(ctid) FROM s WHERE {q}"));
            stream_equals_fetch(&format!("SELECT id, bitbm25.score(ctid) FROM s WHERE {q} ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
            stream_equals_fetch(&format!("SELECT id, bitbm25.score(ctid) FROM s WHERE {q} ORDER BY bitbm25.score(ctid) DESC"));
            stream_equals_fetch(&format!("SELECT id FROM s WHERE {q} ORDER BY n, id"));
            stream_equals_fetch(&format!("SELECT id FROM s WHERE body ==> 'w{k}' OR body ==> 'w{}' AND id > 5", k + 1));
        }
        assert!(n > 500, "{n}");
        // many batches (each at most effective_io_concurrency rows), the stream reset at each
        let many = stream_equals_fetch("SELECT id, bitbm25.score(ctid) FROM s WHERE body ==> 'w1 OR w2 OR w3 OR w4 OR w5 OR w6 OR w7 OR w8' ORDER BY bitbm25.score(ctid) DESC");
        assert!(many >= 400, "{many}");
    }

    /// An unordered scan's heap pages are its rows' distinct blocks.
    #[pg_test]
    fn read_stream_heap_pages() {
        t_table();
        Spi::run("SET bitbm25.enable_read_stream = on").unwrap();
        let text = analyze("SELECT id FROM t WHERE body ==> 'w1'");
        Spi::run("RESET bitbm25.enable_read_stream").unwrap();
        let pages: i64 = Spi::get_one("SELECT count(DISTINCT (ctid::text::point)[0]) FROM t WHERE body ==> 'w1'").unwrap().unwrap();
        assert_eq!(property(&text, "Heap Pages"), Some(pages), "{text}");
    }

    /// Reading ahead never forces the cursor to refill: a top 10 searches once.
    #[pg_test]
    fn read_ahead_within_buffered() {
        t_table();
        // the ordered scan's read-ahead is what's checked (pinned as explain_counters_every_format)
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        Spi::run("SET bitbm25.enable_read_stream = on").unwrap();
        let text = analyze(TOP);
        assert_eq!(property(&text, "Searches"), Some(1), "{text}");
        assert_eq!(property(&text, "Heap Fetches"), Some(10), "{text}");
    }

    /// With no I/O concurrency the stream reads one block at a time, and the rows are the same.
    #[pg_test]
    fn read_stream_io_concurrency_zero() {
        s_table();
        Spi::run("SET effective_io_concurrency = 0").unwrap();
        for k in 0..5 {
            stream_equals_fetch(&format!("SELECT id, bitbm25.score(ctid) FROM s WHERE body ==> 'w{k}' ORDER BY bitbm25.score(ctid) DESC"));
            stream_equals_fetch(&format!("SELECT id FROM s WHERE body ==> 'w{k}'"));
        }
    }

    /// u: a covered column of every kind index-only output returns, and some it doesn't; 2,000 rows
    /// holding NULLs, -0, NaN and infinities.
    fn u_table() {
        Spi::run(
            r#"CREATE TABLE u (id int, i2 int2, i8 int8, f4 float4, f8 float8, n numeric(10,2), na numeric, b bool, d date, ts timestamp, tz timestamptz,
                 uu uuid, k text COLLATE "C", v varchar, r int4range, ia int4[], x int, body text);
             INSERT INTO u SELECT g, CASE WHEN g % 13 > 0 THEN (g % 100)::int2 END, g * 1000000007::int8,
                 CASE g % 50 WHEN 0 THEN '-0'::float4 WHEN 1 THEN 'NaN' WHEN 2 THEN 'Infinity' ELSE g / 7.0 END,
                 CASE WHEN g % 13 = 0 THEN NULL WHEN g % 40 = 0 THEN '-0'::float8 WHEN g % 40 = 1 THEN '-Infinity' ELSE g / 3.0 END,
                 CASE WHEN g % 13 > 0 THEN g / 8.0 END, g / 8.0, g % 3 = 0, DATE '2020-01-01' + g,
                 CASE WHEN g % 13 > 0 THEN TIMESTAMP '2020-01-01' + g * INTERVAL '1 hour' END,
                 CASE g % 30 WHEN 0 THEN 'infinity'::timestamptz ELSE TIMESTAMPTZ '2020-01-01 00:00+00' + g * INTERVAL '1 minute' END,
                 CASE WHEN g % 13 > 0 THEN md5(g::text)::uuid END,
                 CASE WHEN g % 13 = 0 THEN NULL WHEN g % 19 = 0 THEN '' WHEN g % 19 = 1 THEN 'naïve' WHEN g % 19 = 2 THEN '日本' ELSE 'k' || g % 17 END, 'v' || g % 5,
                 CASE WHEN g % 13 = 0 THEN NULL WHEN g % 23 = 0 THEN 'empty'::int4range ELSE int4range(g, g + 10) END, ARRAY[g, NULL], g,
                 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100
               FROM generate_series(1, 2000) g;
             CREATE INDEX u_idx ON u USING bitbm25 (body, id, i2, i8, f4, f8, n, na, b, d, ts, tz, uu, k bitbm25_keyword_ops, v bitbm25_keyword_ops, r, ia)
               WITH (tokenizer = 'whitespace');
             ANALYZE u"#,
        )
        .unwrap();
    }

    /// Every column index-only output returns, `k` also as its bytes.
    const U_COLS: &str = "id, i2, i8, f4, f8, n, b, d, ts, tz, uu, k, k::bytea, v, r";

    /// `sql`'s rows as text, in order.
    fn texts(sql: &str) -> Vec<String> {
        Spi::connect(|c| c.select(&format!("SELECT q::text FROM ({sql}) q"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect())
    }

    /// `sql`'s rows with index-only output on (planned: checked) and off: equal.
    fn index_only_equals_heap(sql: &str) -> usize {
        Spi::run("SET bitbm25.enable_index_only = on").unwrap();
        let plan = explain("COSTS OFF", sql);
        assert!(plan.contains("Output From Index:"), "{sql}\n{plan}");
        let on = texts(sql);
        Spi::run("SET bitbm25.enable_index_only = off").unwrap();
        let off = texts(sql);
        Spi::run("RESET bitbm25.enable_index_only").unwrap();
        assert_eq!(on, off, "{sql}");
        on.len()
    }

    /// Every column of every kind, from the index (every page all-visible), equals the heap's: unordered, best
    /// first with and without a LIMIT, by a covered column, with the score.
    #[pg_test]
    fn index_only_values_exact() {
        u_table();
        crate::scale::TEST_ALL_VISIBLE.store(1, Relaxed);
        let mut n = 0;
        for w in ["w1", "w7", "w13 OR w2", "w0"] {
            let q = format!("body ==> '{w}'");
            n += index_only_equals_heap(&format!("SELECT {U_COLS} FROM u WHERE {q}"));
            index_only_equals_heap(&format!("SELECT {U_COLS}, bitbm25.score(ctid) FROM u WHERE {q} ORDER BY bitbm25.score(ctid) DESC LIMIT 50"));
            index_only_equals_heap(&format!("SELECT {U_COLS}, bitbm25.score(ctid) FROM u WHERE {q} ORDER BY bitbm25.score(ctid) DESC"));
            index_only_equals_heap(&format!("SELECT {U_COLS} FROM u WHERE {q} ORDER BY i8 DESC, id LIMIT 30"));
            index_only_equals_heap(&format!("SELECT {U_COLS} FROM u WHERE {q} AND i2 > 20 AND k IS NOT NULL"));
        }
        assert!(n > 100, "{n}");
        // no heap fetch: every page reads all-visible
        Spi::run("SET bitbm25.enable_index_only = on").unwrap();
        let text = analyze(&format!("SELECT {U_COLS} FROM u WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 50"));
        assert_eq!(property(&text, "Heap Fetches"), Some(0), "{text}");
        // half the pages all-visible: the rest fetched, the values the same
        crate::scale::TEST_ALL_VISIBLE.store(2, Relaxed);
        let text = analyze(&format!("SELECT {U_COLS} FROM u WHERE body ==> 'w1'"));
        assert!(property(&text, "Heap Fetches").is_some_and(|f| f > 0), "{text}");
        for w in ["w1", "w13 OR w2"] {
            index_only_equals_heap(&format!("SELECT {U_COLS} FROM u WHERE body ==> '{w}'"));
            index_only_equals_heap(&format!("SELECT {U_COLS}, bitbm25.score(ctid) FROM u WHERE body ==> '{w}' ORDER BY bitbm25.score(ctid) DESC"));
        }
        crate::scale::TEST_ALL_VISIBLE.store(0, Relaxed);
    }

    /// A leaf left in the quals is read from its stored truth: planned index-only, the rows the
    /// heap's; a query text taken from the row is not.
    #[pg_test]
    fn index_only_leaf_in_quals() {
        u_table();
        crate::scale::TEST_ALL_VISIBLE.store(1, Relaxed);
        index_only_equals_heap("SELECT id, i8 FROM u WHERE body ==> 'w1' OR body ==> 'w2'");
        index_only_equals_heap("SELECT id, i8 FROM u WHERE body ==> 'w1' OR body ==> 'w2' AND id > 5");
        index_only_equals_heap("SELECT id, bitbm25.score(ctid) FROM u WHERE (body ==> 'w1' OR body ==> 'w2') AND i2 < 50 ORDER BY bitbm25.score(ctid) DESC LIMIT 20");
        Spi::run("SET bitbm25.enable_index_only = on").unwrap();
        let plan = explain("COSTS OFF", "SELECT id FROM u WHERE body ==> k");
        assert!(!plan.contains("Output From Index"), "{plan}");
        crate::scale::TEST_ALL_VISIBLE.store(0, Relaxed);
    }

    /// Read ahead through the stream, each row's values are its own (its location's, not the
    /// cursor's latest): every page all-visible, then half.
    #[cfg(feature = "pg18")]
    #[pg_test]
    fn index_only_read_ahead() {
        u_table();
        Spi::run("SET bitbm25.enable_read_stream = on; SET effective_io_concurrency = 16").unwrap();
        for mode in [1, 2] {
            crate::scale::TEST_ALL_VISIBLE.store(mode, Relaxed);
            let n = index_only_equals_heap(&format!("SELECT {U_COLS}, bitbm25.score(ctid) FROM u WHERE body ==> 'w1 OR w2 OR w3 OR w4 OR w5' ORDER BY bitbm25.score(ctid) DESC LIMIT 200"));
            assert_eq!(n, 200);
        }
        crate::scale::TEST_ALL_VISIBLE.store(0, Relaxed);
    }

    /// Plans that must read the heap: no `Output From Index`.
    #[pg_test]
    fn index_only_not_planned() {
        u_table();
        Spi::run("SET bitbm25.enable_index_only = on").unwrap();
        let not = |sql: &str| {
            let plan = explain("COSTS OFF", sql);
            assert!(!plan.contains("Output From Index"), "{sql}\n{plan}");
        };
        let w = "WHERE body ==> 'w1'";
        assert!(explain("COSTS OFF", &format!("SELECT id FROM u {w}")).contains("Output From Index: id"));
        not(&format!("SELECT ctid, id FROM u {w}"));
        not(&format!("SELECT id FROM u {w} AND ctid > '(1,1)'"));
        not(&format!("SELECT id FROM u {w} FOR UPDATE"));
        not(&format!("UPDATE u SET i2 = 0 {w}"));
        not(&format!("SELECT body FROM u {w}"));
        not(&format!("SELECT ia FROM u {w}"));
        not(&format!("SELECT na FROM u {w}"));
        not(&format!("SELECT x FROM u {w}"));
        not(&format!("SELECT u FROM u {w}"));
        not(&format!("SELECT id, bitbm25.score(ctid, dense_ratio => NULL, k1 => 2) FROM u {w}"));
        not(&format!("SELECT id, bitbm25.max_score(ctid) FROM u {w}"));
        // no column of the row at all: the heap path, its plan as with the switch off
        let none = format!("SELECT 1 FROM u {w}");
        not(&none);
        let on = texts(&none);
        Spi::run("SET bitbm25.enable_index_only = off").unwrap();
        assert_eq!(on, texts(&none));
        not(&format!("SELECT id FROM u {w}"));
        Spi::run("SET bitbm25.enable_index_only = on; SET enable_indexonlyscan = off").unwrap();
        not(&format!("SELECT id FROM u {w}"));
    }

    /// authors(id pk, name) 200 rows; `posts`-like table `name` (author_id declared `fk`) 5,000
    /// rows, a bitbm25 index on (body, id, author_id).
    fn posts_table(name: &str, fk: &str) {
        Spi::run(&format!(
            "CREATE TABLE {name} (id int, author_id int {fk}, body text);
             INSERT INTO {name} SELECT g, 1 + g % 200, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 5000) g;
             CREATE INDEX {name}_idx ON {name} USING bitbm25 (body, id, author_id) WITH (tokenizer = 'whitespace');
             ANALYZE {name}"
        ))
        .unwrap();
    }

    fn fk_tables() {
        Spi::run("CREATE TABLE authors (id int PRIMARY KEY, name text); INSERT INTO authors SELECT g, 'a' || g FROM generate_series(1, 200) g; ANALYZE authors").unwrap();
        posts_table("posts", "NOT NULL REFERENCES authors");
        Spi::run("SET bitbm25.enable_join_limit_hint = on").unwrap();
    }

    const JOIN: &str = "SELECT p.id, a.name FROM posts p JOIN authors a ON a.id = p.author_id WHERE p.body ==> 'w1' ORDER BY bitbm25.score(p.ctid) DESC LIMIT 10";

    /// `sql`'s rows (as text) with the hint on and off: equal.
    fn hint_equals_off(sql: &str) {
        let on = texts(sql);
        Spi::run("SET bitbm25.enable_join_limit_hint = off").unwrap();
        let off = texts(sql);
        Spi::run("SET bitbm25.enable_join_limit_hint = on").unwrap();
        assert_eq!(on, off, "{sql}");
        assert!(!on.is_empty(), "{sql}");
    }

    #[pg_test]
    fn join_hint_applies() {
        fk_tables();
        let plan = explain("COSTS OFF", JOIN);
        assert!(plan.contains("Join Limit Hint: 10"), "{plan}");
        hint_equals_off(JOIN);
        Spi::run("SET bitbm25.enable_join_limit_hint = off").unwrap();
        let plan = explain("COSTS OFF", JOIN);
        assert!(!plan.contains("Join Limit Hint"), "{plan}");
    }

    #[pg_test]
    fn join_hint_refused() {
        fk_tables();
        posts_table("posts_null", "REFERENCES authors");
        posts_table("posts_nv", "NOT NULL");
        Spi::run("ALTER TABLE posts_nv ADD FOREIGN KEY (author_id) REFERENCES authors NOT VALID").unwrap();
        posts_table("posts_def", "NOT NULL REFERENCES authors DEFERRABLE");
        let refused = |sql: &str| {
            let plan = explain("COSTS OFF", sql);
            assert!(!plan.contains("Join Limit Hint"), "{sql}\n{plan}");
        };
        let from = "FROM posts p JOIN authors a ON a.id = p.author_id WHERE p.body ==> 'w1'";
        let top = "ORDER BY bitbm25.score(p.ctid) DESC";
        refused(&format!("SELECT p.id, a.name FROM posts p LEFT JOIN authors a ON a.id = p.author_id WHERE p.body ==> 'w1' {top} LIMIT 10"));
        for t in ["posts_null", "posts_nv", "posts_def"] {
            refused(&format!("SELECT p.id, a.name FROM {t} p JOIN authors a ON a.id = p.author_id WHERE p.body ==> 'w1' {top} LIMIT 10"));
        }
        refused(&format!("SELECT p.id, a.name {from} AND a.name <> 'x' {top} LIMIT 10"));
        refused(&format!("SELECT p.id, a.name {from} {top} FETCH FIRST 10 ROWS WITH TIES"));
        refused(&format!("SELECT p.id, a.name {from} {top} LIMIT 10 FOR UPDATE"));
        refused(&format!("SELECT DISTINCT p.id, a.name, bitbm25.score(p.ctid) {from} {top} LIMIT 10"));
        refused(&format!("SELECT a.name, count(*) {from} GROUP BY a.name, bitbm25.score(p.ctid) {top} LIMIT 10"));
        refused(&format!("SELECT p.id, row_number() OVER () {from} {top} LIMIT 10"));
        refused(&format!("SELECT p.id, generate_series(1, 2) {from} {top} LIMIT 10"));
        refused(&format!("SELECT p.id, a.name FROM posts p JOIN authors a ON p.author_id = a.id + 0 WHERE p.body ==> 'w1' {top} LIMIT 10"));
        Spi::run("CREATE INDEX authors_idx ON authors USING bitbm25 (name) WITH (tokenizer = 'whitespace')").unwrap();
        refused(&format!("SELECT p.id, a.name {from} AND a.name ==> 'a1' ORDER BY bitbm25.score(p.ctid) + bitbm25.score(a.ctid) DESC LIMIT 10"));
        Spi::run("DROP INDEX authors_idx").unwrap();
        // row-level security on authors, for a role it applies to
        Spi::run(
            "CREATE ROLE bitbm25_hint_reader; GRANT SELECT ON authors, posts TO bitbm25_hint_reader; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_hint_reader;
             ALTER TABLE authors ENABLE ROW LEVEL SECURITY; CREATE POLICY everyone ON authors USING (true);
             SET ROLE bitbm25_hint_reader",
        )
        .unwrap();
        refused(JOIN);
        Spi::run("RESET ROLE").unwrap();
    }

    /// (startup, total) of `sql`'s first plan node whose line holds `node`.
    fn node_costs(sql: &str, node: &str) -> (f64, f64) {
        let plan = explain("COSTS ON", sql);
        let l = plan.lines().find(|l| l.contains(node)).unwrap_or_else(|| panic!("no {node}: {plan}"));
        let (a, b) = l[l.find("cost=").unwrap() + 5..].split(' ').next().unwrap().split_once("..").unwrap();
        (a.parse().unwrap(), b.parse().unwrap())
    }

    /// M-1: under the join limit hint the scan is priced as the same top k alone (`limit_hint`'s,
    /// D4's Y): its run holds its k rows' heap and passes, scaled by rows/k, so the Limit above the
    /// join (each scan row joining one author) pays them whole. With the hint off it costs what it
    /// costs with no LIMIT.
    #[pg_test]
    fn join_hint_prices_the_k_rows() {
        fk_tables();
        Spi::run("SET LOCAL enable_hashjoin = off; SET LOCAL enable_mergejoin = off; SET LOCAL enable_sort = off").unwrap();
        let alone = |tail: &str| node_costs(&format!("SELECT p.id FROM posts p WHERE p.body ==> 'w1' ORDER BY bitbm25.score(p.ctid) DESC{tail}"), "Custom Scan");
        assert!(explain("COSTS OFF", JOIN).contains("Join Limit Hint: 10"));
        assert_eq!(node_costs(JOIN, "Custom Scan"), alone(" LIMIT 10"), "the hinted scan");
        Spi::run("SET LOCAL bitbm25.enable_join_limit_hint = off").unwrap();
        assert_eq!(node_costs(JOIN, "Custom Scan"), alone(""), "the scan without the hint");
    }

    /// A foreign key the rows don't keep (written with triggers off): the hint only sizes the first
    /// search; the cursor searches again, and the rows are the plan's without it.
    #[pg_test]
    fn join_hint_violated_fk() {
        fk_tables();
        Spi::run(
            "SET session_replication_role = replica;
             INSERT INTO posts SELECT 10000 + g, 99999, 'w1 w1 w1 w1 w1 w1 w1 w1' FROM generate_series(1, 20) g;
             RESET session_replication_role",
        )
        .unwrap();
        assert!(explain("COSTS OFF", JOIN).contains("Join Limit Hint: 10"));
        hint_equals_off(JOIN);
        let text = analyze(JOIN);
        assert!(property(&text, "Searches").is_some_and(|n| n >= 2), "{text}");
    }

    /// Under a nested loop the scan stops with the LIMIT: one search, about k rows fetched.
    #[pg_test]
    fn join_hint_nested_loop_stops() {
        fk_tables();
        Spi::run("SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        let text = analyze(JOIN);
        assert!(text.contains("Nested Loop") && text.contains("Join Limit Hint: 10"), "{text}");
        assert!(property(&text, "Heap Fetches").is_some_and(|n| n <= 20), "{text}");
        assert_eq!(property(&text, "Searches"), Some(1), "{text}");
    }

    /// pd(id, body): 1,000 rows built, an index whose pending rows never flush on their own.
    fn pd_table() {
        Spi::run(
            "CREATE TABLE pd (id int, body text);
             INSERT INTO pd SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100 FROM generate_series(1, 1000) g;
             CREATE INDEX pd_idx ON pd USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864)",
        )
        .unwrap();
    }

    /// Fifty more rows of pd, from `from`.
    fn pd_batch(from: i32) {
        Spi::run(&format!("INSERT INTO pd SELECT g, 'w' || g % 100 || ' w' || g * 3 % 100 || ' z' || g % 7 FROM generate_series({from}, {}) g", from + 49)).unwrap();
    }

    /// Twenty queries' (id, score bits) on `table`, every match best first.
    fn pd_answers(table: &str) -> Vec<Vec<(i32, Option<u32>)>> {
        (0..20).map(|k| rows(&format!("SELECT id, bitbm25.score(ctid) FROM {table} WHERE body ==> 'w{} OR z{}' ORDER BY bitbm25.score(ctid) DESC, id", k * 5, k % 7))).collect()
    }

    /// pd's answers equal a freshly built index's over a copy of it.
    fn pd_equals_fresh() {
        let got = pd_answers("pd");
        Spi::run("DROP TABLE IF EXISTS pd2; CREATE TABLE pd2 AS SELECT * FROM pd; CREATE INDEX pd2_idx ON pd2 USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert_eq!(got, pd_answers("pd2"));
    }

    fn builds() -> (u64, u64) {
        (crate::view::PENDING_BUILDS.load(Relaxed), crate::view::PENDING_DELTA_BUILDS.load(Relaxed))
    }

    /// Five batches of 50 rows: the base built at the first, a delta at the second, the base again
    /// at the third (its delta, 100 rows, would exceed the 50-row base), deltas at the fourth and
    /// fifth; the answers a fresh index's every time.
    #[pg_test]
    fn pending_delta_equals_fresh() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let mut seen = Vec::new();
        for b in 0..5 {
            pd_batch(1001 + 50 * b);
            let before = builds();
            pd_equals_fresh();
            let after = builds();
            seen.push((after.0 - before.0, after.1 - before.1));
        }
        assert_eq!(seen, [(1, 0), (0, 1), (1, 0), (0, 1), (0, 1)]);
    }

    /// A flush between batches (the generation moves): the base is built again.
    #[pg_test]
    fn pending_delta_across_flush() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        pd_batch(1001);
        pd_equals_fresh();
        let rel = crate::testing::open_named("pd_idx");
        {
            let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
            crate::pending::flush_all(&rel, &guard).sync();
        }
        pd_batch(1051);
        let before = builds();
        pd_equals_fresh();
        let after = builds();
        assert_eq!((after.0 - before.0, after.1 - before.1), (1, 0));
    }

    /// The switch off: no delta, the answers the same.
    #[pg_test]
    fn pending_reuse_off() {
        pd_table();
        let before = builds();
        for b in 0..3 {
            pd_batch(1001 + 50 * b);
            pd_equals_fresh();
        }
        assert_eq!(builds().1, before.1);
    }

    /// `sql`'s error as the current role: (SQLSTATE, bitbm25 error id from its HINT, if any).
    fn refusal(tag: &str, sql: &str) -> (String, String) {
        Spi::run(&format!(
            "CREATE OR REPLACE FUNCTION pg_temp.refusal_{tag}() RETURNS text[] LANGUAGE plpgsql AS $f$
             DECLARE s text; h text;
             BEGIN
               EXECUTE {};
               RETURN NULL;
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, h = PG_EXCEPTION_HINT;
               RETURN ARRAY[s, h];
             END $f$",
            pgrx::spi::quote_literal(sql)
        ))
        .unwrap();
        let f: Vec<String> = Spi::get_one::<Vec<Option<String>>>(&format!("SELECT pg_temp.refusal_{tag}()")).unwrap().expect("no error").into_iter().map(|x| x.unwrap_or_default()).collect();
        let id = f[1].rsplit("See bitbm25 error ").next().unwrap_or("").trim_end_matches('.').to_string();
        (f[0].clone(), id)
    }

    fn one(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    /// The bytes it reads: every cache file's; with `'all'` the index's pages too; a missing file
    /// built again first.
    #[pg_test]
    fn prewarm_returns_bytes() {
        t_table();
        Spi::run("INSERT INTO t SELECT g, 'w' || g % 100 FROM generate_series(2001, 2200) g").unwrap();
        cleanup("t_idx");
        let cache = one("SELECT bitbm25.cache_bytes('t_idx')");
        assert!(cache > 0);
        assert_eq!(one("SELECT bitbm25.prewarm('t_idx')"), cache);
        assert_eq!(one("SELECT bitbm25.prewarm('t_idx', 'all')"), cache + one("SELECT pg_relation_size('t_idx')"));
        let rel = open_named("t_idx");
        let meta = meta_of("t_idx");
        let path = crate::cache::segment_path(&rel, meta.incarnation, &manifest_of("t_idx").segments[0]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(one("SELECT bitbm25.prewarm('t_idx')"), cache);
        assert!(path.exists());
    }

    #[pg_test]
    fn prewarm_refusals() {
        t_table();
        assert_eq!(refusal("mode", "SELECT bitbm25.prewarm('t_idx', 'x')"), ("22023".into(), "invalid-input".into()));
        Spi::run("CREATE INDEX t_btree ON t (id)").unwrap();
        assert_eq!(refusal("btree", "SELECT bitbm25.prewarm('t_btree')").1, "not-a-bitbm25-index");
        Spi::run("CREATE ROLE bitbm25_pw; SET ROLE bitbm25_pw").unwrap();
        assert_eq!(refusal("noexec", "SELECT bitbm25.prewarm('t_idx')").0, "42501");
        Spi::run("RESET ROLE; GRANT EXECUTE ON FUNCTION bitbm25.prewarm(regclass, text) TO bitbm25_pw; SET ROLE bitbm25_pw").unwrap();
        assert_eq!(refusal("nosel", "SELECT bitbm25.prewarm('t_idx')").1, "permission-denied");
        Spi::run("RESET ROLE").unwrap();
    }
}
