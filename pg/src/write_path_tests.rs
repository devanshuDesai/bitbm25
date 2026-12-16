//! Tests of the write path's pending records (write-path plan Task 2): pre-analyzed records beside
//! raw ones, the strict decoding both kinds share and the encoded-record limit. Checked block
//! access is block_access_tests.rs.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;
    use crate::test_helpers::{cleanup, entropy_text, flush_all, twin_bits, twin_tables};
    use crate::testing::{manifest_of, meta_of, open_named};

    pub(crate) const BIG: &str = "max_mutable_segment_size = 67108864";

    fn kinds(index: &str) -> Vec<String> {
        Spi::get_one::<Vec<String>>(&format!("SELECT bitbm25.test_pending_kinds('{index}'::regclass)")).unwrap().unwrap_or_default()
    }

    pub(crate) fn bodies(index: &str) -> Vec<Vec<u8>> {
        let hex = Spi::get_one::<Vec<String>>(&format!("SELECT array_agg(encode(b, 'hex') ORDER BY n) FROM unnest(bitbm25.test_pending_bodies('{index}'::regclass)) WITH ORDINALITY AS u(b, n)")).unwrap().unwrap_or_default();
        hex.iter().map(|h| (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()).collect()
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn rewrite(index: &str, n: usize, body: &[u8]) {
        Spi::run(&format!("SELECT bitbm25.test_rewrite_pending_body('{index}'::regclass, {n}, '\\x{}'::bytea)", hex(body))).unwrap();
    }

    /// `sql` raises `index-corrupted`; its fields.
    pub(crate) fn corrupted(sql: &str) -> Vec<String> {
        let f = fields(sql);
        assert!(f[3].ends_with("See bitbm25 error index-corrupted."), "{sql}: {f:?}");
        f
    }

    fn search(index: &str) -> String {
        format!("SELECT bitbm25.test_search_bits('{index}'::regclass, 'w1 OR w2 OR a', 10)")
    }

    pub(crate) fn verify(index: &str) -> String {
        format!("SELECT bitbm25.verify('{index}'::regclass)")
    }

    fn accounting(index: &str) -> (i64, i64, i64, i64, i64) {
        Spi::connect(|c| {
            let r = c.select(&format!("SELECT * FROM bitbm25.test_page_accounting('{index}'::regclass)"), None, &[]).unwrap().first();
            (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap(), r.get(3).unwrap().unwrap(), r.get(4).unwrap().unwrap(), r.get(5).unwrap().unwrap())
        })
    }

    fn varint(o: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            o.push(v as u8 | 0x80);
            v >>= 7;
        }
        o.push(v as u8);
    }

    /// An analyzed body's framed section (its length's varint and the section).
    fn framed_section(body: &[u8]) -> Vec<u8> {
        let (mut n, mut shift, mut at) = (0u64, 0, 0);
        loop {
            let b = body[at];
            n |= ((b & 0x7f) as u64) << shift;
            at += 1;
            if b < 0x80 {
                break;
            }
            shift += 7;
        }
        body[..at + n as usize].to_vec()
    }

    /// Rows of English words and corpus terms (w0..w99), `n` of them.
    fn docs(n: usize, seed: u64) -> Vec<String> {
        const WORDS: [&str; 16] = ["running", "dogs", "the", "quick", "brown", "foxes", "jumped", "over", "lazy", "cats", "and", "a", "searching", "indexes", "faster", "queries"];
        let corpus = bitbm25::oracle::corpus(n, seed, 30);
        corpus.iter().enumerate().map(|(i, c)| format!("{} {} w{} {}", WORDS[i % 16], WORDS[(i * 7 + 3) % 16], i % 100, c.replace('t', "w"))).collect()
    }

    /// Twenty queries of one-character words (an ngram analyzer without positions, where a longer
    /// word is a phrase).
    const NGRAM_FLAT: [&str; 20] = [
        "w", "q OR z", "o AND NOT x", "1 OR 2 OR 3", "a", "e OR i", "n AND r", "s", "d OR g", "t", "u AND NOT v", "4 OR 5", "6", "7 AND 8", "9 OR 0", "b", "c OR f", "h AND NOT k", "l OR m", "p",
    ];
    /// Twenty queries over `docs`' words (the brief's count).
    const QUERIES: [&str; 20] = [
        "w1", "w2 w3", "running OR dogs", "w5 AND NOT w6", "quick brown", "w10 OR w20 OR w30", "searching", "[w7, w8] AND NOT w9", "the OR a", "lazy cats", "foxes AND jumped", "over",
        "indexes faster", "queries OR searching", "w0", "w99 OR w50", "dogs AND NOT w1", "brown AND NOT quick", "w11 w12", "jumped OR w42 OR lazy",
    ];

    // ---- pre-analyzed records ----

    #[pg_test]
    fn analyzed_records_exact() {
        let configs = ["tokenizer = 'unicode'", "tokenizer = 'whitespace'", "tokenizer = 'unicode', stemmer = 'en', stopwords = 'en'", "tokenizer = 'ngram', ngram_min = 1, ngram_max = 3"];
        for cfg in configs {
            for positions in [false, true] {
                Spi::run(&format!(
                    "CREATE TABLE t (id int, body text);
                     CREATE INDEX t_raw ON t USING bitbm25 (body) WITH ({cfg}, positions = {positions}, {BIG}, pending_analyzed = false);
                     CREATE INDEX t_an ON t USING bitbm25 (body) WITH ({cfg}, positions = {positions}, {BIG}, pending_analyzed = true)"
                ))
                .unwrap();
                for (i, d) in docs(300, 7).iter().enumerate() {
                    Spi::run(&format!("INSERT INTO t VALUES ({i}, '{d}')")).unwrap();
                }
                let k = kinds("t_an");
                assert_eq!(k.len(), 300);
                assert!(k.iter().all(|k| k == "analyzed"), "{cfg}: {k:?}");
                assert!(kinds("t_raw").iter().all(|k| k == "raw"));
                // a word of several grams is a phrase: without positions, one-gram words only
                let mut queries = if cfg.contains("ngram") && !positions { NGRAM_FLAT.to_vec() } else { QUERIES.to_vec() };
                if positions {
                    queries.push("\"quick brown\"");
                }
                assert_eq!(twin_bits("t_raw", "t_an", &queries), "ok", "{cfg}, positions {positions}");
                flush_all("t_raw");
                flush_all("t_an");
                assert_eq!(twin_bits("t_raw", "t_an", &queries), "ok", "{cfg}, positions {positions}, flushed");
                Spi::run(&format!("CREATE INDEX t_fresh ON t USING bitbm25 (body) WITH ({cfg}, positions = {positions})")).unwrap();
                assert_eq!(twin_bits("t_an", "t_fresh", &queries), "ok", "{cfg}, positions {positions}, fresh");
                Spi::run("DROP TABLE t").unwrap();
            }
        }
    }

    #[pg_test]
    fn mixed_lists_exact() {
        Spi::run(&format!(
            "CREATE TABLE t (id int, body text);
             CREATE INDEX t_raw ON t USING bitbm25 (body) WITH (positions = true, {BIG}, pending_analyzed = false);
             CREATE INDEX t_mix ON t USING bitbm25 (body) WITH (positions = true, {BIG})"
        ))
        .unwrap();
        let d = docs(300, 11);
        for batch in 0..6 {
            Spi::run(&format!("ALTER INDEX t_mix SET (pending_analyzed = {})", batch % 2 == 0)).unwrap();
            let values: Vec<String> = (batch * 50..batch * 50 + 50).map(|i| format!("({i}, '{}')", d[i])).collect();
            Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        }
        let k = kinds("t_mix");
        assert_eq!(k.iter().filter(|k| *k == "analyzed").count(), 150, "{k:?}");
        assert_eq!(k.iter().filter(|k| *k == "raw").count(), 150);
        assert_eq!(twin_bits("t_raw", "t_mix", &QUERIES), "ok");
        flush_all("t_raw");
        flush_all("t_mix");
        assert_eq!(twin_bits("t_raw", "t_mix", &QUERIES), "ok");
    }

    fn field_stats(index: &str, field: i32) -> (i64, i64) {
        Spi::connect(|c| {
            let r = c.select(&format!("SELECT * FROM bitbm25.test_field_stats('{index}'::regclass, {field})"), None, &[]).unwrap().first();
            (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap())
        })
    }

    #[pg_test]
    fn zero_term_rows_exact() {
        Spi::run(&format!(
            "CREATE TABLE z (id int, body text, tags text[]);
             CREATE INDEX z_raw ON z USING bitbm25 (body, tags) WITH ({BIG}, pending_analyzed = false);
             CREATE INDEX z_an ON z USING bitbm25 (body, tags) WITH ({BIG}, pending_analyzed = true);
             INSERT INTO z VALUES (1, '', ARRAY[]::text[]), (2, '!!!', ARRAY['']), (3, NULL, NULL), (4, 'apple pie', ARRAY['red', 'green']),
               (5, '  ', ARRAY['!!', '']), (6, 'pie', NULL), (7, NULL, ARRAY['red'])"
        ))
        .unwrap();
        Spi::run("CREATE INDEX z_fresh ON z USING bitbm25 (body, tags)").unwrap();
        for f in [0, 1] {
            let raw = field_stats("z_raw", f);
            assert_eq!(field_stats("z_an", f), raw, "field {f}");
            assert_eq!(field_stats("z_fresh", f), raw, "field {f}, fresh");
        }
        assert_eq!(twin_bits("z_raw", "z_an", &["apple", "pie", "apple OR pie"]), "ok");
    }

    /// d(id, doc jsonb, grp int) twice: `jt_raw` indexed raw, `jt_an` pre-analyzed.
    fn json_twins() {
        for (t, analyzed) in [("jt_raw", false), ("jt_an", true)] {
            Spi::run(&format!("CREATE TABLE {t} (id int, doc jsonb, grp int); CREATE INDEX {t}_idx ON {t} USING bitbm25 (doc, grp) WITH ({BIG}, pending_analyzed = {analyzed})")).unwrap();
        }
    }

    fn insert_twins(values: &str) {
        for t in ["jt_raw", "jt_an"] {
            Spi::run(&format!("INSERT INTO {t} VALUES {values}")).unwrap();
        }
    }

    /// Each record's path count, read from its head.
    fn record_paths(index: &str) -> Vec<u32> {
        let rel = open_named(index);
        crate::pending::heads(&rel).into_iter().map(|h| h.paths).collect()
    }

    const JSON_SQL: [&str; 5] = [
        "SELECT id FROM {t} WHERE doc->>'c' ==> 'x' OR CASE WHEN jsonb_typeof(doc->'a') = 'number' THEN (doc->>'a')::bigint > 0 END ORDER BY id",
        "SELECT id, grp, doc->'a', doc->'b' FROM {t} WHERE (doc->>'b')::bool = true OR doc->>'c' ==> 'x' ORDER BY id",
        "SELECT id, grp FROM {t} WHERE doc->>'d' ==> 'y' ORDER BY id",
        "SELECT id, doc->'a' FROM {t} WHERE doc->>'a' ==> 'text' ORDER BY id",
        "SELECT count(*) FROM {t} WHERE doc->>'c' ==> 'x'",
    ];

    #[pg_test]
    fn jsonb_typed_columns_exact() {
        json_twins();
        insert_twins(r#"(1, '{"a": 1}', 10)"#);
        insert_twins(r#"(2, '{"b": true}', 20)"#);
        insert_twins(r#"(3, '{"c": "x"}', 30)"#);
        insert_twins(r#"(4, '{"a": "text"}', 40)"#);
        insert_twins(r#"(5, '{"d": "y", "a": 5}', 50)"#);
        let rel = open_named("jt_an_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let counts: Vec<usize> = record_paths("jt_an_idx").into_iter().map(|p| desc.columns().count_for(p as usize).unwrap()).collect();
        pgrx::notice!("columns per record: {counts:?}");
        assert_eq!(counts, [4, 6, 7, 7, 8]);
        assert_eq!(crate::pending::pending_rows(&rel).len(), 5, "every record decodes");
        twin_tables("jt_raw", "jt_an", &JSON_SQL).unwrap();
        flush_all("jt_an_idx");
        flush_all("jt_raw_idx");
        twin_tables("jt_raw", "jt_an", &JSON_SQL).unwrap();
    }

    #[pg_test]
    fn record_prefix_enforced() {
        Spi::run(&format!("CREATE TABLE j (id int, doc jsonb, grp int); CREATE INDEX j_idx ON j USING bitbm25 (doc, grp) WITH ({BIG}, pending_analyzed = false)")).unwrap();
        Spi::run(r#"INSERT INTO j VALUES (1, '{"a": 1}', 1), (2, '{"b": true}', 2), (3, '{"c": "x"}', 3), (4, '{"d": "y"}', 4)"#).unwrap();
        assert_eq!(record_paths("j_idx")[0], 1);
        let original = bodies("j_idx")[0].clone();
        // column 7 (path d's keyword) in a record written under one path (4 columns)
        let mut past_columns = vec![0u8];
        past_columns.extend([1, 7, 11, 1, b'z', 0]);
        // text field 3 in a record written under one path (1 field)
        let mut past_fields = vec![1u8, 3, 0, 1, 1, b'z'];
        past_fields.extend([0, 0]);
        for body in [past_columns, past_fields] {
            rewrite("j_idx", 0, &body);
            corrupted(&search("j_idx"));
            corrupted("SELECT id FROM j WHERE doc->>'d' ==> 'z'");
            corrupted(&verify("j_idx"));
            rewrite("j_idx", 0, &original);
        }
        Spi::run(&verify("j_idx")).unwrap();
    }

    /// A raw body: one text field `field` with `many` and `items`, then no values.
    fn raw_text(field: u8, many: u8, items: &[&str]) -> Vec<u8> {
        let mut b = vec![1, field, many, items.len() as u8];
        for s in items {
            b.push(s.len() as u8);
            b.extend(s.as_bytes());
        }
        b.extend([0, 0]);
        b
    }

    #[pg_test]
    fn raw_texts_refusals() {
        Spi::run(&format!(
            "CREATE TABLE r (id int, body text, tags text[], doc jsonb);
             CREATE INDEX r_idx ON r USING bitbm25 (body, tags, doc) WITH ({BIG}, pending_analyzed = false);
             CREATE TABLE r2 (LIKE r); CREATE INDEX r2_idx ON r2 USING bitbm25 (body, tags, doc) WITH ({BIG}, pending_analyzed = false);
             INSERT INTO r VALUES (1, 'apple', ARRAY['x'], '{{\"k\": \"v\"}}');
             INSERT INTO r2 VALUES (1, 'apple', ARRAY['x'], '{{\"k\": \"v\"}}')"
        ))
        .unwrap();
        let original = bodies("r_idx")[0].clone();
        // fields: 0 body (single), 1 tags (multiple), 2 the path k (single)
        let mut repeated = vec![2u8, 0, 0, 1, 1, b'a', 0, 0, 1, 1, b'b'];
        repeated.extend([0, 0]);
        let mut descending = vec![2u8, 1, 1, 1, 1, b'a', 0, 0, 1, 1, b'b'];
        descending.extend([0, 0]);
        let refused = [
            raw_text(0, 2, &["a"]),
            raw_text(0, 0, &["a", "b"]),
            repeated,
            descending,
            raw_text(0, 1, &["a", "b"]),
            raw_text(0, 1, &["a"]),
            raw_text(2, 1, &["a", "b"]),
            raw_text(2, 1, &["a"]),
            raw_text(1, 0, &["a"]),
        ];
        for (i, body) in refused.iter().enumerate() {
            rewrite("r_idx", 0, body);
            let f = corrupted(&search("r_idx"));
            assert!(!f[2].is_empty(), "case {i}: {f:?}");
            corrupted(&verify("r_idx"));
        }
        // accepted, and counted as the twin counts the same row
        for (body, row) in [(raw_text(1, 1, &[]), "NULL, ARRAY[]::text[]"), (raw_text(0, 0, &[""]), "'', NULL")] {
            rewrite("r_idx", 0, &body);
            Spi::run(&verify("r_idx")).unwrap();
            Spi::run(&format!("DROP TABLE r2; CREATE TABLE r2 (LIKE r); CREATE INDEX r2_idx ON r2 USING bitbm25 (body, tags, doc) WITH ({BIG}, pending_analyzed = false); INSERT INTO r2 VALUES (1, {row}, '{{\"k\": \"v\"}}')")).unwrap();
            for f in [0, 1] {
                assert_eq!(field_stats("r_idx", f), field_stats("r2_idx", f), "{row}: field {f}");
            }
        }
        // NULL: the field absent
        rewrite("r_idx", 0, &[0, 0, 0]);
        Spi::run(&verify("r_idx")).unwrap();
        rewrite("r_idx", 0, &original);
        Spi::run(&verify("r_idx")).unwrap();
    }

    fn set_limit(n: i64) {
        Spi::run(&format!("SET bitbm25.test_position_limit = {n}")).unwrap();
    }

    fn overflow_chains(index: &str) -> usize {
        kinds(index).iter().filter(|k| k.ends_with("+overflow")).count()
    }

    #[pg_test]
    fn raw_preflight() {
        Spi::run(&format!(
            "CREATE TABLE p (id int, tags text[], a text, b text);
             CREATE INDEX p_idx ON p USING bitbm25 (tags, a, b) WITH (tokenizer = 'whitespace', position_gaps = 'preserve', positions = true, {BIG}, pending_analyzed = false);
             INSERT INTO p VALUES (0, ARRAY['seed'], 'seed', NULL)"
        ))
        .unwrap();
        set_limit(1000);
        let elements = |n: usize| (0..n).map(|i| format!("'e{}'", (b'a' + i as u8) as char)).collect::<Vec<_>>().join(",");
        let state = || (bodies("p_idx"), accounting("p_idx"), overflow_chains("p_idx"));
        let before = state();
        let f = fields(&format!("INSERT INTO p VALUES (1, ARRAY[{}], NULL, NULL)", elements(11)));
        assert!(f[3].ends_with("See bitbm25 error row-positions-over-limit."), "{f:?}");
        assert!(f[1].contains("p_idx"), "{f:?}");
        assert_eq!(state(), before, "a refused row leaves no trace");
        // the span limit over two fields: 600 + 600 terms
        let words = |n: usize| vec!["x"; n].join(" ");
        let f = fields(&format!("INSERT INTO p VALUES (2, NULL, '{}', '{}')", words(600), words(600)));
        assert!(f[3].ends_with("See bitbm25 error row-positions-over-limit."), "{f:?}");
        assert_eq!(state(), before);
        Spi::run(&format!("INSERT INTO p VALUES (3, ARRAY[{}], NULL, NULL)", elements(10))).unwrap();
        Spi::run(&format!("INSERT INTO p VALUES (4, NULL, '{}', '{}')", words(400), words(400))).unwrap();
        flush_all("p_idx");
        assert_eq!(meta_of("p_idx").pending.rows, 0);
        set_limit(0);
    }

    /// v(id, body, tags, nums, n) twice-indexed: v_raw raw, v_an pre-analyzed.
    fn value_twins() {
        Spi::run(&format!(
            "CREATE TABLE v (id int, body text, tags text[], nums int[], n int);
             CREATE INDEX v_raw ON v USING bitbm25 (body, tags, nums, n) WITH ({BIG}, pending_analyzed = false);
             CREATE INDEX v_an ON v USING bitbm25 (body, tags, nums, n) WITH ({BIG}, pending_analyzed = true)"
        ))
        .unwrap();
    }

    #[pg_test]
    fn values_shapes_both_kinds() {
        value_twins();
        Spi::run(
            "INSERT INTO v VALUES (1, NULL, NULL, NULL, 1), (2, '', ARRAY[]::text[], ARRAY[]::int[], NULL), (3, 'a', ARRAY[NULL]::text[], ARRAY[NULL]::int[], 3),
               (4, 'a b', ARRAY['a', NULL, 'b'], ARRAY[1, NULL, 3], 4)",
        )
        .unwrap();
        assert_eq!(twin_bits("v_raw", "v_an", &["a", "b", "a OR b"]), "ok");
        for f in [0, 1] {
            assert_eq!(field_stats("v_raw", f), field_stats("v_an", f), "field {f}");
        }
        Spi::run("CREATE INDEX v_fresh ON v USING bitbm25 (body, tags, nums, n)").unwrap();
        assert_eq!(twin_bits("v_raw", "v_fresh", &["a", "b", "a OR b"]), "ok");
        // columns: 0 nums (int[]), 1 n (int)
        let scalar_multi: Vec<u8> = [vec![1, 1, 13, 1, 1], 7i64.to_le_bytes().to_vec(), vec![0]].concat();
        let wrong_element: Vec<u8> = vec![1, 0, 13, 1, 11, 1, b'x', 0];
        for index in ["v_raw", "v_an"] {
            let original = bodies(index)[0].clone();
            let texts = if index == "v_raw" { vec![0u8] } else { framed_section(&original) };
            for values in [&scalar_multi, &wrong_element] {
                rewrite(index, 0, &[texts.clone(), values.clone()].concat());
                corrupted(&search(index));
                corrupted(&verify(index));
            }
            rewrite(index, 0, &original);
        }
        flush_all("v_raw");
        flush_all("v_an");
        assert_eq!(twin_bits("v_raw", "v_an", &["a", "b", "a OR b"]), "ok");
    }

    /// Text in emoji, CJK and Latin letters, up to 300 characters.
    fn wide_chars(n: usize, seed: u64) -> Vec<String> {
        const CHARS: [&str; 12] = ["😀", "🎉", "漢", "字", "東", "京", "a", "b", "é", "ß", "ñ", "z"];
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let len = 1 + (x >> 33) as usize % 300;
                (0..len).map(|i| CHARS[((x >> (i % 50)) as usize + i * 7) % CHARS.len()]).collect::<Vec<_>>().join("")
            })
            .collect()
    }

    pub(crate) fn segment_sha(index: &str, n: usize) -> String {
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_segment_sha('{index}'::regclass, {n})")).unwrap().unwrap()
    }

    #[pg_test]
    fn analyzer_options_round_trip() {
        for (k, cfg) in ["tokenizer = 'ngram', ngram_min = 2, ngram_max = 2", "tokenizer = 'ngram', ngram_min = 1, ngram_max = 255", "tokenizer = 'ngram', ngram_min = 255, ngram_max = 255", "tokenizer = 'edge_ngram', ngram_min = 1, ngram_max = 255"]
            .into_iter()
            .enumerate()
        {
            Spi::run(&format!(
                "CREATE TABLE g (id int, body text);
                 CREATE INDEX g_raw ON g USING bitbm25 (body) WITH ({cfg}, positions = true, {BIG}, pending_analyzed = false);
                 CREATE INDEX g_an ON g USING bitbm25 (body) WITH ({cfg}, positions = true, {BIG}, pending_analyzed = true)"
            ))
            .unwrap();
            for (i, d) in wide_chars(40, k as u64 + 3).iter().enumerate() {
                Spi::run(&format!("INSERT INTO g VALUES ({i}, '{d}')")).unwrap();
            }
            let queries = ["漢字", "😀🎉", "ab", "東京", "éß"];
            assert_eq!(twin_bits("g_raw", "g_an", &queries), "ok", "{cfg}");
            flush_all("g_raw");
            flush_all("g_an");
            let n = manifest_of("g_an").segments.len() - 1;
            assert_eq!(segment_sha("g_raw", n), segment_sha("g_an", n), "{cfg}: the flushed segments are byte-equal");
            cleanup("g_an");
            Spi::run(&verify("g_an")).unwrap();
            Spi::run("DROP TABLE g").unwrap();
        }
    }

    #[pg_test]
    fn partition_by_flush_from_records() {
        for (t, analyzed) in [("pb_raw", false), ("pb_an", true)] {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, grp int, body text);
                 INSERT INTO {t} SELECT g, g % 30, 'w' || g % 10 || ' w' || g % 7 FROM generate_series(1, 3000) g; ANALYZE {t};
                 CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, grp) WITH (partition_by = 'grp', target_segment_count = 4, {BIG}, pending_analyzed = {analyzed});
                 INSERT INTO {t} SELECT 10000 + g, (g % 3) * 14, 'w1 new' || g FROM generate_series(1, 60) g"
            ))
            .unwrap();
        }
        let rel = open_named("pb_an_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let key = desc.key_columns();
        let touched: std::collections::BTreeSet<u16> = crate::pending::pending_rows(&rel).iter().map(|r| desc.range_of_row(&key, r.values())).collect();
        assert_eq!(touched.len(), 3, "groups 0, 14 and 28 fall in three of the four ranges: {touched:?}");
        assert!(kinds("pb_an_idx").iter().all(|k| k == "analyzed"));
        let before = manifest_of("pb_an_idx").segments.len();
        flush_all("pb_an_idx");
        flush_all("pb_raw_idx");
        assert_eq!(manifest_of("pb_an_idx").segments.len() - before, touched.len(), "one segment per range touched");
        let sql = [
            "SELECT id, bitbm25.score(ctid) FROM {t} WHERE body ==> 'w1 OR new5' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 20",
            "SELECT id FROM {t} WHERE body ==> 'w1' AND grp = 14 ORDER BY id",
            "SELECT bitbm25.index_info('{t}_idx')->'partition_by'",
        ];
        twin_tables("pb_raw", "pb_an", &sql).unwrap();
    }

    /// Bodies whose values half breaks one of R21's value rules, for the columns of `strict()`:
    /// 0 flag bool, 1 r int4range, 2 n int, 3 arr int[], then path a: 4 keyword, 5 int, 6 float.
    fn refusal_values() -> Vec<(&'static str, Vec<u8>)> {
        let int = |v: i64| v.to_le_bytes().to_vec();
        vec![
            ("bool byte 2", vec![1, 0, 7, 2, 0]),
            ("range flag bit 5", vec![1, 1, 12, 0x20, 0, 0, 0]),
            ("empty range with a bound", [vec![1, 1, 12, 0x01, 1], int(3), vec![0, 0]].concat()),
            ("infinite lower bound with a value", [vec![1, 1, 12, 0x08, 1], int(3), vec![0, 0]].concat()),
            ("multi in a scalar column", [vec![1, 2, 13, 1, 1], int(7), vec![0]].concat()),
            ("keyword in an int array", vec![1, 3, 13, 1, 11, 1, b'x', 0]),
            ("multi in a multi", vec![1, 3, 13, 1, 13, 0, 0]),
            ("descending columns", [vec![2, 2, 1], int(1), vec![0, 7, 1, 0]].concat()),
            ("repeated column", [vec![2, 2, 1], int(1), vec![2, 1], int(2), vec![0]].concat()),
            ("column past the record's prefix", vec![1, 9, 11, 1, b'x', 0]),
            ("duplicate impure reference", vec![0, 2, 5, 5]),
            ("impure keyword column", vec![0, 1, 4]),
            ("impure declared column", vec![0, 1, 2]),
            ("tag of another kind", [vec![1, 2, 2], int(1), vec![0]].concat()),
            ("varint's tenth byte above 1", vec![1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02, 7, 1, 0]),
            ("bytes past the end", vec![0, 0, 9]),
        ]
    }

    /// s(id, body, flag, r, n, arr, doc) twice-indexed: s_raw raw, s_an pre-analyzed; one row each,
    /// which discovers path a.
    fn strict() {
        Spi::run(&format!(
            "CREATE TABLE s (id int, body text, flag bool, r int4range, n int, arr int[], doc jsonb);
             CREATE INDEX s_raw ON s USING bitbm25 (body, flag, r, n, arr, doc) WITH ({BIG}, pending_analyzed = false);
             CREATE INDEX s_an ON s USING bitbm25 (body, flag, r, n, arr, doc) WITH ({BIG}, pending_analyzed = true);
             INSERT INTO s VALUES (1, 'w1 w2', true, '[1,5)', 3, ARRAY[1, NULL], '{{\"a\": 1}}')"
        ))
        .unwrap();
    }

    /// Each refusal body in place of record 0 of both indexes: a query and `verify` raise
    /// `index-corrupted`; the original body restored reads again.
    fn refuse_each() {
        for index in ["s_raw", "s_an"] {
            let original = bodies(index)[0].clone();
            let texts = if index == "s_raw" { vec![1, 0, 0, 1, 2, b'w', b'1'] } else { framed_section(&original) };
            for (case, values) in refusal_values() {
                rewrite(index, 0, &[texts.clone(), values].concat());
                let f = fields(&search(index));
                assert!(f[3].ends_with("See bitbm25 error index-corrupted."), "{index}, {case}: {f:?}");
                corrupted(&verify(index));
            }
            rewrite(index, 0, &original);
            Spi::run(&verify(index)).unwrap();
        }
    }

    #[pg_test]
    fn decode_values_refusals() {
        strict();
        refuse_each();
    }

    #[pg_test]
    fn w0_records_still_read() {
        strict();
        Spi::run(
            r#"INSERT INTO s VALUES (2, 'w3', false, 'empty', NULL, ARRAY[]::int[], '{"a": "not a number", "b": true}'),
                 (3, NULL, NULL, '(,7]', -1, NULL, '{"a": 2.5, "b": "text"}'), (4, 'w4', true, '[3,)', 2147483647, ARRAY[NULL, NULL]::int[], '{"c": [1, 2]}'),
                 (5, 'w5', NULL, NULL, NULL, NULL, NULL)"#,
        )
        .unwrap();
        let rel = open_named("s_raw");
        let rows = crate::pending::pending_rows(&rel);
        assert_eq!(rows.len(), 5, "every W0-shaped record decodes under the strict rules");
        assert!(rows.iter().any(|r| !r.raw().unwrap().impure.is_empty()), "an impure number among them");
        assert_eq!(twin_bits("s_raw", "s_an", &["w1", "w3 OR w4", "w5"]), "ok");
        Spi::run(&verify("s_raw")).unwrap();
        refuse_each();
    }

    #[pg_test]
    fn analyzed_overflow_round_trip() {
        Spi::run(&format!(
            "CREATE TABLE o (id int, body text);
             CREATE INDEX o_raw ON o USING bitbm25 (body) WITH (positions = true, {BIG}, pending_analyzed = false);
             CREATE INDEX o_an ON o USING bitbm25 (body) WITH (positions = true, {BIG}, pending_analyzed = true)"
        ))
        .unwrap();
        Spi::run(&format!("INSERT INTO o VALUES (1, '{} needle'), (2, 'needle in a small row')", entropy_text(5, 200_000))).unwrap();
        assert_eq!(kinds("o_an"), ["analyzed+overflow", "analyzed"]);
        let q = ["needle", "\"small row\"", "needle AND NOT small"];
        assert_eq!(twin_bits("o_raw", "o_an", &q), "ok");
        flush_all("o_an");
        flush_all("o_raw");
        assert_eq!(twin_bits("o_raw", "o_an", &q), "ok");
        Spi::run(&verify("o_an")).unwrap();
    }

    #[pg_test]
    fn analyzed_overflow_crc_checked() {
        Spi::run(&format!("CREATE TABLE o (id int, body text); CREATE INDEX o_an ON o USING bitbm25 (body) WITH (positions = true, {BIG}, pending_analyzed = true)")).unwrap();
        Spi::run(&format!("INSERT INTO o VALUES (1, '{}')", entropy_text(6, 200_000))).unwrap();
        let rel = open_named("o_an");
        let chain = crate::pending::heads(&rel)[0].chain.expect("an overflow record");
        Spi::run(&format!("SELECT bitbm25.test_corrupt('o_an'::regclass, {})", chain.first)).unwrap();
        crate::view::forget(&rel);
        corrupted(&search("o_an"));
        corrupted(&verify("o_an"));
    }

    #[pg_test]
    fn malformed_records_refused() {
        Spi::run(&format!(
            "CREATE TABLE m (id int, body text); CREATE INDEX m_an ON m USING bitbm25 (body) WITH (tokenizer = 'whitespace', positions = true, {BIG}, pending_analyzed = true);
             INSERT INTO m VALUES (1, 'a b')"
        ))
        .unwrap();
        let original = bodies("m_an")[0].clone();
        let framed = |section: &[u8]| {
            let mut b = Vec::new();
            varint(&mut b, section.len() as u64);
            b.extend(section);
            b.extend([0, 0]);
            b
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("section past the body", vec![0x7f, 1, 0]),
            ("field past the record's fields", framed(&[1, 5, 1, 0, 1, 0, 1, b'a', 1, 0])),
            ("fewer fields than counted", framed(&[2, 0, 1, 0, 1, 0, 1, b'a', 1, 0])),
            ("tf of zero", framed(&[1, 0, 1, 0, 1, 0, 1, b'a', 0])),
            ("terms out of order", framed(&[1, 0, 2, 0, 2, 0, 1, b'b', 1, 0, 0, 1, b'a', 1, 1])),
            ("shared prefix past the previous term", framed(&[1, 0, 2, 0, 2, 0, 1, b'a', 1, 0, 3, 1, b'b', 1, 1])),
            ("tf sum unlike dl", framed(&[1, 0, 3, 0, 1, 0, 1, b'a', 1, 0])),
            ("bytes after the last field", framed(&[1, 0, 1, 0, 1, 0, 1, b'a', 1, 0, 9])),
            ("cut short", framed(&[1, 0, 1, 0, 1, 0, 5, b'a'])),
        ];
        for (case, body) in cases {
            rewrite("m_an", 0, &body);
            let f = corrupted(&search("m_an"));
            assert!(!f[2].is_empty(), "{case}: the engine's message is the DETAIL: {f:?}");
            corrupted(&verify("m_an"));
        }
        // a term twice at one position: zero position gaps
        rewrite("m_an", 0, &framed(&[1, 0, 2, 0, 1, 0, 1, b'a', 2, 0, 0]));
        Spi::run(&verify("m_an")).unwrap();
        Spi::run(&search("m_an")).unwrap();
        rewrite("m_an", 0, &original);
    }

    // ---- heads ----

    fn append_head(index: &str, len: i64, paths: i64, chain: &[u8], pages: i32) {
        Spi::run(&format!("SELECT bitbm25.test_append_head('{index}'::regclass, {len}, {paths}, '\\x{}'::bytea, {pages})", hex(chain))).unwrap();
    }

    fn three_paths(t: &str) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int, body text, doc jsonb); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH ({BIG}, pending_analyzed = false);
             INSERT INTO {t} VALUES (1, 'w1', '{{\"a\": \"x\", \"b\": \"y\", \"c\": \"z\"}}')"
        ))
        .unwrap();
    }

    #[pg_test]
    fn head_fixtures() {
        use crate::pending::RecordKind;
        // (i) a W0-style raw overflow head whose length has bit 30 set, over a real one-page chain
        three_paths("h1");
        let len = (1i64 << 30) + 5;
        append_head("h1_idx", len | (1 << 31), 3, &[7u8; 100], 1);
        let h = crate::pending::heads(&open_named("h1_idx")).pop().unwrap();
        assert!(matches!(h.kind, RecordKind::Raw) && h.len as i64 == len && h.paths == 3 && h.overflow, "{h:?}");
        let chain = h.chain.unwrap();
        corrupted(&search("h1_idx"));
        let (result, peak): (String, i64) = Spi::connect(|c| {
            let r = c.select(&format!("SELECT result, peak_bytes FROM bitbm25.test_read_chain('h1_idx'::regclass, {}, {}, {len}, 1)", chain.first, chain.chain_id), None, &[]).unwrap().first();
            (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap())
        });
        assert!(result.starts_with("Shape") || result.starts_with("Length"), "{result}");
        assert!(peak < 2 << 20, "{peak}");
        // (ii) the analyzed flag
        three_paths("h2");
        append_head("h2_idx", 5, 3 | (1 << 31), &[0, 0, 0, 0, 0], 0);
        let h = crate::pending::heads(&open_named("h2_idx")).pop().unwrap();
        assert!(matches!(h.kind, RecordKind::Analyzed) && h.paths == 3 && !h.overflow, "{h:?}");
        // (iii) 2^31 - 1 paths without the flag: raw, past the descriptor's paths
        three_paths("h3");
        append_head("h3_idx", 2, (1i64 << 31) - 1, &[0, 0], 0);
        let h = crate::pending::heads(&open_named("h3_idx")).pop().unwrap();
        assert!(matches!(h.kind, RecordKind::Raw) && h.paths == (1 << 31) - 1, "{h:?}");
        corrupted(&search("h3_idx"));
    }

    #[pg_test]
    fn jsonb_paths_between_records() {
        json_twins();
        insert_twins(r#"(1, '{"a": 1, "c": "x"}', 1), (2, '{"c": "y"}', 2)"#);
        insert_twins(r#"(3, '{"z": "new", "c": "x"}', 3)"#);
        let rel = open_named("jt_an_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &crate::page::meta::read_meta(&rel));
        let z = desc.paths.iter().position(|p| p.path == ["z"]).unwrap();
        let rows = crate::pending::pending_rows(&rel);
        let col = desc.path_column(z, &bitbm25::ColumnKind::Keyword).unwrap() as usize;
        assert_eq!(rows[0].values()[col], bitbm25::Value::Null, "an older record reads NULL for a newer path");
        twin_tables("jt_raw", "jt_an", &["SELECT id FROM {t} WHERE doc->>'z' ==> 'new' ORDER BY id", "SELECT id FROM {t} WHERE doc->>'c' ==> 'x' ORDER BY id", "SELECT id, doc->'z' FROM {t} WHERE doc->>'c' ==> 'x OR y' ORDER BY id"]).unwrap();
    }

    fn too_large(sql: &str) {
        let f = fields(sql);
        assert!(f[3].ends_with("See bitbm25 error pending-record-too-large."), "{sql}: {f:?}");
        assert_eq!(f[0], "54000", "{f:?}");
    }

    #[pg_test]
    fn body_limit_exact() {
        Spi::run(&format!(
            "CREATE TABLE b (id int, body text, n int);
             CREATE INDEX b_an ON b USING bitbm25 (body, n) WITH ({BIG}, pending_analyzed = true);
             CREATE TABLE br (id int, body text, n int);
             CREATE INDEX b_raw ON br USING bitbm25 (body, n) WITH ({BIG}, pending_analyzed = false)"
        ))
        .unwrap();
        let rows = ["'w1 w2 w3 apple'", "'!!! ...'", "NULL", &format!("'{}'", "b".repeat(119)), &format!("'{}'", "b".repeat(120))];
        for (table, index) in [("b", "b_an"), ("br", "b_raw")] {
            for (i, text) in rows.iter().enumerate() {
                Spi::run("RESET bitbm25.test_body_limit").unwrap();
                Spi::run(&format!("INSERT INTO {table} VALUES ({i}, {text}, 7)")).unwrap();
                let len = bodies(index).last().unwrap().len();
                if index == "b_an" && i >= 3 {
                    let section = framed_section(bodies(index).last().unwrap());
                    assert_eq!(section.len() - if i == 3 { 1 } else { 2 }, 127 + i - 3, "the framing crosses 127/128");
                }
                let state = || (kinds(index), overflow_chains(index), accounting(index).3);
                let before = state();
                Spi::run(&format!("SET bitbm25.test_body_limit = {}", len - 1)).unwrap();
                too_large(&format!("INSERT INTO {table} VALUES ({}, {text}, 7)", 100 + i));
                assert_eq!(state(), before, "{index} row {i}: a refusal leaves nothing behind");
                assert_eq!(before.2, 0, "nothing in flight");
                Spi::run(&format!("SET bitbm25.test_body_limit = {len}")).unwrap();
                Spi::run(&format!("INSERT INTO {table} VALUES ({}, {text}, 7)", 200 + i)).unwrap();
            }
        }
        Spi::run("RESET bitbm25.test_body_limit").unwrap();
    }

    #[pg_test]
    fn twin_bits_detects_difference() {
        Spi::run(&format!(
            "CREATE TABLE k (id int, body text); INSERT INTO k SELECT g, 'w' || g % 10 || ' w' || g % 3 FROM generate_series(1, 100) g;
             CREATE INDEX k_a ON k USING bitbm25 (body) WITH (k1 = 1.2); CREATE INDEX k_b ON k USING bitbm25 (body) WITH (k1 = 1.3)"
        ))
        .unwrap();
        assert_ne!(twin_bits("k_a", "k_b", &["w1 OR w2"]), "ok");
    }

    #[pg_test]
    fn option_defaults_without_reloptions() {
        Spi::run("CREATE TABLE d (body text); CREATE INDEX d_idx ON d USING bitbm25 (body)").unwrap();
        assert_eq!(crate::options::pending_analyzed(&open_named("d_idx")), crate::options::PENDING_ANALYZED_DEFAULT);
        assert_eq!(crate::options::flush_bytes(&open_named("d_idx")), crate::options::FLUSH_BYTES_DEFAULT as u64);
        Spi::run("ALTER INDEX d_idx SET (pending_analyzed = true, max_mutable_segment_size = 262144)").unwrap();
        assert!(crate::options::pending_analyzed(&open_named("d_idx")));
        assert_eq!(crate::options::flush_bytes(&open_named("d_idx")), 262144);
    }

    fn analyzer_bound() -> (i64, i64) {
        let got = Spi::get_one::<i64>("SELECT bitbm25.test_row_analyzer_bytes()").unwrap().unwrap();
        let bound = (1 << 20) + crate::descriptor::live_row_analyzers().iter().map(|f| 256 + 32 * *f as i64).sum::<i64>();
        (got, bound)
    }

    #[pg_test]
    fn row_analyzer_bounded() {
        let analyzers = ["tokenizer = 'unicode'", "tokenizer = 'whitespace'", "tokenizer = 'ngram', ngram_min = 2, ngram_max = 3", "stemmer = 'en'", "stemmer = 'fr', stopwords = 'fr'"];
        for i in 0..50 {
            Spi::run(&format!("CREATE TABLE a{i} (body text); CREATE INDEX a{i}_idx ON a{i} USING bitbm25 (body) WITH ({}, {BIG}, pending_analyzed = true); INSERT INTO a{i} VALUES ('w{i} apple')", analyzers[i % analyzers.len()])).unwrap();
            let (got, bound) = analyzer_bound();
            assert!(got <= bound, "index {i}: {got} > {bound}");
        }
        Spi::run(&format!("CREATE TABLE jg (body text, doc jsonb); CREATE INDEX jg_idx ON jg USING bitbm25 (body, doc) WITH ({BIG}, pending_analyzed = true)")).unwrap();
        for g in 0..50 {
            Spi::run(&format!("INSERT INTO jg VALUES ('w{g}', '{{\"k{g}\": \"v\"}}')")).unwrap();
            let (got, bound) = analyzer_bound();
            assert!(got <= bound, "generation {g}: {got} > {bound}");
        }
        Spi::run("INSERT INTO jg VALUES (repeat('alpha beta ', 1900000), NULL)").unwrap();
        Spi::run("INSERT INTO jg VALUES ('after', NULL)").unwrap();
        let (got, bound) = analyzer_bound();
        assert!(got <= bound, "after a 20 MB document: {got} > {bound}");
    }

    /// The first three raw bodies `raw_records_unchanged_when_off` stores, checked by hand against
    /// W0's `OwnedRow::encode` (3896a05, row.rs:383): a varint count of texts, each (field, many,
    /// item count, items as length and bytes); a count of non-NULL values, each (column,
    /// `value_out`'s tag and bytes); a count of impure columns, each a varint.
    const RAW_PINNED: [&str; 3] = [
        // texts 2: (0, one, ["w1 w2"]), (1, one, ["1"]); values 4: 0 Int 3, 1 Keyword "1", 2 Int 1,
        // 3 Float 1.0; impure 0
        "0200000105773120773201000101310400010300000000000000010b0131020101000000000000000302000000000000f03f00",
        // texts 1: (1, one, ["x"]); values 1: 1 Keyword "x"; impure 2: columns 2 and 3
        "01010001017801010b0178020203",
        // texts 1: (0, one, [""]); values 1: 0 Int 5; impure 0
        "0100000100010001050000000000000000",
    ];

    #[pg_test]
    fn raw_records_unchanged_when_off() {
        Spi::run(&format!(
            "CREATE TABLE u (id int, body text, n int, doc jsonb);
             CREATE INDEX u_raw ON u USING bitbm25 (body, n, doc) WITH ({BIG}, pending_analyzed = false);
             CREATE INDEX u_an ON u USING bitbm25 (body, n, doc) WITH ({BIG}, pending_analyzed = true);
             INSERT INTO u VALUES (1, 'w1 w2', 3, '{{\"a\": 1}}'), (2, NULL, NULL, '{{\"a\": \"x\"}}'), (3, '', 5, NULL)"
        ))
        .unwrap();
        Spi::run(&format!("INSERT INTO u VALUES (4, '{}', 9, NULL)", entropy_text(9, 300_000))).unwrap();
        let rel = open_named("u_raw");
        let stored = bodies("u_raw");
        let rows = crate::pending::pending_rows(&rel);
        assert_eq!(rows.len(), 4);
        for (row, body) in rows.iter().zip(&stored) {
            let mut w0 = Vec::new();
            row.raw().expect("raw").encode(&mut w0);
            assert_eq!(&w0, body, "W0's encoding of the row");
        }
        assert_eq!(kinds("u_raw").last().unwrap(), "raw+overflow");
        assert_ne!(bodies("u_an"), stored, "positive control: analyzed bodies differ");
        let got: Vec<String> = stored[..3].iter().map(|b| hex(b)).collect();
        assert_eq!(got, RAW_PINNED, "the raw bodies W0 writes");
    }
}
