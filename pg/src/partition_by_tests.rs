//! Tests of `partition_by` (wave 4, Part C, spec §5): the option, the descriptor's ranges,
//! boundaries and routed builds (C5); per-range flushes and merges, pruned estimates and
//! `index_info`'s ranges (C6).

#[pgrx::pg_schema]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering::Relaxed;

    use bitbm25::Value;
    use pgrx::prelude::*;
    use pgrx::PgRelation;
    use serde_json::{json, Value as Json};

    use crate::diag_tests::tests::fields;

    /// `name`(id, tenant, body): tenant 1 holds rows 1–8,000 of 20,000, tenants 2–101 120 rows
    /// each (in id order); bodies of `words` words t0–t299.
    fn tenants(name: &str, words: u32) {
        Spi::run(&format!(
            "CREATE TABLE {name} (id int, tenant int, body text);
             INSERT INTO {name} SELECT i, CASE WHEN i <= 8000 THEN 1 ELSE 2 + (i - 8001) / 120 END,
                 (SELECT string_agg('t' || ((i::bigint * k * 7919 + k * k) % 300), ' ') FROM generate_series(1, {words}) k)
             FROM generate_series(1, 20000) i"
        ))
        .unwrap();
    }

    fn open(name: &str) -> PgRelation {
        unsafe { PgRelation::open_with_name(name).unwrap() }
    }

    fn desc(index: &str) -> std::sync::Arc<crate::descriptor::Descriptor> {
        let r = open(index);
        crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r))
    }

    fn info(index: &str) -> Json {
        Spi::get_one::<pgrx::JsonB>(&format!("SELECT bitbm25.index_info('{index}'::regclass)")).unwrap().unwrap().0
    }

    /// `index_info`'s ranges: each cut (the first key column of every range's lower bound but the
    /// first range's) and each range's rows; every segment placed in one range.
    fn ranges(index: &str) -> (Vec<Json>, Vec<u64>) {
        let i = info(index);
        let p = &i["partition_by"];
        assert_eq!(p["unplaced_rows"], json!(0), "{i}");
        let r = p["ranges"].as_array().unwrap_or_else(|| panic!("{i}"));
        (r.iter().skip(1).map(|x| x["lower"][0].clone()).collect(), r.iter().map(|x| x["rows"].as_u64().unwrap()).collect())
    }

    fn segments(index: &str) -> u64 {
        info(index)["segments"]["count"].as_u64().unwrap()
    }

    fn source() -> &'static str {
        *crate::build::BOUNDARY_SOURCE.lock().unwrap()
    }

    fn count(sql: &str) -> u64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap() as u64
    }

    /// partition_by names covered, single-valued scalar columns ordered as Postgres orders them;
    /// anything else is refused, naming the column and what it is.
    #[pg_test]
    fn partition_by_invalid() {
        Spi::run("CREATE TABLE pv (id int, body text, tags text[] COLLATE \"C\", meta jsonb, k text, kc text COLLATE \"C\", r numrange)").unwrap();
        let refused = |cols: &str, by: &str| {
            let f = fields(&format!("CREATE INDEX ON pv USING bitbm25 ({cols}) WITH (partition_by = '{by}')"));
            assert_eq!(f[0], "22023", "{f:?}");
            assert_eq!(f[1], format!("invalid value for index option \"partition_by\": \"{by}\""), "{f:?}");
            assert!(f[3].ends_with("See bitbm25 error partition-by-invalid."), "{f:?}");
            f
        };
        let f = refused("body", "body");
        assert!(f[2].contains("\"body\"") && f[2].contains("text field"), "{f:?}");
        let f = refused("body, tags bitbm25_keyword_ops", "tags");
        assert!(f[2].contains("\"tags\"") && f[2].contains("array"), "{f:?}");
        let f = refused("body, meta", "meta");
        assert!(f[2].contains("\"meta\"") && f[2].contains("jsonb"), "{f:?}");
        // a keyword under the database's default collation: its order isn't bytewise
        let f = refused("body, k bitbm25_keyword_ops", "k");
        assert!(f[2].contains("\"k\"") && f[2].contains("collation") && f[3].contains("COLLATE \"C\""), "{f:?}");
        let f = refused("body, r", "r");
        assert!(f[2].contains("\"r\"") && f[2].contains("range"), "{f:?}");
        let f = refused("body, id", "nothere");
        assert!(f[2].contains("\"nothere\""), "{f:?}");
        let f = refused("body, id", "id, id");
        assert!(f[2].contains("\"id\"") && f[2].contains("twice"), "{f:?}");
        // a keyword under C, and two columns; the HINT's form, COLLATE "C" on the index column
        Spi::run("CREATE INDEX pv_idx ON pv USING bitbm25 (body, kc bitbm25_keyword_ops, id) WITH (partition_by = 'kc, id')").unwrap();
        assert_eq!(info("pv_idx")["partition_by"]["columns"], json!(["kc", "id"]));
        Spi::run("CREATE INDEX pv_k_idx ON pv USING bitbm25 (body, k COLLATE \"C\" bitbm25_keyword_ops) WITH (partition_by = 'k')").unwrap();
        assert_eq!(info("pv_k_idx")["partition_by"]["columns"], json!(["k"]));
    }

    /// Equal-frequency cuts: from every row (the sample) without statistics, from ANALYZE's most
    /// common values and histogram after it; a key holding more than a range's share stays whole.
    #[pg_test]
    fn partition_by_boundaries() {
        tenants("pt", 3);
        Spi::run("CREATE INDEX pt_idx ON pt USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)").unwrap();
        assert_eq!(source(), "sample");
        assert_eq!(ranges("pt_idx"), (vec![json!(2), json!(19), json!(61)], vec![8000, 2040, 5040, 4920]));
        Spi::run("ANALYZE pt; REINDEX INDEX pt_idx").unwrap();
        assert_eq!(source(), "statistics");
        let (cuts, rows) = ranges("pt_idx");
        let cuts: Vec<i64> = cuts.iter().map(|c| c.as_i64().unwrap()).collect();
        assert_eq!(cuts.len(), 3, "{cuts:?}");
        assert_eq!(cuts[0], 2, "tenant 1 alone in range 0");
        assert!((cuts[1] - 19).abs() <= 1 && (cuts[2] - 61).abs() <= 1, "{cuts:?}");
        // every row in exactly one range: each range holds the table's rows between its cuts
        let mut bounds = vec![i64::MIN];
        bounds.extend(&cuts);
        bounds.push(i64::MAX);
        let want: Vec<u64> = bounds.windows(2).map(|w| count(&format!("SELECT count(*) FROM pt WHERE tenant >= {} AND tenant < {}", w[0], w[1]))).collect();
        assert_eq!(rows, want);
        assert_eq!(rows.iter().sum::<u64>(), 20_000);
    }

    /// NULL keys form the last range, alone; keys past the cuts go to the end ranges; floats cut in
    /// Postgres's order, NaN above every number.
    #[pg_test]
    fn partition_by_edges() {
        // (NULLs written by CREATE TABLE AS, not UPDATE: the build would index the old versions too)
        tenants("pe0", 3);
        Spi::run(
            "CREATE TABLE pe AS SELECT id, CASE WHEN id % 10 = 0 THEN NULL ELSE tenant END AS tenant, body FROM pe0;
             CREATE INDEX pe_idx ON pe USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)",
        )
        .unwrap();
        let p = info("pe_idx")["partition_by"].clone();
        assert_eq!(p["null_rows"], json!(2000), "{p}");
        let (_, rows) = ranges("pe_idx");
        assert_eq!(rows.iter().sum::<u64>(), 18_000);
        let d = desc("pe_idx");
        let r = d.ranges.as_ref().expect("ranges");
        assert_eq!(r.count, 4);
        assert_eq!(r.range_of(&[Value::Int(1_000_000)]), 3);
        assert_eq!(r.range_of(&[Value::Int(-5)]), 0);
        assert_eq!(r.range_of(&[Value::Null]), 4);
        Spi::run(
            "CREATE TABLE pf (id int, f float8, body text);
             INSERT INTO pf SELECT i, CASE WHEN i % 7 = 0 THEN 'NaN' WHEN i % 11 = 0 THEN '-Infinity' ELSE (i % 100)::float8 END, 'w' || i % 9 FROM generate_series(1, 5000) i;
             CREATE INDEX pf_idx ON pf USING bitbm25 (body, f) WITH (partition_by = 'f', target_segment_count = 4)",
        )
        .unwrap();
        let (cuts, rows) = ranges("pf_idx");
        let top = cuts.last().unwrap().as_f64().expect("a finite cut");
        assert!(count("SELECT count(*) FROM pf WHERE f = 'NaN'") > 0);
        assert_eq!(*rows.last().unwrap(), count(&format!("SELECT count(*) FROM pf WHERE f >= {top}")), "NaN rows in the top range");
        let r = desc("pf_idx").ranges.clone().expect("ranges");
        assert_eq!(r.range_of(&[Value::Float(f64::NAN)]), r.count - 1);
        assert_eq!(r.range_of(&[Value::Float(f64::NEG_INFINITY)]), 0);
    }

    /// A build ends with one segment per range from many files; under `max_merged_segment_size`
    /// with several, each inside its range.
    #[pg_test]
    fn partition_by_one_segment_per_range() {
        tenants("ps", 60);
        Spi::run("SET maintenance_work_mem = '64kB'; SET max_parallel_maintenance_workers = 0").unwrap();
        crate::build::FILES.store(0, Relaxed);
        Spi::run("CREATE INDEX ps_idx ON ps USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)").unwrap();
        assert!(crate::build::FILES.load(Relaxed) > 8, "several files per range: {}", crate::build::FILES.load(Relaxed));
        assert_eq!(segments("ps_idx"), 4);
        assert_eq!(ranges("ps_idx").1, [8000, 2040, 5040, 4920]);
        Spi::run("DROP INDEX ps_idx; CREATE INDEX ps_idx ON ps USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4, max_merged_segment_size = 64)").unwrap();
        assert!(segments("ps_idx") > 4, "{}", segments("ps_idx"));
        assert_eq!(ranges("ps_idx").1, [8000, 2040, 5040, 4920]);
    }

    /// Rows that take more than a build's memory by themselves, in every range among short ones: the
    /// segments of a build with memory for the whole table.
    #[pg_test]
    fn partition_by_rows_past_the_memory() {
        Spi::run(
            "CREATE TABLE pl AS SELECT g id, g * 7 % 40 tenant,
                CASE WHEN g % 9 = 0 THEN (SELECT string_agg('w' || i * g % 50000, ' ') FROM generate_series(1, 40000) i) ELSE 'w' || g || ' some words' END body
             FROM generate_series(1, 360) g;
             SET max_parallel_maintenance_workers = 0",
        )
        .unwrap();
        let build = |memory: &str| {
            crate::build::FILES.store(0, Relaxed);
            Spi::run(&format!("SET maintenance_work_mem = '{memory}'; CREATE INDEX pl_idx ON pl USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)")).unwrap();
            let bytes = crate::testing::segment_bytes(&crate::testing::open_named("pl_idx"));
            Spi::run("DROP INDEX pl_idx").unwrap();
            (bytes, crate::build::FILES.load(Relaxed))
        };
        let ((want, few), (got, many)) = (build("256MB"), build("64kB"));
        assert!(want.len() == 4 && few == 4 && many > 40, "{} segments of {few} and {many} runs", want.len());
        assert!(got == want, "the segments of {many} runs");
    }

    fn queries() -> Vec<String> {
        let mut q = Vec::new();
        for i in 0..10u64 {
            let (a, b) = (i * 37 % 300, i * 91 % 300 + 1);
            q.push(format!("body ==> 't{a} OR t{b}'"));
            q.push(format!("body ==> 't{a} OR t{b}' AND tenant = {}", 1 + i * 9));
            q.push(format!("body ==> 't{a}' AND tenant < {}", 2 + i * 10));
            q.push(format!("body ==> 't{a} OR t{b}' AND tenant BETWEEN {} AND {}", 10 + i * 5, 30 + i * 7));
        }
        q
    }

    fn scored(table: &str, cond: &str) -> BTreeMap<i32, u32> {
        let sql = format!("SELECT id, bitbm25.score(ctid) FROM {table} WHERE {cond}");
        Spi::connect(|c| c.select(&sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect())
    }

    /// Both tables answer `queries` alike, and most of them match something.
    fn same_answers(a: &str, b: &str) {
        let qs = queries();
        let mut matched = 0;
        for q in &qs {
            let (x, y) = (scored(a, q), scored(b, q));
            assert_eq!(x, y, "{q}");
            matched += usize::from(!x.is_empty());
        }
        assert!(matched * 4 >= qs.len() * 3, "only {matched} of {} queries match", qs.len());
    }

    /// Clustering moves rows between segments, never their scores: 40 queries with and without
    /// tenant filters answer as an index without partition_by, built serially or in parallel.
    #[pg_test]
    fn partition_by_equals_unclustered() {
        tenants("pq", 12);
        Spi::run("CREATE TABLE pu AS SELECT * FROM pq; CREATE TABLE pp AS SELECT * FROM pq; ALTER TABLE pp SET (parallel_workers = 2); SET max_parallel_maintenance_workers = 0").unwrap();
        Spi::run(
            "CREATE INDEX pq_idx ON pq USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4);
             CREATE INDEX pu_idx ON pu USING bitbm25 (body, tenant)",
        )
        .unwrap();
        same_answers("pq", "pu");
        Spi::run("SET maintenance_work_mem = '96MB'; SET max_parallel_maintenance_workers = 2").unwrap();
        crate::build::WORKERS_LAUNCHED.store(0, Relaxed);
        Spi::run("CREATE INDEX pp_idx ON pp USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)").unwrap();
        assert_eq!(crate::build::WORKERS_LAUNCHED.load(Relaxed), 2);
        assert_eq!(ranges("pp_idx"), ranges("pq_idx"), "the participants route as the serial build");
        assert_eq!(segments("pp_idx"), 4);
        same_answers("pp", "pu");
    }

    /// Without `target_segment_count`: max(8, 2 × max_parallel_workers_per_gather) ranges.
    #[pg_test]
    fn partition_by_default_ranges() {
        Spi::run("CREATE TABLE pd (id int, k int, body text); INSERT INTO pd SELECT i, i % 1000, 'w' || i % 7 FROM generate_series(1, 10000) i").unwrap();
        for (workers, want) in [(2, 8u16), (6, 12)] {
            Spi::run(&format!("SET max_parallel_workers_per_gather = {workers}; DROP INDEX IF EXISTS pd_idx; CREATE INDEX pd_idx ON pd USING bitbm25 (body, k) WITH (partition_by = 'k')")).unwrap();
            assert_eq!(desc("pd_idx").ranges.as_ref().expect("ranges").count, want);
            assert_eq!(ranges("pd_idx").1.len(), want as usize);
        }
    }

    /// The column list is in the fingerprint (a change needs REINDEX); the cuts and the range count
    /// are the build's: `target_segment_count` changes them at the next REINDEX only.
    #[pg_test]
    fn partition_by_fingerprint() {
        tenants("pfp", 3);
        Spi::run(
            "ALTER TABLE pfp ADD COLUMN other int; UPDATE pfp SET other = id % 5;
             CREATE INDEX pfp_idx ON pfp USING bitbm25 (body, tenant, other) WITH (partition_by = 'tenant', target_segment_count = 4)",
        )
        .unwrap();
        let q = "SELECT count(*) FROM pfp WHERE body ==> 't1'";
        let n = count(q);
        let before = ranges("pfp_idx");
        Spi::run("ALTER INDEX pfp_idx SET (target_segment_count = 2)").unwrap();
        assert_eq!(count(q), n, "answered without reindex-required");
        assert_eq!(ranges("pfp_idx"), before, "ranges kept until REINDEX");
        Spi::run("REINDEX INDEX pfp_idx").unwrap();
        assert_eq!(ranges("pfp_idx").1.len(), 2);
        Spi::run("ALTER INDEX pfp_idx SET (partition_by = 'other')").unwrap();
        let f = fields(q);
        assert_eq!(f[0], "55000", "{f:?}");
        assert!(f[2].contains("partition_by") && f[3].ends_with("See bitbm25 error reindex-required."), "{f:?}");
        Spi::run("REINDEX INDEX pfp_idx").unwrap();
        assert_eq!(info("pfp_idx")["partition_by"]["columns"], json!(["other"]));
        assert_eq!(count(q), n);
    }

    /// C0's pin: an index without partition_by keeps version 4's descriptor, byte for byte; one
    /// with it writes version 5, which reads back as written.
    #[pg_test]
    fn descriptor_v4_unchanged() {
        const PINNED: &str = "040000000100000001002c0000007374616e6461726420636173653d666f6c6420616363656e74733d666f6c64206d6178746f6b656e3d3235360000000002000000333333333333f33f000000000000e83f000000000000000000000000000000000000000000000000";
        let stored = |index: &str| -> Vec<u8> {
            let rel = open(index);
            let meta = crate::page::meta::read_meta(&rel);
            crate::page::chain::read_chain(&rel, &meta.schema, crate::page::stamp::Kind::Schema, meta.blocks).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(e)).as_ref().to_vec()
        };
        Spi::run("CREATE TABLE t (id int, body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let bytes = stored("t_idx");
        assert_eq!(bytes[..4], 4u32.to_le_bytes());
        assert_eq!(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(), PINNED);
        assert_eq!(desc("t_idx").base.fingerprint(), 0x525c_366a_122c_f96f);
        Spi::run("CREATE TABLE t5 (id int, body text); INSERT INTO t5 SELECT i, 'w' FROM generate_series(1, 100) i; CREATE INDEX t5_idx ON t5 USING bitbm25 (body, id) WITH (partition_by = 'id', target_segment_count = 3)").unwrap();
        assert_eq!(stored("t5_idx")[..4], 5u32.to_le_bytes());
        let d = desc("t5_idx");
        assert_eq!(crate::descriptor::Descriptor::decode(&d.encode(), &crate::row::key_types(&crate::testing::open_named("t5_idx"))), *d);
        assert_eq!(d.ranges.as_ref().expect("ranges").cuts, vec![vec![Value::Int(35)], vec![Value::Int(68)]]);
    }
    // ---- C6: flushes, merges, pruning estimates, index_info ----

    /// `name`(id, tenant, body): `rows` rows, tenant `id % 64` (so `rows / 64` rows each, ids in
    /// order), bodies of three words t0–t299 as `tenants` writes them.
    fn uniform(name: &str, rows: u32) {
        Spi::run(&format!(
            "CREATE TABLE {name} (id int, tenant int, body text);
             INSERT INTO {name} SELECT i, i % 64,
                 (SELECT string_agg('t' || ((i::bigint * k * 7919 + k * k) % 300), ' ') FROM generate_series(1, 3) k)
             FROM generate_series(1, {rows}) i"
        ))
        .unwrap();
    }

    /// `n` more rows into `table` from id `from`: tenants `id % modulo`, every `nulls`-th key NULL
    /// (0: none).
    fn more(table: &str, from: u32, n: u32, modulo: u32, nulls: u32) {
        let null = if nulls == 0 { "false".to_string() } else { format!("i % {nulls} = 0") };
        Spi::run(&format!(
            "INSERT INTO {table} SELECT i, CASE WHEN {null} THEN NULL ELSE i % {modulo} END,
                 (SELECT string_agg('t' || ((i::bigint * k * 7919 + k * k) % 300), ' ') FROM generate_series(1, 3) k)
             FROM generate_series({from}, {} - 1) i",
            from + n
        ))
        .unwrap();
    }

    /// Flushes `index`'s pending list, as an insert past a threshold does.
    fn flush(index: &str) {
        let rel = open(index);
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        crate::pending::flush_all(&rel, &guard);
    }

    /// VACUUM's cleanup of `index` (a flush, then merges), as `scale_tests::cleanup`.
    fn cleanup(index: &str) {
        let rel = open(index);
        let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index, no earlier result.
        unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
    }

    fn generation(index: &str) -> u64 {
        crate::page::meta::read_meta(&open(index)).generation
    }

    /// Each segment's range by its key bounds (`Ranges::place`; the NULL range is `count`), None
    /// for one they leave unplaced.
    fn placed(index: &str) -> Vec<Option<u16>> {
        let rel = open(index);
        let v = crate::view::open_view(&rel);
        let r = v.desc.ranges.clone().expect("ranges");
        let cols: Vec<u16> = v.desc.base.partition_by.iter().map(|c| v.desc.base.columns.iter().position(|d| d.column == *c).unwrap() as u16).collect();
        v.parts.iter().map(|p| r.place(&cols.iter().map(|&c| p.segment.column_bounds(c)).collect::<Vec<_>>())).collect()
    }

    /// The heap's rows in each range between `cuts` (ints), then its NULL keys.
    fn heap_ranges(table: &str, cuts: &[i64]) -> (Vec<u64>, u64) {
        let mut bounds = vec![i64::MIN];
        bounds.extend(cuts);
        bounds.push(i64::MAX);
        let rows = bounds.windows(2).map(|w| count(&format!("SELECT count(*) FROM {table} WHERE tenant >= {} AND tenant < {}", w[0], w[1]))).collect();
        (rows, count(&format!("SELECT count(*) FROM {table} WHERE tenant IS NULL")))
    }

    fn ints(cuts: &[Json]) -> Vec<i64> {
        cuts.iter().map(|c| c.as_i64().unwrap()).collect()
    }

    /// A flush writes one segment per range its rows touch, all published in one swap.
    #[pg_test]
    fn flush_per_range() {
        uniform("fr", 6400);
        Spi::run("CREATE INDEX fr_idx ON fr USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)").unwrap();
        let (cuts, _) = ranges("fr_idx");
        assert_eq!(ints(&cuts), [16, 32, 48]);
        let (before, gen) = (segments("fr_idx"), generation("fr_idx"));
        // 1,000 rows over the first three ranges (tenants 0–47)
        more("fr", 10_001, 1000, 48, 0);
        assert_eq!(info("fr_idx")["pending"]["rows"], json!(1000));
        flush("fr_idx");
        assert_eq!(generation("fr_idx"), gen + 1, "one swap");
        assert_eq!(segments("fr_idx"), before + 3);
        assert_eq!(info("fr_idx")["pending"]["rows"], json!(0));
        assert!(placed("fr_idx").iter().all(Option::is_some), "each segment within one range: {:?}", placed("fr_idx"));
        let (_, rows) = ranges("fr_idx");
        assert_eq!(rows, heap_ranges("fr", &[16, 32, 48]).0);
    }

    /// VACUUM's merges group segments by range first: after a build and after 20 flushes, every
    /// segment lies in one range, and the index answers as an unclustered one.
    #[pg_test]
    fn merges_never_span_ranges() {
        uniform("mr", 6400);
        Spi::run(
            "CREATE TABLE mu AS SELECT * FROM mr;
             CREATE INDEX mr_idx ON mr USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4);
             CREATE INDEX mu_idx ON mu USING bitbm25 (body, tenant)",
        )
        .unwrap();
        // the build's four segments, one per range, stay apart
        cleanup("mr_idx");
        assert_eq!(segments("mr_idx"), 4);
        assert_eq!(placed("mr_idx"), [Some(0), Some(1), Some(2), Some(3)]);
        for round in 0..20u32 {
            let from = 10_001 + round * 100;
            more("mr", from, 100, 64, 9);
            more("mu", from, 100, 64, 9);
            flush("mr_idx");
        }
        let before = segments("mr_idx");
        cleanup("mr_idx");
        let after = segments("mr_idx");
        assert!(after < before, "merged: {before} segments, then {after}");
        let p = placed("mr_idx");
        assert!(p.iter().all(Option::is_some), "every segment within one range: {p:?}");
        assert!(p.contains(&Some(4)), "the NULL keys' range: {p:?}");
        let (_, rows) = ranges("mr_idx");
        let (want, nulls) = heap_ranges("mr", &[16, 32, 48]);
        assert_eq!(rows, want);
        assert_eq!(info("mr_idx")["partition_by"]["null_rows"], json!(nulls));
        same_answers("mr", "mu");
    }

    /// A filter on the key settles whole segments: eight ranges, a tenant's query reads one,
    /// after the build and after flushes and merges.
    #[pg_test]
    fn segments_pruned_explain() {
        uniform("sp", 8000);
        Spi::run("CREATE INDEX sp_idx ON sp USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 8)").unwrap();
        let q = "SELECT id FROM sp WHERE tenant = 5 AND body ==> 't1 OR t2 OR t3 OR t4'";
        let pruned = |sql: &str| property(&analyzed(sql), "Segments Pruned");
        assert!(count(&format!("SELECT count(*) FROM ({q}) x")) > 0);
        assert_eq!(pruned(q), Some(7));
        // more rows in every range, flushed, then VACUUM's merges: still only tenant 5's range
        for round in 0..4u32 {
            more("sp", 10_001 + round * 400, 400, 64, 0);
            flush("sp_idx");
        }
        cleanup("sp_idx");
        let p = placed("sp_idx");
        let mine = p.iter().filter(|r| **r == Some(0)).count() as i64;
        assert!(p.iter().all(Option::is_some), "{p:?}");
        assert!((mine as usize) < p.len(), "{p:?}");
        assert_eq!(pruned(q), Some(p.len() as i64 - mine), "{p:?}");
        // under row-level security the engine's counters are hidden (R19)
        Spi::run(
            "ALTER TABLE sp ENABLE ROW LEVEL SECURITY; CREATE POLICY every ON sp USING (true);
             CREATE ROLE bitbm25_spr; GRANT SELECT ON sp TO bitbm25_spr; SET ROLE bitbm25_spr",
        )
        .unwrap();
        let text = analyzed(q);
        Spi::run("RESET ROLE").unwrap();
        assert!(text.contains("Engine Counters: hidden (row-level security)") && !text.contains("Segments Pruned"), "{text}");
    }

    /// The value of `label` in EXPLAIN's text output (`label: n`), if it is there.
    fn property(text: &str, label: &str) -> Option<i64> {
        text.lines().find_map(|l| l.trim().strip_prefix(&format!("{label}: "))?.parse().ok())
    }

    fn analyzed(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// The first bitbm25 node's `cost` (startup or total) in EXPLAIN.
    fn cost(sql: &str, cost: &str) -> f64 {
        fn find(n: &Json, cost: &str) -> Option<f64> {
            if n.get("Custom Plan Provider").and_then(|p| p.as_str()).is_some_and(|p| p.starts_with("bitbm25")) {
                return n[cost].as_f64();
            }
            n.get("Plans")?.as_array()?.iter().find_map(|k| find(k, cost))
        }
        let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0;
        find(&plan[0]["Plan"], cost).unwrap_or_else(|| panic!("no bitbm25 node: {plan}"))
    }

    fn startup(sql: &str) -> f64 {
        cost(sql, "Startup Cost")
    }

    fn total(sql: &str) -> f64 {
        cost(sql, "Total Cost")
    }

    /// The planner counts only the segments a filter on the key can match, and their share of
    /// the postings; not for a user who may not see the key's statistics.
    #[pg_test]
    fn estimate_counts_matching_segments() {
        uniform("ec", 8000);
        Spi::run(
            "CREATE TABLE ecu AS SELECT * FROM ec;
             CREATE INDEX ec_idx ON ec USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 8);
             CREATE INDEX ecu_idx ON ecu USING bitbm25 (body, tenant);
             ANALYZE ec, ecu",
        )
        .unwrap();
        assert_eq!((segments("ec_idx"), segments("ecu_idx")), (8, 1));
        let filtered = |t: &str| format!("SELECT id FROM {t} WHERE tenant = 5 AND body ==> 't1 OR t2'");
        let all = |t: &str| format!("SELECT id FROM {t} WHERE body ==> 't1 OR t2'");
        let top = |t: &str| format!("SELECT id FROM {t} WHERE tenant = 5 AND body ==> 't1 OR t2' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
        // unordered, the startup is opening the segments: one of eight
        assert_eq!(startup(&filtered("ec")) * 8.0, startup(&all("ec")));
        // the search's postings too: an ordered scan's startup holds its search (the ordered path
        // forced: a top 10 of so few matches sorts them otherwise), below the unclustered
        // index's one segment; so is an unordered scan's total
        Spi::run("SET enable_sort = off").unwrap();
        let (mine, theirs) = (startup(&top("ec")), startup(&top("ecu")));
        Spi::run("RESET enable_sort").unwrap();
        assert!(mine < theirs, "{mine} vs {theirs}");
        assert!(total(&filtered("ec")) < total(&filtered("ecu")), "{} vs {}", total(&filtered("ec")), total(&filtered("ecu")));
        // the bounds are statistics of rows: under row-level security no segment is pruned
        Spi::run(
            "ALTER TABLE ec ENABLE ROW LEVEL SECURITY; CREATE POLICY every ON ec USING (true);
             CREATE ROLE bitbm25_ecr; GRANT SELECT ON ec TO bitbm25_ecr; SET ROLE bitbm25_ecr",
        )
        .unwrap();
        let (f, a) = (startup(&filtered("ec")), startup(&all("ec")));
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(f, a, "row-level security: every segment counted");
        // SELECT on the columns the query reads (Postgres's acl_ok for its own statistics): pruned
        Spi::run(
            "ALTER TABLE ec DISABLE ROW LEVEL SECURITY; REVOKE SELECT ON ec FROM bitbm25_ecr;
             GRANT SELECT (id, tenant, body) ON ec TO bitbm25_ecr; SET ROLE bitbm25_ecr",
        )
        .unwrap();
        let (f, a) = (startup(&filtered("ec")), startup(&all("ec")));
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(f * 8.0, a, "a column grant: pruned");
    }

    /// `index_info`'s ranges after per-range flushes: every row placed, the NULL keys apart;
    /// under row-level security the cuts and every range's row counts are hidden (as `pg_stats`
    /// hides `null_frac` and the frequencies), the columns and range count shown; without SELECT,
    /// refused.
    #[pg_test]
    fn index_info_ranges() {
        uniform("ir", 6400);
        Spi::run("CREATE INDEX ir_idx ON ir USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)").unwrap();
        more("ir", 10_001, 900, 64, 9);
        flush("ir_idx");
        let p = info("ir_idx")["partition_by"].clone();
        assert_eq!(p["unplaced_rows"], json!(0), "{p}");
        let (want, nulls) = heap_ranges("ir", &[16, 32, 48]);
        assert_eq!(p["null_rows"], json!(nulls), "{p}");
        assert!(nulls > 0);
        let rows: Vec<u64> = p["ranges"].as_array().unwrap().iter().map(|r| r["rows"].as_u64().unwrap()).collect();
        assert_eq!(rows, want, "{p}");
        assert_eq!(p["ranges"][1]["lower"], json!([16]), "{p}");
        assert_eq!(p["ranges"][1]["upper"], json!([32]), "{p}");
        Spi::run(
            "ALTER TABLE ir ENABLE ROW LEVEL SECURITY; CREATE POLICY every ON ir USING (true);
             CREATE ROLE bitbm25_irr; GRANT SELECT ON ir TO bitbm25_irr; CREATE ROLE bitbm25_irn; SET ROLE bitbm25_irr",
        )
        .unwrap();
        let h = info("ir_idx")["partition_by"].clone();
        Spi::run("SET ROLE bitbm25_irn").unwrap();
        let f = fields("SELECT bitbm25.index_info('ir_idx'::regclass)");
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(h["hidden"], json!("row-level security"), "{h}");
        assert_eq!(h["columns"], json!(["tenant"]), "{h}");
        assert_eq!(h["count"], p["count"], "{h}");
        assert_eq!(h["ranges"].as_array().unwrap().len(), want.len(), "{h}");
        for r in h["ranges"].as_array().unwrap() {
            assert!(r["lower"].is_null() && r["upper"].is_null() && r["rows"].is_null(), "{h}");
        }
        assert!(h["null_rows"].is_null() && h["unplaced_rows"].is_null(), "{h}");
        assert_eq!(f[0], "42501", "{f:?}");
    }
    /// A key of two columns: flushes and merges group segments by the first column's ranges
    /// (R31): every merge's output lies in a group some segment had before (never wider), and the
    /// index answers as an unclustered one.
    #[pg_test]
    fn multi_column_merges_within_groups() {
        Spi::run(
            "CREATE TABLE mc (id int, a int, b int, body text);
             INSERT INTO mc SELECT i, i % 6, i % 50, 't' || i % 300 || ' t' || i * 7 % 300 FROM generate_series(1, 6000) i;
             CREATE TABLE mcu AS SELECT * FROM mc;
             CREATE INDEX mc_idx ON mc USING bitbm25 (body, a, b) WITH (partition_by = 'a, b', target_segment_count = 8);
             CREATE INDEX mcu_idx ON mcu USING bitbm25 (body, a, b)",
        )
        .unwrap();
        for round in 0..12u32 {
            let ins = format!("SELECT i, i % 6, CASE WHEN i % 11 = 0 THEN NULL ELSE i % 50 END, 't' || i % 300 FROM generate_series({}, {}) i", 10_001 + round * 200, 10_200 + round * 200);
            Spi::run(&format!("INSERT INTO mc {ins}; INSERT INTO mcu {ins}")).unwrap();
            flush("mc_idx");
        }
        let groups = || -> Vec<Option<crate::descriptor::Group>> {
            let rel = open("mc_idx");
            let v = crate::view::open_view(&rel);
            let r = v.desc.ranges.clone().expect("ranges");
            let cols = v.desc.key_columns();
            v.parts.iter().map(|p| r.group(&cols.iter().map(|&c| p.segment.column_bounds(c as u16)).collect::<Vec<_>>())).collect()
        };
        let before = groups();
        cleanup("mc_idx");
        let after = groups();
        assert!(after.len() < before.len(), "merged: {} segments, then {}", before.len(), after.len());
        for g in &after {
            assert!(g.is_some() && before.contains(g), "{g:?} not among {before:?}");
        }
        for q in ["body ==> 't1 OR t2'", "body ==> 't3' AND a = 2", "body ==> 't4 OR t5' AND a = 1 AND b < 20", "body ==> 't6' AND b IS NULL", "body ==> 't7 OR t8' AND a >= 4"] {
            assert_eq!(scored("mc", q), scored("mcu", q), "{q}");
        }
    }
    /// The estimate's segments (review M2) go when a view of the index opened at a later
    /// generation lets go of its merged-away segments: the planner holds none of an old
    /// generation's segments (their cache files mapped) past the backend's next open of the index.
    #[pg_test]
    fn estimate_lets_go_of_merged_segments() {
        uniform("lg", 6400);
        Spi::run("CREATE INDEX lg_idx ON lg USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4); ANALYZE lg").unwrap();
        let oid = open("lg_idx").oid();
        Spi::run("EXPLAIN SELECT id FROM lg WHERE tenant = 5 AND body ==> 't1 OR t2'").unwrap();
        let before = generation("lg_idx");
        assert_eq!(crate::scan::cost::segments_cached(oid), [before]);
        for round in 0..3 {
            more("lg", 10_001 + round * 300, 300, 64, 0);
            flush("lg_idx");
        }
        cleanup("lg_idx");
        assert!(generation("lg_idx") > before);
        // a scan opens the index at its new generation
        Spi::get_one::<i64>("SELECT count(*) FROM lg WHERE body ==> 't1 OR t2'").unwrap();
        assert_eq!(crate::scan::cost::segments_cached(oid), Vec::<u64>::new());
        Spi::run("EXPLAIN SELECT id FROM lg WHERE tenant = 5 AND body ==> 't1 OR t2'").unwrap();
        assert_eq!(crate::scan::cost::segments_cached(oid), [generation("lg_idx")]);
    }
}
