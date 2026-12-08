//! Tests of index options and row ids (Task 12), and of the analysis options (analysis piece,
//! Task 12.1).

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

    /// The analyzer text form of `t (body)` indexed with `with`.
    fn analyzer(with: &str) -> String {
        create(with);
        field_options(&index("t_idx"), 1).analyzer.to_string()
    }

    /// An index `d_idx` on `d (title text, body text, tags text[], meta jsonb, n int4)` as `def`
    /// (the part after `USING bitbm25`).
    fn index_d(def: &str) -> PgRelation {
        Spi::run("CREATE TABLE IF NOT EXISTS d (title text, body text, tags text[], meta jsonb, n int4)").unwrap();
        Spi::run(&format!("CREATE INDEX d_idx ON d USING bitbm25 {def}")).unwrap();
        index("d_idx")
    }

    /// Index column `col`'s analyzer and search analyzer (empty: none) as text forms.
    fn field(rel: &PgRelation, col: i16) -> (String, String) {
        let f = field_options(rel, col);
        (f.analyzer.to_string(), f.search_analyzer.map(|a| a.to_string()).unwrap_or_default())
    }

    const DEFAULT: &str = "standard case=fold accents=fold maxtoken=256";

    #[pg_test]
    fn defaults() {
        let o = opts("");
        assert_eq!(field_options(&index("t_idx"), 1).analyzer.to_string(), DEFAULT);
        assert_eq!((o.params.k1, o.params.b), (1.2, 0.75));
        assert_eq!(o.tuning, "");
        assert_eq!(o.max_mutable_segment_size, 4194304);
        assert_eq!(o.dead_percent_threshold, 0.2);
        assert_eq!((o.target_segment_count, o.max_merged_segment_kb), (None, None));
    }

    #[pg_test]
    fn tin_whitespace_maps_to_folding() {
        assert_eq!(analyzer("WITH (tokenizer = 'whitespace')"), "whitespace case=fold accents=fold maxtoken=256");
    }

    #[pg_test]
    fn switches_override() {
        let a = analyzer("WITH (case_folding = 'preserve', accent_folding = 'preserve', max_token_bytes = 100, k1 = 0.9, b = 0.4)");
        assert_eq!(a, "standard case=preserve accents=preserve maxtoken=100");
        let o = from_relation(&index("t_idx"));
        assert_eq!((o.params.k1, o.params.b), (0.9, 0.4));
    }

    #[pg_test]
    fn stemmer_codes() {
        assert_eq!(analyzer("WITH (stemmer = 'en')"), "standard case=fold accents=fold stem=english maxtoken=256");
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

    // analysis piece: max_token_bytes is checked as every analysis option is, with an id
    #[pg_test(error = "invalid value for index option \"max_token_bytes\": \"3\"")]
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
    refused!(refuse_initial_segment_count, "WITH (initial_segment_count = '4')", "index option initial_segment_count is not supported yet");

    // execution-scale B1: 0b's refusals of these two TIN options turned into acceptance (int
    // options, ruling R22: a count, and kilobytes)
    #[pg_test]
    fn accept_target_segment_count() {
        assert_eq!(opts("WITH (target_segment_count = '4')").target_segment_count, Some(4));
    }

    #[pg_test]
    fn accept_max_merged_segment_size() {
        assert_eq!(opts("WITH (max_merged_segment_size = '1000')").max_merged_segment_kb, Some(1000));
    }
    // analysis piece: 'ngram' is a tokenizer now
    refused!(refuse_tokenizer, "WITH (tokenizer = 'nope')", "invalid value for index option \"tokenizer\": \"nope\"");

    #[pg_test]
    fn tin_defaults_accepted() {
        assert_eq!(analyzer("WITH (graphemes = 'emoji', long_tokens = 'split')"), DEFAULT);
    }

    // analysis piece: TIN's other values, refused by 0b, reach the text form
    #[pg_test]
    fn tin_graphemes_and_long_tokens() {
        assert_eq!(analyzer("WITH (graphemes = 'retain', long_tokens = 'truncate')"), "standard case=fold accents=fold maxtoken=256 long=truncate graphemes=retain");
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

    // analysis piece: 'english' is not an ISO code (stopwords take codes, as stemmer does)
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

    // ---- the analysis options (analysis piece, Task 12.1) ----

    #[pg_test]
    fn every_option_reaches_the_text_form() {
        let cases = [
            ("WITH (tokenizer = 'simple')", "simple case=fold accents=fold maxtoken=256"),
            ("WITH (tokenizer = 'literal')", "literal case=fold accents=fold maxtoken=256"),
            ("WITH (tokenizer = 'source_code')", "source_code case=fold accents=fold maxtoken=256"),
            ("WITH (tokenizer = 'chinese_compatible')", "chinese_compatible case=fold accents=fold maxtoken=256"),
            ("WITH (tokenizer = 'regex', regex_pattern = '\\w+')", "regex regex=%5Cw%2B case=fold accents=fold maxtoken=256"),
            ("WITH (tokenizer = 'ngram', ngram_min = 2, ngram_max = 3, ngram_prefix_only = true)", "ngram ngram=2,3 prefix_only=on case=fold accents=fold maxtoken=256"),
            (
                "WITH (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, token_chars = 'symbol, letter,digit')",
                "edge_ngram ngram=2,10 token_chars=letter,digit,symbol case=fold accents=fold maxtoken=256",
            ),
            (
                "WITH (accent_folding = 'ascii', stemmer = 'cs', stopwords = 'en, cs', stopword_list = 'Foo, bar  baz', min_token_bytes = 2, max_token_bytes = 100, long_tokens = 'truncate', graphemes = 'retain', alpha_num_only = 'on', trim)",
                "standard case=fold accents=ascii stem=czech stop=czech,english stoplist=bar%20baz%20foo mintoken=2 maxtoken=100 long=truncate graphemes=retain alnum_only=on trim=on",
            ),
            ("WITH (stemmer = 'pl', long_tokens = 'discard', graphemes = 'discard')", "standard case=fold accents=fold stem=polish maxtoken=256 long=discard graphemes=discard"),
            ("WITH (stopwords = 'hinglish')", "standard case=fold accents=fold stop=hinglish maxtoken=256"),
            ("WITH (stopword_list = 'it''s')", "standard case=fold accents=fold stoplist=it%27s maxtoken=256"),
        ];
        for (with, want) in cases {
            Spi::run("DROP INDEX IF EXISTS t_idx").unwrap();
            assert_eq!(analyzer(with), want, "{with}");
        }
    }

    #[pg_test]
    fn empty_value_clears_a_default() {
        let rel = index_d("(body bitbm25_text_ops (case_folding = 'preserve', stemmer = '')) WITH (stemmer = 'en')");
        assert_eq!(field(&rel, 1).0, "standard case=preserve accents=fold maxtoken=256");
    }

    #[pg_test]
    fn per_field_and_search_options() {
        let rel = index_d(
            "(title bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode'), \
              body bitbm25_text_ops (search_stopwords = 'en', search_max_token_bytes = 64))",
        );
        assert_eq!(field(&rel, 1), ("edge_ngram ngram=2,10 case=fold accents=fold maxtoken=256".into(), DEFAULT.into()));
        assert_eq!(field(&rel, 2), (DEFAULT.into(), "standard case=fold accents=fold stop=english maxtoken=64".into()));
    }

    #[pg_test]
    fn with_search_options_are_defaults() {
        let rel = index_d(
            "(title, body bitbm25_text_ops (search_tokenizer = 'simple'), tags bitbm25_text_array_ops (tokenizer = 'simple'), meta) \
             WITH (search_tokenizer = 'whitespace')",
        );
        let ws = "whitespace case=fold accents=fold maxtoken=256";
        assert_eq!(field(&rel, 1), (DEFAULT.into(), ws.into()));
        assert_eq!(field(&rel, 2).1, "simple case=fold accents=fold maxtoken=256", "the field's own search_tokenizer wins");
        assert_eq!(field(&rel, 3), ("simple case=fold accents=fold maxtoken=256".into(), String::new()), "the field's own tokenizer wins");
        assert_eq!(field(&rel, 0), (DEFAULT.into(), ws.into()), "jsonb sub-fields take WITH's search options");
    }

    #[pg_test]
    fn scopes_skip_and_refuse() {
        {
            let rel = index_d("(title bitbm25_text_ops (tokenizer = 'whitespace'), body) WITH (search_graphemes = 'retain')");
            assert_eq!(field(&rel, 1), ("whitespace case=fold accents=fold maxtoken=256".into(), String::new()));
            assert_eq!(field(&rel, 2).1, "standard case=fold accents=fold maxtoken=256 graphemes=retain");
        }
        Spi::run("DROP INDEX d_idx").unwrap();
        let rel = index_d("(meta) WITH (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode')");
        assert_eq!(field(&rel, 0), ("edge_ngram ngram=2,10 case=fold accents=fold maxtoken=256".into(), DEFAULT.into()));
    }

    #[pg_test]
    fn index_defaults_skipped_where_not_taken() {
        let rel = index_d("(title bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 4), body) WITH (stopwords = 'en', graphemes = 'retain', stemmer = 'en')");
        assert_eq!(field(&rel, 1).0, "edge_ngram ngram=2,4 case=fold accents=fold stem=english maxtoken=256");
        assert_eq!(field(&rel, 2).0, "standard case=fold accents=fold stem=english stop=english maxtoken=256 graphemes=retain");
    }

    #[pg_test]
    fn json_fields_take_index_level() {
        let rel = index_d("(meta) WITH (tokenizer = 'simple', stopwords = 'en')");
        assert_eq!(field(&rel, 0).0, "simple case=fold accents=fold stop=english maxtoken=256");
    }

    #[pg_test]
    fn bool_and_case_spellings() {
        assert_eq!(analyzer("WITH (tokenizer = 'Whitespace', trim = 'TR', alpha_num_only = 'Of')"), "whitespace case=fold accents=fold maxtoken=256 trim=on");
    }

    macro_rules! field_refused {
        ($name:ident, $def:literal, $msg:literal) => {
            #[pg_test(error = $msg)]
            fn $name() {
                index_d($def);
            }
        };
    }
    field_refused!(field_option_not_taken, "(body bitbm25_text_ops (tokenizer = 'whitespace', graphemes = 'retain'))", "index option \"graphemes\" doesn't apply to tokenizer \"whitespace\"");
    field_refused!(field_option_under_index_tokenizer, "(body bitbm25_text_ops (graphemes = 'retain')) WITH (tokenizer = 'whitespace')", "index option \"graphemes\" doesn't apply to tokenizer \"whitespace\"");
    field_refused!(search_option_not_taken, "(body bitbm25_text_ops (search_ngram_prefix_only = true))", "index option \"search_ngram_prefix_only\" doesn't apply to tokenizer \"unicode\"");
    field_refused!(search_regex_needs_pattern, "(body bitbm25_text_ops (search_tokenizer = 'regex'))", "tokenizer \"regex\" needs index option \"search_regex_pattern\"");
    field_refused!(search_trim_bad, "(body bitbm25_text_ops (search_trim = 'maybe'))", "invalid value for index option \"search_trim\": \"maybe\"");
    refused!(with_contradiction, "WITH (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 3, stopwords = 'en')", "index option \"stopwords\" doesn't apply to tokenizer \"edge_ngram\"");
    refused!(with_ngram_without_ngram_tokenizer, "WITH (ngram_min = 2, ngram_max = 3)", "index option \"ngram_min\" doesn't apply to tokenizer \"unicode\"");
    // grams are never cut: the long-token options do nothing on an n-gram field (cleanup-1 item 4)
    refused!(ngram_long_tokens, "WITH (tokenizer = 'ngram', ngram_min = 2, ngram_max = 3, long_tokens = 'truncate')", "index option \"long_tokens\" doesn't apply to tokenizer \"ngram\"");
    field_refused!(edge_ngram_max_token_bytes, "(body bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 3, max_token_bytes = 100))", "index option \"max_token_bytes\" doesn't apply to tokenizer \"edge_ngram\"");
    refused!(reading_form_not_for_zh, "WITH (tokenizer = 'lindera_zh', lindera_reading_form = true)", "index option \"lindera_reading_form\" doesn't apply to tokenizer \"lindera_zh\"");
    refused!(regex_needs_pattern, "WITH (tokenizer = 'regex')", "tokenizer \"regex\" needs index option \"regex_pattern\"");
    refused!(ngram_needs_bounds, "WITH (tokenizer = 'ngram', ngram_min = 2)", "tokenizer \"ngram\" needs index options \"ngram_min\" and \"ngram_max\"");
    refused!(ngram_bounds_order, "WITH (tokenizer = 'ngram', ngram_min = 4, ngram_max = 3)", "invalid value for index option \"ngram_max\": \"3\"");
    refused!(bad_regex, "WITH (tokenizer = 'regex', regex_pattern = '(')", "invalid value for index option \"regex_pattern\": \"(\"");
    refused!(empty_regex, "WITH (tokenizer = 'regex', regex_pattern = '')", "invalid value for index option \"regex_pattern\": \"\"");
    refused!(empty_stopword_list, "WITH (stopword_list = ' , ')", "invalid value for index option \"stopword_list\": \" , \"");
    refused!(bad_accent_folding, "WITH (accent_folding = 'x')", "invalid value for index option \"accent_folding\": \"x\"");
    refused!(bad_stopwords_code, "WITH (stopwords = 'en,xx')", "invalid value for index option \"stopwords\": \"en,xx\"");
    refused!(bad_stopwords_empty_item, "WITH (stopwords = 'en,')", "invalid value for index option \"stopwords\": \"en,\"");
    refused!(bad_token_chars, "WITH (tokenizer = 'edge_ngram', ngram_min = 1, ngram_max = 2, token_chars = 'letter,nope')", "invalid value for index option \"token_chars\": \"letter,nope\"");
    refused!(bad_chinese_convert, "WITH (tokenizer = 'chinese_compatible', chinese_convert = 'x')", "invalid value for index option \"chinese_convert\": \"x\"");
    refused!(bad_long_tokens, "WITH (long_tokens = 'x')", "invalid value for index option \"long_tokens\": \"x\"");
    refused!(bad_graphemes, "WITH (graphemes = 'x')", "invalid value for index option \"graphemes\": \"x\"");
    refused!(bad_ngram_min, "WITH (tokenizer = 'ngram', ngram_min = 0, ngram_max = 3)", "invalid value for index option \"ngram_min\": \"0\"");
    refused!(bad_ngram_max, "WITH (tokenizer = 'ngram', ngram_min = 1, ngram_max = 256)", "invalid value for index option \"ngram_max\": \"256\"");
    refused!(bad_min_token_bytes, "WITH (min_token_bytes = 2693)", "invalid value for index option \"min_token_bytes\": \"2693\"");
    refused!(bad_trim, "WITH (trim = 'maybe')", "invalid value for index option \"trim\": \"maybe\"");
    refused!(stemmer_without_stemmer, "WITH (stemmer = 'sq')", "invalid value for index option \"stemmer\": \"sq\"");

    /// Security review: `score_stop_words` counts toward the clause's cap as `order_field` does
    /// (1600 bytes of value: 24 + (4 + 16 + 1 + 1600) padded to 4).
    #[pg_test(error = "index options of one clause hold 1648 bytes, more than 1536")]
    fn score_stop_words_over_cap() {
        create(&format!("WITH (score_stop_words = '{}')", "w,".repeat(800)));
    }

    /// The same cap when `ALTER INDEX` sets it (Postgres validates the merged options).
    #[pg_test(error = "index options of one clause hold 1648 bytes, more than 1536")]
    fn score_stop_words_over_cap_alter() {
        create("");
        Spi::run(&format!("ALTER INDEX t_idx SET (score_stop_words = '{}')", "w,".repeat(800))).unwrap();
    }

    /// The error `score_stop_words_over_cap` must match (24 + (4 + 11 + 1 + 1600)).
    #[pg_test(error = "index options of one clause hold 1640 bytes, more than 1536")]
    fn order_field_over_cap() {
        create(&format!("WITH (order_field = '{}')", "w".repeat(1600)));
    }

    /// Two lists of 1000 and 600 bytes: over the clause's 1536 together (as Postgres stores them).
    #[pg_test(error = "index options of one clause hold 1672 bytes, more than 1536")]
    fn long_clause() {
        let (a, b) = ("a ".repeat(500), "b ".repeat(300));
        index_d(&format!("(body bitbm25_text_ops (stopword_list = '{a}', search_stopword_list = '{b}'))"));
    }

    /// Near the cap, an index builds and opens (2,000 bytes of attoptions crashed the backend).
    #[pg_test]
    fn long_list_under_the_cap() {
        let a = "a ".repeat(740);
        let rel = index_d(&format!("(body bitbm25_text_ops (stopword_list = '{a}')) WITH (stopword_list = '{a}')"));
        assert_eq!(field(&rel, 1).0, "standard case=fold accents=fold stoplist=a maxtoken=256");
        Spi::run("INSERT INTO d (body) VALUES ('a b'); SELECT count(*) FROM d WHERE body ==> 'b'").unwrap();
    }

    #[pg_test]
    fn option_errors_have_fields() {
        use crate::diag_tests::tests::fields;
        Spi::run("CREATE TABLE e (body text, tags text[])").unwrap();
        let f = fields("CREATE INDEX ON e USING bitbm25 (body bitbm25_text_ops (tokenizer = 'whitespace', graphemes = 'retain'))");
        assert_eq!(f[0], "22023", "{f:?}");
        assert_eq!(f[2], "graphemes applies to tokenizer unicode.");
        assert_eq!(f[3], "Drop graphemes, or name a tokenizer that takes it: body bitbm25_text_ops (tokenizer = 'unicode', graphemes = 'retain').  See bitbm25 error option-invalid.");
        let f = fields("CREATE INDEX ON e USING bitbm25 (body) WITH (tokenizer = 'regex')");
        assert_eq!(f[3], "Give it: CREATE INDEX ... WITH (tokenizer = 'regex', regex_pattern = '<value>').  See bitbm25 error option-invalid.");
        let f = fields("CREATE INDEX ON e USING bitbm25 (tags bitbm25_text_array_ops (tokenizer = 'whitespace', graphemes = 'retain'))");
        assert!(f[3].contains("tags bitbm25_text_array_ops (tokenizer = 'unicode', graphemes = 'retain')"), "{f:?}");
        let f = fields("CREATE INDEX ON e USING bitbm25 (body) WITH (tokenizer = 'edge_ngram', ngram_min = 1, ngram_max = 2, stopword_list = 'it''s')");
        assert!(f[3].contains("stopword_list = 'it''s'"), "quotes doubled in the clause: {f:?}");
    }

    #[pg_test]
    fn not_built_names_the_feature() {
        use crate::diag_tests::tests::fields;
        Spi::run("CREATE TABLE e (body text)").unwrap();
        let mut cases = vec![];
        if !cfg!(feature = "jieba") {
            cases.push(("tokenizer = 'jieba'", "jieba", "jieba"));
        }
        if !cfg!(feature = "icu") {
            cases.push(("tokenizer = 'icu'", "icu", "icu"));
        }
        if !cfg!(feature = "lindera-ja") {
            cases.push(("tokenizer = 'lindera_ja'", "lindera_ja", "lindera-ja"));
        }
        if !cfg!(feature = "chinese-convert") {
            cases.push(("tokenizer = 'chinese_compatible', chinese_convert = 't2s'", "chinese_convert", "chinese-convert"));
        }
        for (with, tokenizer, feature) in cases {
            let f = fields(&format!("CREATE INDEX ON e USING bitbm25 (body) WITH ({with})"));
            assert_eq!(f[0], "0A000", "{with}: {f:?}");
            assert_eq!(f[2], format!("tokenizer = {tokenizer}, feature = {feature}"));
            assert!(f[3].contains(&format!("cargo feature {feature}")) && f[3].ends_with("See bitbm25 error analyzer-not-built."), "{f:?}");
        }
    }

    #[cfg(not(feature = "jieba"))]
    #[pg_test(error = "the jieba tokenizer is not in this build: build with the cargo feature jieba, or use a package that has it")]
    fn not_built_at_open() {
        let mut d = crate::descriptor::fresh(&index_d("(body)"));
        d.base.fields[0].analyzer = "jieba case=fold accents=fold maxtoken=256".into();
        d.engine_schema();
    }

    /// Rows matching `q` on `col` of table `tab`.
    fn hits(tab: &str, col: &str, q: &str) -> i64 {
        Spi::get_one(&format!("SELECT count(*) FROM {tab} WHERE {col} ==> '{q}'")).unwrap().unwrap()
    }

    #[pg_test]
    fn analysis_takes_effect() {
        for (name, with) in [("s1", "stopwords = 'en'"), ("s2", "stopword_list = 'cat'"), ("s3", "min_token_bytes = 4")] {
            Spi::run(&format!("CREATE TABLE {name} (body text); INSERT INTO {name} VALUES ('the cat'), ('a horse'); CREATE INDEX ON {name} USING bitbm25 (body) WITH ({with})")).unwrap();
        }
        assert_eq!((hits("s1", "body", "the"), hits("s1", "body", "cat")), (0, 1));
        assert_eq!((hits("s2", "body", "cat"), hits("s2", "body", "the")), (0, 1));
        assert_eq!((hits("s3", "body", "cat"), hits("s3", "body", "horse")), (0, 1));
        Spi::run(
            "CREATE TABLE ac (title text); INSERT INTO ac VALUES ('database systems'), ('data'); \
             CREATE INDEX ON ac USING bitbm25 (title bitbm25_text_ops (tokenizer = 'edge_ngram', ngram_min = 2, ngram_max = 10, search_tokenizer = 'unicode'))",
        )
        .unwrap();
        assert_eq!((hits("ac", "title", "datab"), hits("ac", "title", "da")), (1, 2));
    }

    /// The options of an index with no WITH clause are never parsed again: every scan, plan and
    /// estimate reads them (whole-branch review: 57 options parsed per call).
    #[pg_test]
    fn default_options_not_reparsed() {
        create("");
        let rel = index("t_idx");
        let before = crate::options::AMOPTIONS_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        for _ in 0..10 {
            from_relation(&rel);
            crate::options::is_retired(&rel);
            field_options(&rel, 1);
        }
        assert_eq!(crate::options::AMOPTIONS_CALLS.load(std::sync::atomic::Ordering::Relaxed), before);
    }

    /// The cap counts what Postgres stores: every option of the column, padded k1 included (a
    /// padded number would otherwise slip past it into an oversized pg_attribute row).
    #[pg_test(error = "index options of one clause hold 1952 bytes, more than 1536")]
    fn cap_counts_every_option() {
        let pad = " ".repeat(1900);
        index_d(&format!("(body bitbm25_text_ops (k1 = '{pad}1.2', stemmer = 'en'))"));
    }

    // per-field k1 and b are checked as every option is (a negative value was ignored)
    field_refused!(negative_k1, "(body bitbm25_text_ops (k1 = -0.5))", "invalid value for index option \"k1\": \"-0.5\"");
    field_refused!(b_over_one, "(body bitbm25_text_ops (b = 1.5))", "invalid value for index option \"b\": \"1.5\"");

    // ---- the analysis features (Task 12.2): each test runs in a build with its feature ----

    /// `f (body text)` with `rows`, indexed with `with`; the field's analyzer text form.
    #[allow(dead_code)]
    fn feature_index(rows: &[&str], with: &str) -> String {
        Spi::run("CREATE TABLE f (body text)").unwrap();
        for r in rows {
            Spi::run(&format!("INSERT INTO f VALUES ('{r}')")).unwrap();
        }
        Spi::run(&format!("CREATE INDEX f_idx ON f USING bitbm25 (body) WITH ({with})")).unwrap();
        field_options(&index("f_idx"), 1).analyzer.to_string()
    }

    #[cfg(feature = "icu")]
    #[pg_test]
    fn icu_field() {
        assert_eq!(feature_index(&["ภาษาไทย, hello!", "other"], "tokenizer = 'icu', accent_folding = 'preserve'"), "icu case=fold accents=preserve maxtoken=256");
        assert_eq!(hits("f", "body", "ไทย"), 1);
    }

    #[cfg(feature = "jieba")]
    #[pg_test]
    fn jieba_field() {
        assert_eq!(feature_index(&["南京市长江大桥", "other"], "tokenizer = 'jieba', jieba_search_mode = false"), "jieba search_mode=off case=fold accents=fold maxtoken=256");
        assert_eq!(hits("f", "body", "长江大桥"), 1);
    }

    #[cfg(feature = "chinese-convert")]
    #[pg_test]
    fn convert_field() {
        assert_eq!(feature_index(&["漢字", "other"], "tokenizer = 'chinese_compatible', chinese_convert = 't2s'"), "chinese_compatible convert=t2s case=fold accents=fold maxtoken=256");
        assert_eq!(hits("f", "body", "汉"), 1);
    }

    #[cfg(feature = "lindera-ja")]
    #[pg_test]
    fn lindera_ja_field() {
        assert_eq!(feature_index(&["東京都に住む", "other"], "tokenizer = 'lindera_ja', accent_folding = 'preserve'"), "lindera_ja case=fold accents=preserve maxtoken=256");
        assert_eq!(hits("f", "body", "東京"), 1);
        let rel = index_d("(body bitbm25_text_ops (tokenizer = 'lindera_ja', lindera_nfkc = true, lindera_reading_form = true, lindera_keep_whitespace = true, accent_folding = 'preserve'))");
        assert_eq!(field(&rel, 1).0, "lindera_ja nfkc=on reading_form=on keep_whitespace=on case=fold accents=preserve maxtoken=256");
    }

    #[cfg(feature = "lindera-ko")]
    #[pg_test]
    fn lindera_ko_field() {
        assert_eq!(feature_index(&["한국어 형태소 분석기"], "tokenizer = 'lindera_ko'"), "lindera_ko case=fold accents=fold maxtoken=256");
        let rel = index_d("(body bitbm25_text_ops (tokenizer = 'lindera_ko', lindera_reading_form = true))");
        assert_eq!(field(&rel, 1).0, "lindera_ko reading_form=on case=fold accents=fold maxtoken=256");
    }

    // ---- without a backend ----

    #[cfg(test)]
    mod unit {
        use crate::options::{resolve, takes, value_text, Clause, OptionError, Picked, ANALYSIS, LANGUAGES, STEMMERS, TOKENIZERS};

        /// `pairs` as a field's parameters (level 3).
        fn picked<'a>(pairs: &[(&str, &'a str)]) -> Picked<'a> {
            let mut p = Picked::default();
            for (name, v) in pairs {
                let i = ANALYSIS.iter().position(|o| o.name.to_str().unwrap() == *name).unwrap();
                p.0[i] = Some((v, 3));
            }
            p
        }

        fn at() -> Clause {
            Clause { column: Some(("body".into(), "bitbm25_text_ops")) }
        }

        fn id(e: &OptionError) -> String {
            match e {
                OptionError::Ours(d) => d.id().to_string(),
                OptionError::Engine(e) => match bitbm25::diagnostic(e) {
                    Some(bitbm25::Diagnostic::Refused { id, .. }) => id.to_string(),
                    _ => e.to_string(),
                },
            }
        }

        /// What tokenizer `t` needs beside it.
        fn needs(t: &str) -> Vec<(&'static str, &'static str)> {
            match t {
                "regex" => vec![("regex_pattern", "\\w+")],
                "ngram" | "edge_ngram" => vec![("ngram_min", "2"), ("ngram_max", "3")],
                _ => vec![],
            }
        }

        #[test]
        fn takes_matches_the_engine() {
            // active values: none is a default the engine would ignore
            let sample = |name: &str| match name {
                "regex_pattern" => "\\w+",
                "ngram_min" => "2",
                "ngram_max" => "3",
                "token_chars" => "letter,digit,symbol",
                "jieba_search_mode" => "false",
                "chinese_convert" => "t2s",
                "case_folding" => "preserve",
                "accent_folding" => "ascii",
                "stemmer" | "stopwords" => "en",
                "stopword_list" => "foo",
                "min_token_bytes" => "2",
                "max_token_bytes" => "100",
                "long_tokens" => "truncate",
                "graphemes" => "retain",
                _ => "true",
            };
            for &t in TOKENIZERS {
                let mut pairs = vec![("tokenizer", t)];
                pairs.extend(needs(t));
                let form = match resolve(&picked(&pairs), &at()) {
                    Ok(a) => Some(a.to_string()),
                    Err(e) => {
                        assert_eq!(id(&e), "analyzer-not-built", "{t}");
                        None
                    }
                };
                for (i, o) in ANALYSIS.iter().enumerate().skip(1) {
                    let name = o.name.to_str().unwrap();
                    let mut with = pairs.clone();
                    with.push((name, sample(name)));
                    let got = resolve(&picked(&with), &at());
                    if takes(t, name) {
                        if let Err(e) = &got {
                            assert_eq!(id(e), "analyzer-not-built", "{t} {name}");
                        }
                    } else {
                        let e = got.err().unwrap_or_else(|| panic!("{t} took {name}"));
                        assert_eq!(id(&e), "option-invalid", "{t} {name}");
                        // the engine refuses the key too
                        if let Some(form) = &form {
                            let text = format!("{form} {}={}", o.key, value_text(i, sample(name)).unwrap().unwrap());
                            assert!(text.parse::<bitbm25::Analyzer>().is_err(), "the engine takes {text}");
                        }
                    }
                }
            }
        }

        #[test]
        fn languages_match_the_engine() {
            let parses = |k: &str, name: &str| format!("standard {k}={name}").parse::<bitbm25::Analyzer>().is_ok();
            for &code in LANGUAGES {
                let name = bitbm25::analysis_language(code).unwrap_or_else(|| panic!("{code}"));
                assert!(parses("stop", name), "{code}");
                assert_eq!(parses("stem", name), STEMMERS.contains(&code), "{code}");
            }
            for a in b'a'..=b'z' {
                for b in b'a'..=b'z' {
                    let code = String::from_utf8(vec![a, b]).unwrap();
                    assert_eq!(bitbm25::analysis_language(&code).is_some(), LANGUAGES.contains(&code.as_str()), "{code}");
                }
            }
            assert_eq!((LANGUAGES.len(), STEMMERS.len()), (35, 20));
        }

        #[test]
        fn no_key_injection() {
            for (name, v) in [("token_chars", "letter trim=on"), ("case_folding", "fold stem=english"), ("stopwords", "en stem=english"), ("max_token_bytes", "100 trim=on")] {
                let t = if name == "token_chars" { "edge_ngram" } else { "unicode" };
                let mut pairs = vec![("tokenizer", t), (name, v)];
                pairs.extend(needs(t));
                let e = resolve(&picked(&pairs), &at()).err().unwrap_or_else(|| panic!("{name} = {v}"));
                assert_eq!(id(&e), "option-invalid", "{name} = {v}");
                let OptionError::Ours(d) = e else { panic!() };
                assert!(d.message().starts_with(&format!("invalid value for index option \"{name}\"")), "{name} = {v}: refused as a bad value");
            }
        }
    }
}
