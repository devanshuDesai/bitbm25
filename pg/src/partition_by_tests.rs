//! Tests of `partition_by` (wave 4, Part C, spec §5): the option, the descriptor's ranges,
//! boundaries and routed builds (C5).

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
        Spi::run("SET maintenance_work_mem = '1MB'; SET max_parallel_maintenance_workers = 0").unwrap();
        crate::build::FILES.store(0, Relaxed);
        Spi::run("CREATE INDEX ps_idx ON ps USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4)").unwrap();
        assert!(crate::build::FILES.load(Relaxed) > 8, "several files per range: {}", crate::build::FILES.load(Relaxed));
        assert_eq!(segments("ps_idx"), 4);
        assert_eq!(ranges("ps_idx").1, [8000, 2040, 5040, 4920]);
        Spi::run("DROP INDEX ps_idx; CREATE INDEX ps_idx ON ps USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4, max_merged_segment_size = 64)").unwrap();
        assert!(segments("ps_idx") > 4, "{}", segments("ps_idx"));
        assert_eq!(ranges("ps_idx").1, [8000, 2040, 5040, 4920]);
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
            crate::page::chain::read_chain(&rel, &meta.schema, crate::page::stamp::Kind::Schema).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(e)).as_ref().to_vec()
        };
        Spi::run("CREATE TABLE t (id int, body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let bytes = stored("t_idx");
        assert_eq!(bytes[..4], 4u32.to_le_bytes());
        assert_eq!(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(), PINNED);
        assert_eq!(desc("t_idx").base.fingerprint(), 0x525c_366a_122c_f96f);
        Spi::run("CREATE TABLE t5 (id int, body text); INSERT INTO t5 SELECT i, 'w' FROM generate_series(1, 100) i; CREATE INDEX t5_idx ON t5 USING bitbm25 (body, id) WITH (partition_by = 'id', target_segment_count = 3)").unwrap();
        assert_eq!(stored("t5_idx")[..4], 5u32.to_le_bytes());
        let d = desc("t5_idx");
        assert_eq!(crate::descriptor::Descriptor::decode(&d.encode()), *d);
        assert_eq!(d.ranges.as_ref().expect("ranges").cuts, vec![vec![Value::Int(35)], vec![Value::Int(68)]]);
    }
}
