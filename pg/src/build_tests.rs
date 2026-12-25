//! Tests of CREATE INDEX and verify (Task 15).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::testing::{assert_matches_oracle, manifest_of, parts_of};

    /// `q` with each phrase made the AND of its words: the index has no positions this round.
    fn no_phrases(q: bitbm25::Query) -> bitbm25::Query {
        use bitbm25::Query::*;
        match q {
            Phrase(ts) => And(ts.into_iter().map(Term).collect()),
            And(qs) => And(qs.into_iter().map(no_phrases).collect()),
            Or(qs) => Or(qs.into_iter().map(no_phrases).collect()),
            Not(q) => Not(Box::new(no_phrases(*q))),
            q => q,
        }
    }

    fn random(seed: u64, depth: u32) -> bitbm25::Query {
        no_phrases(bitbm25::oracle::random_query(seed, depth))
    }

    /// `n` rows of the oracle's corpus in table `t`, ids 1..=n.
    fn fill(n: usize, seed: u64) {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(n, seed, 40);
        for chunk in docs.chunks(1000).enumerate() {
            let values: Vec<String> = chunk.1.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", chunk.0 * 1000 + i + 1)).collect();
            Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        }
    }

    #[pg_test]
    fn build_matches_oracle() {
        fill(20_000, 3);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        for seed in 0..50 {
            assert_matches_oracle("t", "body", "t_idx", &random(seed, 3), 10);
        }
        for text in ["t1 t2", "t3 OR t40", "[t5, t6] AND NOT t1", "ALL OF [t0 t1 t2]"] {
            let q = bitbm25::Query::parse_tin(&"whitespace case=fold accents=fold maxtoken=256".parse().unwrap(), text).unwrap();
            assert_matches_oracle("t", "body", "t_idx", &q, 100);
        }
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// A build ends with one segment, also where its first run holds more rows than all later ones
    /// (which `merge_plan` keeps apart in an index that grew): CREATE INDEX and REINDEX.
    #[pg_test]
    fn build_leaves_one_segment() {
        Spi::run("CREATE TABLE e (body text); CREATE INDEX e_idx ON e USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        // as many rows as fit in 1 MB, and a tenth more
        let mut b = bitbm25::Builder::new(desc_of("e_idx").build_options()).unwrap();
        let docs = bitbm25::oracle::corpus(50_000, 5, 40);
        let text = |d| [Some(bitbm25::TextValue::One(d))];
        let full = docs.iter().enumerate().position(|(i, d)| !b.add_row_within(1 << 20, 0, i as u64, &text(d), &[]).unwrap()).expect("more than 1 MB");
        fill(full + full / 10, 5);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        for sql in ["CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')", "REINDEX INDEX t_idx"] {
            crate::build::FILES.store(0, std::sync::atomic::Ordering::Relaxed);
            Spi::run(sql).unwrap();
            assert_eq!(crate::build::FILES.load(std::sync::atomic::Ordering::Relaxed), 2, "{sql}: a full run and a small one");
            assert_eq!(manifest_of("t_idx").segments.iter().map(|s| s.rows as usize).collect::<Vec<_>>(), [full + full / 10], "{sql}");
        }
        assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term("t1".into()), 50);
    }

    #[pg_test]
    fn build_cuts_segments_at_memory() {
        fill(50_000, 5);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        crate::build::CUTS.store(0, std::sync::atomic::Ordering::Relaxed);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert!(crate::build::CUTS.load(std::sync::atomic::Ordering::Relaxed) > 1, "the build cut more than one segment");
        assert_eq!(manifest_of("t_idx").segments.iter().map(|s| s.rows).collect::<Vec<_>>(), [50_000], "merged into one");
        assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term("t1".into()), 50);
    }

    /// A covered column's values count against the build's memory: 20,000 rows of one short word
    /// and a 200-byte keyword hold 4 MB of keywords, which 1 MB of maintenance_work_mem cuts into
    /// at least four segments (cleanup-1 item 3).
    #[pg_test]
    fn build_cuts_by_covered_values() {
        Spi::run("CREATE TABLE wk (body text, k text); INSERT INTO wk SELECT 'w', lpad(g::text, 200, '0') FROM generate_series(1, 20000) g").unwrap();
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        crate::build::CUTS.store(0, std::sync::atomic::Ordering::Relaxed);
        Spi::run("CREATE INDEX wk_idx ON wk USING bitbm25 (body, k bitbm25_keyword_ops)").unwrap();
        let cuts = crate::build::CUTS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(cuts >= 4, "{cuts} cuts");
        assert_eq!(manifest_of("wk_idx").segments.iter().map(|s| s.rows).sum::<u64>(), 20_000);
    }

    #[pg_test]
    fn rows_added_in_any_order() {
        // ids inserted shuffled: heap order (ctids) is not id order, and no row version is dead
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(5_000, 7, 40);
        let mut order: Vec<usize> = (0..docs.len()).collect();
        order.sort_by_key(|&i| (i as u64).wrapping_mul(0x9E3779B97F4A7C15));
        for chunk in order.chunks(1000) {
            let values: Vec<String> = chunk.iter().map(|&i| format!("({}, '{}')", i + 1, docs[i])).collect();
            Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        }
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', engine_tuning = 'order=added')").unwrap();
        for seed in 100..120 {
            assert_matches_oracle("t", "body", "t_idx", &random(seed, 2), 20);
        }
    }

    #[pg_test]
    fn broken_hot_chain() {
        Spi::run("CREATE TABLE t (id int, body text) WITH (fillfactor = 50)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'apple ' || g FROM generate_series(1, 200) g").unwrap();
        Spi::run("UPDATE t SET body = 'pear' WHERE id = 7").unwrap(); // HOT: no index on body yet
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        // The broken HOT chain is indexed once, at its root TID, with its newest values (an index
        // fetch follows the chain from there), so ctids from the heap can't be compared directly.
        let hits = |w: &str| bitbm25::Search::new(parts_of("t_idx"), bitbm25::Query::Term(w.into())).unwrap().count(&mut bitbm25::AllVisible).unwrap();
        assert_eq!((hits("pear"), hits("apple")), (1, 199));
        let check: bool = Spi::get_one("SELECT indcheckxmin FROM pg_index WHERE indexrelid = 't_idx'::regclass").unwrap().unwrap();
        assert!(check, "Postgres marked the index for indcheckxmin");
    }

    #[pg_test]
    fn empty_and_null_rows() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t VALUES (1, ''), (2, '!!!'), (3, NULL), (4, 'apple pie'), (5, 'apple')").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let rows: u64 = manifest_of("t_idx").segments.iter().map(|s| s.rows).sum();
        assert_eq!(rows, 4, "NULL is not indexed; empty texts are, and count toward N");
        assert_matches_oracle("t", "body", "t_idx", &bitbm25::Query::Term("apple".into()), 10);
    }

    #[pg_test]
    fn unicode_round_trip() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t VALUES (1, 'Café'), (2, '東京タワー'), (3, 'I ❤️ pizza'), (4, 'MiXeD')").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let a: bitbm25::Analyzer = "standard case=fold accents=fold maxtoken=256".parse().unwrap();
        // (`東京` is two terms, which TIN reads as a phrase: refused this round; `タワー` is one)
        for (text, want) in [("cafe", 1), ("CAFÉ", 1), ("タワー", 2), ("❤️", 3), ("mixed", 4)] {
            let q = bitbm25::Query::parse_tin(&a, text).unwrap_or_else(|e| panic!("{text}: {e}"));
            let s = bitbm25::Search::new(parts_of("t_idx"), q).unwrap();
            let ids: Vec<u64> = s.top_k(10).unwrap().into_iter().map(|h| h.0).collect();
            let id: i32 = Spi::get_one(&format!("SELECT id FROM t WHERE ctid = '{}'", crate::ids::ctid_text(ids[0]))).unwrap().unwrap();
            assert_eq!((ids.len(), id), (1, want), "{text}");
        }
    }

    #[pg_test]
    fn huge_row_in_build() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'common word ' || g FROM generate_series(1, 1000) g").unwrap();
        Spi::run("INSERT INTO t VALUES (0, repeat('filler ', 7000000) || ' needle')").unwrap();
        Spi::run("SET maintenance_work_mem = '64MB'").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        let s = bitbm25::Search::new(parts_of("t_idx"), bitbm25::Query::Term("needle".into())).unwrap();
        assert_eq!(s.top_k(10).unwrap().len(), 1);
    }

    #[pg_test(error = "bitbm25 index t_idx: segment chain 3 is corrupt")]
    fn verify_detects_corruption() {
        fill(2_000, 9);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        let first = manifest_of("t_idx").segments[0].chain.first;
        Spi::run(&format!("SELECT bitbm25.test_corrupt('t_idx'::regclass, {first})")).unwrap();
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// The scan, the count and VACUUM read the table as heap pages (as amcheck does): a table of
    /// another access method, even one that is the heap's code under another name, is refused.
    #[pg_test(error = "bitbm25 indexes are only supported on tables that use the heap access method")]
    fn refuses_other_table_access_methods() {
        Spi::run("CREATE ACCESS METHOD heap_too TYPE TABLE HANDLER heap_tableam_handler").unwrap();
        Spi::run("CREATE TABLE t (id int, body text) USING heap_too").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
    }

    #[pg_test]
    fn unlogged_index_init_fork() {
        Spi::run("CREATE UNLOGGED TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body)").unwrap();
        let forks: i64 = Spi::get_one("SELECT pg_relation_size('t_idx', 'init')").unwrap().unwrap();
        assert_eq!(forks, 16384, "the init fork holds a metapage and the schema descriptor's chain");
    }

    // ---- Task 9: building, merging and viewing over the schema ----

    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::Arc;

    fn infos(index: &str) -> Vec<bitbm25::SegmentInfo> {
        parts_of(index).into_iter().map(|p| p.segment.info()).collect()
    }

    fn desc_of(index: &str) -> Arc<crate::descriptor::Descriptor> {
        let r = crate::testing::open_named(index);
        crate::descriptor::read_descriptor(&r, &crate::page::meta::read_meta(&r))
    }

    fn bytes_of(index: &str) -> Vec<Vec<u8>> {
        crate::testing::segment_bytes(&crate::testing::open_named(index))
    }

    /// The rows whose engine field `field` holds `word`, searched over the index's segments
    /// under its descriptor (as the scan will from Task 11).
    fn find(index: &str, field: u16, word: &str) -> Vec<String> {
        let pred = bitbm25::Pred::Leaf { field, query: bitbm25::Query::Term(word.into()), weight: bitbm25::Weighting::Bm25 };
        let s = bitbm25::Search::in_schema(Arc::new(desc_of(index).engine_schema()), parts_of(index), pred).unwrap();
        s.top_k(10).unwrap().into_iter().map(|(id, _)| crate::ids::ctid_text(id)).collect()
    }

    fn ctid_of(table: &str, id: i32) -> String {
        Spi::get_one::<String>(&format!("SELECT ctid::text FROM {table} WHERE id = {id}")).unwrap().unwrap()
    }

    #[pg_test]
    fn multi_column_build_rows() {
        Spi::run(
            "CREATE TABLE m (id int, title text, body text, category text, price int4);
             INSERT INTO m SELECT i, CASE WHEN i % 10 = 0 THEN NULL ELSE 'title ' || i END,
                    CASE WHEN i % 10 = 0 THEN NULL ELSE 'body ' || i END, 'c' || (i % 5), i
             FROM generate_series(1, 1000) i;
             CREATE INDEX m_idx ON m USING bitbm25 (title, body, category bitbm25_keyword_ops, price)",
        )
        .unwrap();
        let infos = infos("m_idx");
        assert_eq!(infos.iter().map(|i| i.rows).sum::<u64>(), 1000, "every row, both texts NULL included");
        assert!(infos.iter().all(|i| (i.fields, i.columns) == (2, 2)), "{infos:?}");
    }

    #[pg_test]
    fn text_only_skips_null_rows() {
        Spi::run(
            "CREATE TABLE m (id int, title text, body text);
             INSERT INTO m SELECT i, CASE WHEN i % 3 = 1 THEN 'a' END, CASE WHEN i % 3 = 2 THEN 'b' END FROM generate_series(1, 300) i;
             CREATE INDEX m_idx ON m USING bitbm25 (title, body)",
        )
        .unwrap();
        assert_eq!(infos("m_idx").iter().map(|i| i.rows).sum::<u64>(), 200, "rows with one NULL text kept, both NULL skipped");
    }

    #[pg_test]
    fn jsonb_discovery_prepass() {
        Spi::run(
            "CREATE TABLE j (id int, meta jsonb);
             INSERT INTO j SELECT i, CASE WHEN i <= 500 THEN jsonb_build_object('a', 'x' || i) ELSE jsonb_build_object('a', 'x' || i, 'b', 'y' || i) END
             FROM generate_series(1, 1000) i",
        )
        .unwrap();
        crate::descriptor::PUBLISHES.store(0, Relaxed);
        crate::build::CUTS.store(0, Relaxed);
        crate::build::FILES.store(0, Relaxed);
        Spi::run("CREATE INDEX j_idx ON j USING bitbm25 (meta)").unwrap();
        assert_eq!(crate::descriptor::PUBLISHES.load(Relaxed), 1, "one descriptor, published before the first builder");
        assert_eq!(crate::build::FILES.load(Relaxed), 1, "one build file");
        let d = desc_of("j_idx");
        assert_eq!(d.paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(find("j_idx", d.path_field(1), "y501"), [ctid_of("j", 501)]);
    }

    #[pg_test]
    fn jsonb_discovery_mid_build() {
        Spi::run(
            "CREATE TABLE j (id int, meta jsonb);
             INSERT INTO j SELECT i, CASE WHEN i <= 500 THEN jsonb_build_object('a', 'x' || i) ELSE jsonb_build_object('a', 'x' || i, 'c', 'z' || i) END
             FROM generate_series(1, 1000) i",
        )
        .unwrap();
        crate::descriptor::PUBLISHES.store(0, Relaxed);
        // the pre-pass sees only the first 500 rows: rows 501.. bring `c` during the build
        crate::build::TEST_PREPASS_ROWS.store(500, Relaxed);
        Spi::run("CREATE INDEX j_idx ON j USING bitbm25 (meta)").unwrap();
        crate::build::TEST_PREPASS_ROWS.store(-1, Relaxed);
        assert_eq!(crate::descriptor::PUBLISHES.load(Relaxed), 2, "the pre-pass's descriptor, then the extension");
        let d = desc_of("j_idx");
        assert_eq!(d.paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(find("j_idx", d.path_field(1), "z501"), [ctid_of("j", 501)]);
        assert_eq!(find("j_idx", d.path_field(0), "x7"), [ctid_of("j", 7)]);
    }

    #[pg_test]
    fn merge_carries_impurity() {
        Spi::run(
            "CREATE TABLE j (id int, meta jsonb);
             INSERT INTO j SELECT i, jsonb_build_object('d', CASE WHEN i = 7 THEN 1.5 ELSE i END) FROM generate_series(1, 50) i;
             CREATE INDEX j_idx ON j USING bitbm25 (meta);
             INSERT INTO j SELECT i, jsonb_build_object('d', i) FROM generate_series(51, 100) i",
        )
        .unwrap();
        let d = desc_of("j_idx");
        let int = d.path_column(0, &bitbm25::ColumnKind::Int).unwrap();
        assert!(infos("j_idx")[0].impure.contains(&int), "the build saw 1.5 under an integer column");
        // amvacuumcleanup as VACUUM calls it (a pg_test runs in a transaction, where VACUUM can't)
        let index = crate::testing::open_named("j_idx");
        let mut info = pg_sys::IndexVacuumInfo { index: index.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index and no earlier result.
        unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
        let infos = infos("j_idx");
        assert_eq!(infos.len(), 1, "the build's segment and the flushed one merged: {infos:?}");
        assert_eq!(infos[0].rows, 100);
        assert!(infos[0].impure.contains(&int), "{infos:?}");
        let view = crate::view::open_view(&crate::testing::open_named("j_idx"));
        assert!(view.impure().contains(&int));
    }

    #[pg_test]
    fn order_field_choice() {
        // title about 5 words, body about 200: body orders rows
        Spi::run(
            "CREATE TABLE o (id int, title text, body text);
             INSERT INTO o SELECT i, repeat('t ', 5), repeat('b ', 200) FROM generate_series(1, 200) i",
        )
        .unwrap();
        crate::build::SIZING_PASSES.store(0, Relaxed);
        Spi::run("CREATE INDEX o_idx ON o USING bitbm25 (title, body)").unwrap();
        assert_eq!(crate::build::SIZING_PASSES.load(Relaxed), 1);
        assert_eq!(desc_of("o_idx").order_field, Some(1));
        assert!(infos("o_idx").iter().all(|i| i.order_field == Some(1)));
        // the option wins, and needs no sizing pass
        Spi::run("CREATE INDEX o_title ON o USING bitbm25 (title, body) WITH (order_field = 'title')").unwrap();
        assert_eq!(desc_of("o_title").order_field, Some(0));
        assert!(infos("o_title").iter().all(|i| i.order_field == Some(0)));
        Spi::run("CREATE INDEX o_body ON o USING bitbm25 (body)").unwrap();
        assert_eq!(crate::build::SIZING_PASSES.load(Relaxed), 1, "neither the option nor one field runs a sizing pass");

        // an inverted table: long titles fill the first segment, long bodies come after the cut
        Spi::run(
            "CREATE TABLE p (id int, title text, body text);
             INSERT INTO p SELECT i, (SELECT string_agg('t' || (i * 37 + g), ' ') FROM generate_series(1, 30) g), 'x' FROM generate_series(1, 3000) i;
             INSERT INTO p SELECT i, 'y', (SELECT string_agg('b' || (i * 101 + g), ' ') FROM generate_series(1, 100) g) FROM generate_series(3001, 6000) i;
             SET maintenance_work_mem = '1MB'",
        )
        .unwrap();
        crate::build::CUTS.store(0, Relaxed);
        Spi::run("CREATE INDEX p_idx ON p USING bitbm25 (title, body)").unwrap();
        assert!(crate::build::CUTS.load(Relaxed) > 0, "the build cut a segment");
        assert_eq!(desc_of("p_idx").order_field, Some(1));
        assert!(infos("p_idx").iter().all(|i| i.order_field == Some(1)), "the engine's own first-build choice never ran");
    }

    #[pg_test]
    fn one_field_index_unchanged() {
        fill(2_000, 5);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (positions = false)").unwrap();
        let mut b = bitbm25::Builder::new(desc_of("t_idx").build_options()).unwrap();
        Spi::connect(|c| {
            for r in c.select("SELECT ctid, body FROM t ORDER BY ctid", None, &[]).unwrap() {
                let tid: pg_sys::ItemPointerData = r.get(1).unwrap().unwrap();
                b.add(crate::ids::pack(tid), &r.get::<String>(2).unwrap().unwrap()).unwrap();
            }
        });
        let mut want = Vec::new();
        b.write_to(&mut want).unwrap();
        assert_eq!(bytes_of("t_idx"), [want], "the segment is Builder::add's over the same rows and options");
    }

    #[pg_test]
    fn build_options_reach_engine() {
        Spi::run(
            "CREATE TABLE m (id int, title text, body text);
             INSERT INTO m SELECT i, 'title ' || i, 'body ' || i FROM generate_series(1, 100) i;
             CREATE INDEX m_a ON m USING bitbm25 (title, body);
             CREATE INDEX m_k1 ON m USING bitbm25 (title bitbm25_text_ops (k1 = 0.5), body);
             CREATE INDEX m_sa ON m USING bitbm25 (title bitbm25_text_ops (search_tokenizer = 'whitespace'), body)",
        )
        .unwrap();
        assert_eq!(desc_of("m_k1").engine_schema().fields[0].params.k1, 0.5);
        assert_ne!(bytes_of("m_a"), bytes_of("m_k1"), "per-field k1 reaches the segment");
        assert_ne!(bytes_of("m_a"), bytes_of("m_sa"), "the search analyzer reaches the segment");
    }

    // ---- Task 10: HOT and the one-field path, pinned ----

    #[pg_test]
    fn covered_update_not_hot() {
        Spi::run(
            "CREATE TABLE h (id int, body text, price int4, note text) WITH (fillfactor = 50);
             INSERT INTO h SELECT i, 'body ' || i, i, 'n' FROM generate_series(1, 10) i;
             CREATE INDEX h_idx ON h USING bitbm25 (body, price)",
        )
        .unwrap();
        let hot = || Spi::get_one::<i64>("SELECT pg_stat_get_xact_tuples_hot_updated('h'::regclass)").unwrap().unwrap();
        let before = hot();
        Spi::run("UPDATE h SET price = price + 1 WHERE id = 1").unwrap();
        assert_eq!(hot(), before, "an update of a covered column is not HOT");
        Spi::run("UPDATE h SET note = 'm' WHERE id = 2").unwrap();
        assert_eq!(hot(), before + 1, "an update of an unindexed column is HOT");
    }

    #[pg_test]
    fn one_field_aminsert_no_extra_lookups() {
        Spi::run("CREATE TABLE t (id int, body text); CREATE INDEX t_idx ON t USING bitbm25 (body); INSERT INTO t VALUES (0, 'warm')").unwrap();
        let before = crate::testing::descriptor_reads();
        Spi::run("INSERT INTO t SELECT i, 'body ' || i FROM generate_series(1, 1000) i").unwrap();
        assert!(crate::testing::descriptor_reads() - before <= 1, "the descriptor is read from pages at most once over 1,000 inserts");
    }

    // ---- builds past maintenance_work_mem (scratch.rs; what ends one early: t/062) ----

    /// `n` rows of a title, a longer body whose positions a merge once held whole, keywords and ids; and
    /// what an index of them says beside its columns.
    fn long(n: usize) -> &'static str {
        Spi::run(&format!(
            "CREATE TABLE l (id int, title text, body text, tag text);
             INSERT INTO l SELECT i, 'w' || i % 50 || ' w' || i % 13,
                 (SELECT string_agg('t' || ((i::bigint * k * 7919 + k * k) % 3000), ' ') FROM generate_series(1, 60 + i % 40) k),
                 'tag' || i * 7919 % 20011
             FROM generate_series(1, {n}) i"
        ))
        .unwrap();
        "ON l USING bitbm25 (title, body, tag bitbm25_keyword_ops, id) WITH (tokenizer = 'whitespace', positions = true)"
    }

    /// CREATE INDEX and REINDEX hold no more than maintenance_work_mem while they merge, or the floor that
    /// `BuildMerge::memory` documents, and give the segment that a build with memory for the whole table
    /// gives. The merge before `BuildMerge` held 9 to 16 MB here.
    #[pg_test]
    fn build_past_memory_is_the_same_index() {
        let index = long(25_000);
        Spi::run(&format!("SET maintenance_work_mem = '256MB'; CREATE INDEX l_idx {index}")).unwrap();
        let want = bytes_of("l_idx");
        assert_eq!(want.len(), 1);
        let mut wrong = Vec::new();
        for (setting, most) in [("64kB", 600 << 10), ("1MB", 1 << 20), ("2MB", 2 << 20)] {
            Spi::run(&format!("SET maintenance_work_mem = '{setting}'")).unwrap();
            for sql in ["REINDEX INDEX l_idx".to_string(), format!("DROP INDEX l_idx; CREATE INDEX l_idx {index}")] {
                crate::build::FILES.store(0, Relaxed);
                Spi::run(&sql).unwrap();
                assert!(crate::build::FILES.load(Relaxed) > 4, "{setting}: {} runs", crate::build::FILES.load(Relaxed));
                assert!(bytes_of("l_idx") == want, "{setting}, {sql}: the segment");
                let held = crate::build::MERGE_HEAP.load(Relaxed);
                if held > most {
                    wrong.push(format!("{setting}, {sql}: {held} bytes"));
                }
            }
        }
        assert!(wrong.is_empty(), "merges past their memory: {wrong:#?}");
    }

    /// Under `engine_tuning = 'order=added'` the rows stay in the scan's order, through a merge too.
    #[pg_test]
    fn rows_as_added_stay_so_past_memory() {
        let index = long(5_000).replace("positions = true", "positions = true, engine_tuning = 'order=added'");
        let build = |memory: &str| {
            crate::build::FILES.store(0, Relaxed);
            Spi::run(&format!("SET maintenance_work_mem = '{memory}'; CREATE INDEX l_idx {index}")).unwrap();
            let bytes = bytes_of("l_idx");
            Spi::run("DROP INDEX l_idx").unwrap();
            (bytes, crate::build::FILES.load(Relaxed))
        };
        let ((want, one), (got, several)) = (build("256MB"), build("1MB"));
        assert!(one == 1 && several > 1, "{one} and {several} runs");
        assert!(got == want, "the segment of {several} runs");
    }

    /// This backend's files in the default tablespace's `pgsql_tmp`, and those of its parallel builds.
    /// (Other tests' backends have theirs there too.)
    fn temporary_files() -> usize {
        let mine = format!("pgsql_tmp{}.", std::process::id());
        std::fs::read_dir("base/pgsql_tmp").map_or(0, |d| d.filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(&mine)).count())
    }

    /// A write that the disk has no room for, whichever of a build's it is: `io-error` with 53100, and
    /// no file is left while the transaction goes on. The build after it is right.
    #[pg_test]
    fn full_disk_is_an_error() {
        let index = long(4_000);
        Spi::run(&format!("CREATE INDEX l_idx {index}")).unwrap();
        let want = bytes_of("l_idx");
        Spi::run(
            "DROP INDEX l_idx; SET maintenance_work_mem = '1MB'; ALTER TABLE l SET (parallel_workers = 2); ANALYZE l;
             CREATE FUNCTION pg_temp.state(q text) RETURNS text LANGUAGE plpgsql AS $f$
             DECLARE s text; h text;
             BEGIN EXECUTE q; RETURN 'built'; EXCEPTION WHEN OTHERS THEN GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, h = PG_EXCEPTION_HINT; RETURN s || ' ' || SQLERRM || ' ' || h; END $f$",
        )
        .unwrap();
        for workers in [0, 2] {
            Spi::run(&format!("SET max_parallel_maintenance_workers = {workers}")).unwrap();
            let mut at = 1;
            loop {
                crate::scratch::FULL_AT.store(at, Relaxed);
                let state: String = Spi::get_one_with_args("SELECT pg_temp.state($1)", &[format!("CREATE INDEX l_idx {index}").into()]).unwrap().unwrap();
                assert_eq!(temporary_files(), 0, "{workers} workers, write {at}");
                if state == "built" {
                    break;
                }
                let what = ["53100 could not write ", "53100 could not merge the temporary files of a bitbm25 build "];
                assert!(what.iter().any(|w| state.starts_with(w)) && state.ends_with("See bitbm25 error io-error."), "{workers} workers, write {at}: {state}");
                at += 1 + at / 4;
            }
            assert!(crate::scratch::FULL_AT.swap(0, Relaxed) > 0, "the last build had fewer writes");
            assert!(at > 40, "{workers} workers: a build of {at} writes at most");
            assert!(bytes_of("l_idx") == want, "{workers} workers: the segment");
            Spi::run("DROP INDEX l_idx").unwrap();
        }
    }

    /// A temporary file holds what is written where it is written, is mapped whole, empty or not, and
    /// goes with the last user of its bytes. The server's scratch meter counts it until then.
    #[pg_test]
    fn temporary_file_goes_with_its_bytes() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let live = || crate::scratch_server::METER.mine();
        let before = live();
        Spi::run("CREATE TABLE x (body text); CREATE INDEX x_idx ON x USING bitbm25 (body)").unwrap();
        let files = crate::scratch::TempFiles::of(&crate::testing::open_named("x_idx"));
        let mut f = files.file();
        let path = f.path();
        f.write_all(&[1; 10]).unwrap();
        assert_eq!(f.seek(SeekFrom::Start(20)).unwrap(), 20);
        f.write_all(&[2; 5]).unwrap();
        assert_eq!(f.seek(SeekFrom::Current(-10)).unwrap(), 15);
        f.write_all(&[3; 2]).unwrap();
        assert_eq!(f.seek(SeekFrom::End(-1)).unwrap(), 24);
        assert!(f.seek(SeekFrom::Current(-25)).is_err());
        assert_eq!((live() - before, temporary_files()), (25, 1));
        let want = [&[1u8; 10][..], &[0; 5], &[3; 2], &[0; 3], &[2; 5]].concat();
        let mut read = Vec::new();
        std::fs::File::open(&path).unwrap().read_to_end(&mut read).unwrap();
        assert_eq!(read, want, "by its path");
        let (bytes, empty) = (f.mapped().unwrap(), files.file().mapped().unwrap());
        assert_eq!(((*bytes).as_ref(), (*empty).as_ref()), (&want[..], &[][..]));
        let again = bytes.clone();
        drop((bytes, empty));
        assert_eq!((live() - before, temporary_files()), (25, 1), "its bytes have a user");
        drop(again);
        assert_eq!((live() - before, temporary_files()), (0, 0));
        drop(files.file());
        assert_eq!(temporary_files(), 0, "one never mapped goes too");
    }

    /// Unwinds past what `hold` makes of a temporary file with 10 bytes, as an error does, once a cancel has
    /// come: nothing that is dropped may raise it, or the backend aborts and the server restarts.
    fn dropped_by_an_error<T>(hold: fn(crate::scratch::TempFile) -> T) {
        use std::io::Write;
        Spi::run("SET log_temp_files = 0; CREATE TABLE x (body text); CREATE INDEX x_idx ON x USING bitbm25 (body)").unwrap();
        let files = crate::scratch::TempFiles::of(&crate::testing::open_named("x_idx"));
        // SAFETY: the flags that the signal's handler sets.
        let cancel = |on: i32| unsafe { (pg_sys::QueryCancelPending, pg_sys::InterruptPending) = (on, on) };
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut f = files.file();
            f.write_all(&[1; 10]).unwrap();
            let _held = hold(f);
            assert_eq!(temporary_files(), 1);
            cancel(1);
            std::panic::resume_unwind(Box::new("an error"));
        }));
        cancel(0);
        assert_eq!(unwound.unwrap_err().downcast_ref(), Some(&"an error"));
        assert_eq!(temporary_files(), 0);
        // SAFETY: a plain read.
        assert_eq!(unsafe { pg_sys::InterruptHoldoffCount }, 0);
    }

    #[pg_test]
    fn error_drops_a_file_while_a_cancel_waits() {
        dropped_by_an_error(|f| f);
    }

    #[pg_test]
    fn error_drops_a_mapped_file_while_a_cancel_waits() {
        dropped_by_an_error(|f| f.mapped().unwrap());
    }

    /// (What the buffer holds is written as it is dropped.)
    #[pg_test]
    fn error_drops_a_buffered_file_while_a_cancel_waits() {
        use std::io::Write;
        dropped_by_an_error(|f| {
            let mut f = std::io::BufWriter::new(f);
            f.write_all(&[2; 10]).unwrap();
            f
        });
    }
}
