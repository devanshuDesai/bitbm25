//! Tests of index options and row ids (Task 12).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::ids::{pack, page_ids, unpack};
    use crate::options::{field_options, from_relation, IndexOptions};

    fn opts(with: &str) -> IndexOptions {
        Spi::run("CREATE TABLE IF NOT EXISTS t (body text)").unwrap();
        Spi::run(&format!("CREATE INDEX t_idx ON t USING bitbm25 (body) {with}")).unwrap();
        let rel = unsafe { PgRelation::open_with_name("t_idx").unwrap() };
        from_relation(&rel)
    }

    fn create(with: &str) {
        opts(with);
    }

    #[pg_test]
    fn defaults() {
        let o = opts("");
        assert_eq!(o.analyzer.to_string(), "standard case=fold accents=fold maxtoken=256");
        assert_eq!((o.params.k1, o.params.b), (1.2, 0.75));
        assert_eq!(o.tuning, "");
        assert_eq!(o.max_mutable_segment_size, 4194304);
        assert_eq!(o.dead_percent_threshold, 0.2);
    }

    #[pg_test]
    fn tin_whitespace_maps_to_folding() {
        assert_eq!(opts("WITH (tokenizer = 'whitespace')").analyzer.to_string(), "whitespace case=fold accents=fold maxtoken=256");
    }

    #[pg_test]
    fn switches_override() {
        let o = opts("WITH (case_folding = 'preserve', accent_folding = 'preserve', max_token_bytes = 100, k1 = 0.9, b = 0.4)");
        assert_eq!(o.analyzer.to_string(), "standard case=preserve accents=preserve maxtoken=100");
        assert_eq!((o.params.k1, o.params.b), (0.9, 0.4));
    }

    #[pg_test]
    fn stemmer_codes() {
        assert_eq!(opts("WITH (stemmer = 'en')").analyzer.to_string(), "standard case=fold accents=fold stem=english maxtoken=256");
    }

    #[pg_test(error = "invalid value for index option \"stemmer\": \"xx\"")]
    fn stemmer_unknown() {
        create("WITH (stemmer = 'xx')");
    }

    #[pg_test(error = "stemmer needs case_folding = 'fold'")]
    fn stemmer_needs_fold() {
        create("WITH (stemmer = 'en', case_folding = 'preserve')");
    }

    #[pg_test(error = "value 1001 out of bounds for option \"k1\"")]
    fn k1_range() {
        create("WITH (k1 = 1001)");
    }

    #[pg_test(error = "value 1.5 out of bounds for option \"b\"")]
    fn b_range() {
        create("WITH (b = 1.5)");
    }

    #[pg_test(error = "value 1000 out of bounds for option \"max_mutable_segment_size\"")]
    fn mutable_size_range() {
        create("WITH (max_mutable_segment_size = 1000)");
    }

    #[pg_test(error = "value 3 out of bounds for option \"max_token_bytes\"")]
    fn token_bytes_range() {
        create("WITH (max_token_bytes = 3)");
    }

    macro_rules! refused {
        ($name:ident, $with:literal, $msg:literal) => {
            #[pg_test(error = $msg)]
            fn $name() {
                create($with);
            }
        };
    }
    refused!(refuse_score_stop_words, "WITH (score_stop_words = 'on')", "index option score_stop_words is not supported yet");
    refused!(refuse_initial_segment_count, "WITH (initial_segment_count = '4')", "index option initial_segment_count is not supported yet");
    refused!(refuse_target_segment_count, "WITH (target_segment_count = '4')", "index option target_segment_count is not supported yet");
    refused!(refuse_max_merged_segment_size, "WITH (max_merged_segment_size = '1000')", "index option max_merged_segment_size is not supported yet");
    refused!(refuse_graphemes, "WITH (graphemes = 'retain')", "graphemes = 'retain' is not supported yet");
    refused!(refuse_long_tokens, "WITH (long_tokens = 'truncate')", "long_tokens = 'truncate' is not supported yet");
    refused!(refuse_tokenizer, "WITH (tokenizer = 'ngram')", "invalid value for index option \"tokenizer\": \"ngram\"");

    #[pg_test]
    fn tin_defaults_accepted() {
        assert_eq!(opts("WITH (graphemes = 'emoji', long_tokens = 'split')").analyzer.to_string(), "standard case=fold accents=fold maxtoken=256");
    }

    #[pg_test]
    fn engine_tuning_passed() {
        assert_eq!(opts("WITH (engine_tuning = 'order=added')").tuning, "order=added");
    }

    #[pg_test(error = "unknown tuning \"nope=1\": the knobs are order=length and order=added")]
    fn engine_tuning_validated() {
        create("WITH (engine_tuning = 'nope=1')");
    }

    /// Opens index `name`.
    fn index(name: &str) -> PgRelation {
        unsafe { PgRelation::open_with_name(name).unwrap() }
    }

    #[pg_test]
    fn per_field_options_override() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (title text, body text)").unwrap();
        Spi::run("CREATE INDEX d_idx ON d USING bitbm25 (title bitbm25_text_ops (tokenizer = 'whitespace'), body bitbm25_text_ops (stemmer = 'en', k1 = 2.0)) WITH (k1 = 1.5, case_folding = 'fold')").unwrap();
        let (t, b) = (field_options(&index("d_idx"), 1), field_options(&index("d_idx"), 2));
        assert_eq!(t.params.k1, 1.5);
        assert_eq!(t.analyzer.to_string(), "whitespace case=fold accents=fold maxtoken=256");
        assert_eq!(b.params.k1, 2.0);
        assert_eq!(b.params.b, 0.75);
        assert_eq!(b.analyzer.to_string(), "standard case=fold accents=fold stem=english maxtoken=256");
    }

    #[pg_test]
    fn search_analyzer_resolves() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (title text, body text)").unwrap();
        Spi::run("CREATE INDEX d_idx ON d USING bitbm25 (title bitbm25_text_ops (search_tokenizer = 'whitespace'), body)").unwrap();
        let (t, b) = (field_options(&index("d_idx"), 1), field_options(&index("d_idx"), 2));
        assert_eq!(t.search_analyzer.map(|a| a.to_string()).as_deref(), Some("whitespace case=fold accents=fold maxtoken=256"));
        assert_eq!(t.analyzer.to_string(), "standard case=fold accents=fold maxtoken=256");
        assert!(b.search_analyzer.is_none());
    }

    #[pg_test]
    fn positions_and_gaps_options() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (title text, body text)").unwrap();
        Spi::run("CREATE INDEX d_idx ON d USING bitbm25 (title bitbm25_text_ops (positions = true), body) WITH (position_gaps = 'preserve')").unwrap();
        let (t, b) = (field_options(&index("d_idx"), 1), field_options(&index("d_idx"), 2));
        assert!(t.positions && !b.positions, "positions default off (Task 20's gate), on by opclass parameter");
        assert_eq!(t.gaps, bitbm25::PositionGaps::Preserve);
        assert_eq!(b.gaps, bitbm25::PositionGaps::Preserve);
    }

    #[pg_test(error = "invalid value for index option \"position_gaps\": \"x\"")]
    fn position_gaps_invalid() {
        create("WITH (position_gaps = 'x')");
    }

    #[pg_test(error = "invalid value for index option \"stopwords\": \"english\"")]
    fn stopwords_refused() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (body text)").unwrap();
        Spi::run("CREATE INDEX d_idx ON d USING bitbm25 (body bitbm25_text_ops (stopwords = 'english'))").unwrap();
    }

    #[pg_test]
    fn retired_settable_without_rebuild() {
        create("");
        let before: pg_sys::Oid = Spi::get_one("SELECT relfilenode FROM pg_class WHERE relname = 't_idx'").unwrap().unwrap();
        Spi::run("ALTER INDEX t_idx SET (retired = true)").unwrap();
        let after: pg_sys::Oid = Spi::get_one("SELECT relfilenode FROM pg_class WHERE relname = 't_idx'").unwrap().unwrap();
        assert_eq!(before, after);
        assert!(crate::options::is_retired(&index("t_idx")));
        assert!(!from_relation(&index("t_idx")).order_field.is_some());
    }

    #[pg_test]
    fn order_field_option() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (title text, body text)").unwrap();
        Spi::run("CREATE INDEX d_idx ON d USING bitbm25 (title, body) WITH (order_field = 'title')").unwrap();
        assert_eq!(from_relation(&index("d_idx")).order_field.as_deref(), Some("title"));
    }

    #[pg_test]
    fn opclass_defaults() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (body text, tags text[], meta jsonb, price int4, v varchar)").unwrap();
        Spi::run("CREATE INDEX d_idx ON d USING bitbm25 (body, tags, meta, price, v)").unwrap();
        let names: String = Spi::get_one(
            "SELECT string_agg(o.opcname::text, ',' ORDER BY k.i) FROM pg_index x, unnest(x.indclass::oid[]) WITH ORDINALITY k(c, i), pg_opclass o \
             WHERE x.indexrelid = 'd_idx'::regclass AND o.oid = k.c",
        )
        .unwrap()
        .unwrap();
        assert_eq!(names, "bitbm25_text_ops,bitbm25_text_array_ops,bitbm25_json_ops,bitbm25_column_ops,bitbm25_text_ops");
    }

    #[pg_test]
    fn array_operator_resolves() {
        // empty tables: the shapes only Task 3's descriptor reads (no datum is read)
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE TABLE d (tags text[]); CREATE INDEX d_idx ON d USING bitbm25 (tags)").unwrap();
        Spi::run("EXPLAIN SELECT * FROM d WHERE tags ==> 'a'").unwrap();
    }

    #[pg_test]
    fn tid_round_trip() {
        let tid = |block: u32, off: u16| pg_sys::ItemPointerData {
            ip_blkid: pg_sys::BlockIdData { bi_hi: (block >> 16) as u16, bi_lo: block as u16 },
            ip_posid: off,
        };
        let both = |t: pg_sys::ItemPointerData| pgrx::itemptr::item_pointer_get_both(t);
        let mut x = 7u64;
        let mut cases = vec![(0u32, 1u16), (u32::MAX - 1, u16::MAX)];
        for _ in 0..1000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            cases.push(((x >> 33) as u32 % (u32::MAX - 1), (x >> 8) as u16));
        }
        for &(b, o) in &cases {
            assert_eq!(both(unpack(pack(tid(b, o)))), (b, o));
            assert!(page_ids(b).contains(&pack(tid(b, o))));
        }
        let mut sorted = cases.clone();
        sorted.sort();
        let packed: Vec<u64> = sorted.iter().map(|&(b, o)| pack(tid(b, o))).collect();
        assert!(packed.windows(2).all(|w| w[0] <= w[1]), "pack keeps heap order");
    }

}
