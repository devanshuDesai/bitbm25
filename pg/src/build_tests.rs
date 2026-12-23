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

    #[pg_test]
    fn build_cuts_segments_at_memory() {
        fill(50_000, 5);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        crate::build::CUTS.store(0, std::sync::atomic::Ordering::Relaxed);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert!(crate::build::CUTS.load(std::sync::atomic::Ordering::Relaxed) > 1, "the build cut more than one segment");
        let m = manifest_of("t_idx");
        let stats: Vec<_> = m.segments.iter().map(|s| s.stats()).collect();
        assert!(bitbm25::merge_plan(&stats, 0.2).is_empty(), "the segments are as merge_plan leaves them");
        assert_eq!(m.segments.iter().map(|s| s.rows).sum::<u64>(), 50_000);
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
        let rel = crate::testing::open_named(index);
        let m = manifest_of(index);
        m.segments.iter().map(|e| crate::page::chain::read_chain(&rel, &e.chain, crate::page::stamp::Kind::Segment, crate::page::meta::read_meta(&rel).blocks).unwrap().as_ref().to_vec()).collect()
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
}

