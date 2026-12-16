//! Tests of the write path's pending records (write-path plan Task 2): pre-analyzed records beside
//! raw ones, the strict decoding both kinds share, the encoded-record limit, and checked block
//! access (every chain link, the pending list's endpoints and the allocation runs).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;
    use crate::test_helpers::{cleanup, entropy_text, flush_all, twin_bits, twin_tables};
    use crate::testing::{manifest_of, meta_of, open_named};

    const BIG: &str = "max_mutable_segment_size = 67108864";

    fn kinds(index: &str) -> Vec<String> {
        Spi::get_one::<Vec<String>>(&format!("SELECT bitbm25.test_pending_kinds('{index}'::regclass)")).unwrap().unwrap_or_default()
    }

    fn bodies(index: &str) -> Vec<Vec<u8>> {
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
    fn corrupted(sql: &str) -> Vec<String> {
        let f = fields(sql);
        assert!(f[3].ends_with("See bitbm25 error index-corrupted."), "{sql}: {f:?}");
        f
    }

    fn search(index: &str) -> String {
        format!("SELECT bitbm25.test_search_bits('{index}'::regclass, 'w1 OR w2 OR a', 10)")
    }

    fn verify(index: &str) -> String {
        format!("SELECT bitbm25.verify('{index}'::regclass)")
    }

    fn accounting(index: &str) -> (i64, i64, i64, i64, i64) {
        Spi::connect(|c| {
            let r = c.select(&format!("SELECT * FROM bitbm25.test_page_accounting('{index}'::regclass)"), None, &[]).unwrap().first();
            (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap(), r.get(3).unwrap().unwrap(), r.get(4).unwrap().unwrap(), r.get(5).unwrap().unwrap())
        })
    }

    fn size(index: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT pg_relation_size('{index}')")).unwrap().unwrap()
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

    const NGRAM_FLAT: [&str; 4] = ["w", "q OR z", "o AND NOT x", "1 OR 2 OR 3"];
    const QUERIES: [&str; 8] = ["w1", "w2 w3", "running OR dogs", "w5 AND NOT w6", "quick brown", "w10 OR w20 OR w30", "searching", "[w7, w8] AND NOT w9"];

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

    fn segment_sha(index: &str, n: usize) -> String {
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
        assert!(touched.len() >= 2, "{touched:?}");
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

    // ---- block access ----

    /// t(id, body) with a segment of several pages and a few pending rows.
    fn chained() {
        Spi::run(&format!(
            "CREATE TABLE c (id int, body text);
             INSERT INTO c SELECT g, 'w' || g % 300 || ' w' || g * 7 % 1000 || ' u' || g FROM generate_series(1, 5000) g;
             CREATE INDEX c_idx ON c USING bitbm25 (body) WITH ({BIG}, pending_analyzed = false);
             INSERT INTO c VALUES (-1, 'w1 pending one'), (-2, 'w2 pending two')"
        ))
        .unwrap();
    }

    fn read_chain(index: &str, r: &crate::page::chain::ChainRef, bytes: u64, pages: u32) -> (String, i64, i64, i64) {
        Spi::connect(|c| {
            let row = c.select(&format!("SELECT * FROM bitbm25.test_read_chain('{index}'::regclass, {}, {}, {bytes}, {pages})", r.first, r.chain_id), None, &[]).unwrap().first();
            (row.get(1).unwrap().unwrap(), row.get(2).unwrap().unwrap(), row.get(3).unwrap().unwrap(), row.get(4).unwrap().unwrap())
        })
    }

    fn corrupt_link(index: &str, chain_id: u64, ordinal: u32, next: u32) {
        Spi::run(&format!("SELECT bitbm25.test_corrupt_chain_link('{index}'::regclass, {chain_id}, {ordinal}, {next})")).unwrap();
    }

    fn set_endpoint(index: &str, which: &str, block: i64) {
        Spi::run(&format!("SELECT bitbm25.test_set_meta_endpoint('{index}'::regclass, '{which}', {block})")).unwrap();
    }

    #[pg_test]
    fn walk_refusals() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        chained();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let seg = manifest_of("c_idx").segments[0].chain;
        assert!(seg.pages >= 3, "{seg:?}");
        let pages = chain_pages(&rel, &seg, Kind::Segment, meta.blocks);
        let expect = |label: &str, (result, _, before, after): (String, i64, i64, i64), want: &str| {
            assert!(result.starts_with(want), "{label}: {result}");
            assert_eq!(before, after, "{label}: the relation didn't grow");
        };
        let whole = |label: &str, want: &str| expect(label, read_chain("c_idx", &seg, seg.bytes, seg.pages), want);
        whole("intact", "ok");
        for (label, next, want) in [("block 0", 0, "Link"), ("early terminator", pg_sys::InvalidBlockNumber, "Link"), ("past the bound", meta.blocks + 5, "Link"), ("another chain's page", meta.pending.tail.block, "Link")] {
            corrupt_link("c_idx", seg.chain_id, 0, next);
            whole(label, want);
            corrupt_link("c_idx", seg.chain_id, 0, pages[1]);
        }
        corrupt_link("c_idx", seg.chain_id, seg.pages - 1, pages[0]);
        whole("late terminator", "Link");
        corrupt_link("c_idx", seg.chain_id, seg.pages - 1, pg_sys::InvalidBlockNumber);
        whole("restored", "ok");
        expect("pages past the bound", read_chain("c_idx", &seg, seg.bytes, meta.blocks + 1), "Shape");
        let m = meta.manifest;
        expect("manifest with pages 0 and bytes", read_chain("c_idx", &m, 100, 0), "Shape");
        let bad = crate::page::meta::Meta { manifest: crate::page::chain::ChainRef { pages: 0, bytes: 100, ..m }, ..meta.clone() };
        let e = crate::diag::catching(|| crate::page::manifest::read_manifest(&rel, &bad)).unwrap_err();
        assert!(e.contains("corrupt"), "{e}");
        let (result, peak, ..) = read_chain("c_idx", &seg, 1 << 30, 3);
        assert!(result.starts_with("Shape") && peak < 2 << 20, "{result} {peak}");
        expect("more bytes declared", read_chain("c_idx", &seg, seg.bytes + 1, seg.pages), "Length");
        expect("fewer bytes declared", read_chain("c_idx", &seg, seg.bytes - 1, seg.pages), "Length");
    }

    #[pg_test]
    fn walk_refuses_bad_pending_endpoints() {
        // first block: 0, InvalidBlockNumber, a segment page
        for (k, head) in [(0, 0i64), (1, pg_sys::InvalidBlockNumber as i64), (2, -1)] {
            chained();
            let seg = manifest_of("c_idx").segments[0].chain;
            set_endpoint("c_idx", "pending_head", if head == -1 { seg.first as i64 } else { head });
            crate::view::forget(&open_named("c_idx"));
            let was = size("c_idx");
            corrupted("SELECT count(*) FROM c WHERE body ==> 'pending'");
            Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 20000)").unwrap();
            corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
            assert_eq!(size("c_idx"), was, "case {k}: the relation didn't grow");
            Spi::run("DROP TABLE c").unwrap();
        }
        // tail: a segment page
        chained();
        let seg = manifest_of("c_idx").segments[0].chain;
        let sha = segment_sha("c_idx", 0);
        set_endpoint("c_idx", "pending_tail", seg.first as i64);
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
        assert_eq!(segment_sha("c_idx", 0), sha, "the segment's bytes are unchanged");
        Spi::run("DROP TABLE c").unwrap();
        // tail offset moved back onto the second record of the tail page
        chained();
        let before = bodies("c_idx");
        let was = meta_of("c_idx").pending.tail.offset as i64;
        let first = crate::pending::heads(&open_named("c_idx"))[0].stored as i64;
        set_endpoint("c_idx", "pending_tail_offset", meta_of("c_idx").pending.head.offset as i64 + first);
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
        set_endpoint("c_idx", "pending_tail_offset", was);
        assert_eq!(bodies("c_idx"), before);
        Spi::run("INSERT INTO c VALUES (-4, 'w4 small')").unwrap();
    }

    #[pg_test]
    fn walk_refuses_interior_block() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::{write_stamp_for_test, Kind, Stamp};
        chained();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let seg = manifest_of("c_idx").segments[0].chain;
        let pages = chain_pages(&rel, &seg, Kind::Segment, meta.blocks);
        write_stamp_for_test(&rel, pages[1], Stamp::new(Kind::Pending, 0, 1, pages[2]));
        crate::view::forget(&rel);
        let dir = Spi::get_one::<String>("SELECT current_setting('data_directory') || '/' || bitbm25.test_cache_dir('c_idx'::regclass)").unwrap().unwrap();
        for f in std::fs::read_dir(&dir).unwrap() {
            std::fs::remove_file(f.unwrap().path()).unwrap();
        }
        corrupted("SELECT count(*) FROM c WHERE body ==> 'w1'");
    }

    /// Publishes a manifest like the current one but for `free` and `retired` (no checks: the
    /// corruption the tests need), and points the metapage at it.
    fn force_manifest(index: &str, edit: impl FnOnce(&mut crate::page::manifest::Manifest)) {
        use std::io::Write;
        let rel = open_named(index);
        let meta = meta_of(index);
        let mut m = manifest_of(index);
        edit(&mut m);
        let bytes = crate::page::manifest::encode(&m);
        let id = crate::page::meta::new_chain_id(&rel);
        let mut w = crate::page::chain::ChainWriter::new(&rel, crate::page::stamp::Kind::Manifest, id, crate::page::chain::WriteMode::Shared);
        w.write_all(&bytes).unwrap();
        let (chain, _, _) = w.finish().unwrap();
        let _ = meta;
        // SAFETY: a plain read of this transaction's id.
        let me = unsafe { pg_sys::GetCurrentTransactionIdIfAny() };
        crate::page::meta::update_meta(&rel, |m| {
            m.manifest = chain;
            m.in_flight.retain(|c| c.owner != me && c.owner != crate::page::alloc::PENDING_OWNER);
        });
    }

    #[pg_test]
    fn walk_refuses_bad_runs() {
        use crate::page::alloc::Runs;
        chained();
        fill_tail();
        let tail = meta_of("c_idx").pending.tail.block;
        force_manifest("c_idx", |m| m.free = m.free.union(&Runs::from_pages([tail])));
        let f = corrupted(&format!("INSERT INTO c VALUES (-3, '{}')", "y".repeat(7800)));
        assert!(!f[2].is_empty(), "{f:?}");
        Spi::run("DROP TABLE c").unwrap();
        chained();
        fill_tail();
        Spi::run("SELECT bitbm25.test_retire_chain('c_idx'::regclass)").unwrap();
        force_manifest("c_idx", |m| {
            let r = m.retired[0].pages.clone();
            m.free = m.free.union(&r.first(1));
        });
        corrupted(&format!("INSERT INTO c VALUES (-3, '{}')", "y".repeat(7800)));
    }

    /// Fills `c`'s pending tail page, so the next 7,800-byte row needs a page (from the manifest's
    /// free runs).
    fn fill_tail() {
        Spi::run(&format!("INSERT INTO c VALUES (-9, '{}')", "y".repeat(7800))).unwrap();
    }

    /// A manifest of at least `pages` pages: a free list in pieces (every other page of new ones,
    /// freed as dead writers' claims).
    fn fragment(index: &str, pages: u32) {
        use crate::page::manifest::{structure_lock, swap, Delta};
        let idx = open_named(index);
        let lock = structure_lock(&idx, true);
        let dead = pg_sys::TransactionId::from(3u32);
        while meta_of(index).manifest.pages < pages {
            crate::page::meta::update_meta(&idx, |m| {
                let p: Vec<u32> = crate::page::alloc::extend(&idx, m, 800).into_iter().step_by(2).collect();
                m.in_flight.push(crate::page::alloc::Claim { owner: dead, pages: crate::page::alloc::Runs::from_pages(p), unused: Default::default() })
            });
            swap(&idx, Delta::ReclaimInFlight);
        }
        drop(lock);
    }

    #[pg_test]
    fn malformed_chain_keeps_size() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        chained();
        // page 1 links to page 2: each corrupt link below is followed
        fragment("c_idx", 3);
        fill_tail();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let pages = chain_pages(&rel, &meta.manifest, Kind::Manifest, meta.blocks);
        let restore = pages[2];
        for (n, next) in [0, pg_sys::InvalidBlockNumber, meta.pending.tail.block].into_iter().enumerate() {
            corrupt_link("c_idx", meta.manifest.chain_id, 1, next);
            let was = size("c_idx");
            let started = std::time::Instant::now();
            let f = fields(&format!("INSERT INTO c VALUES ({}, '{}')", -10 - n as i32, "y".repeat(7800)));
            assert!(f[3].ends_with("See bitbm25 error index-corrupted."), "link to {next}: {f:?}");
            assert!(started.elapsed() < std::time::Duration::from_secs(1), "link to {next}: {:?}", started.elapsed());
            assert_eq!(size("c_idx"), was, "link to {next}");
        }
        corrupt_link("c_idx", meta.manifest.chain_id, 1, restore);
        Spi::run(&format!("INSERT INTO c VALUES (-20, '{}')", "y".repeat(7800))).unwrap();
    }

    #[pg_test]
    fn claim_through_large_manifest() {
        chained();
        fragment("c_idx", 3);
        assert!(meta_of("c_idx").manifest.pages >= 3);
        let before = manifest_of("c_idx").segments.len();
        flush_all("c_idx");
        assert_eq!(manifest_of("c_idx").segments.len(), before + 1);
        Spi::run(&verify("c_idx")).unwrap();
    }

    #[pg_test]
    fn scan_allocation_bounded() {
        chained();
        Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 1099511627776)").unwrap();
        crate::view::forget(&open_named("c_idx"));
        crate::pending::SCAN_PEAK.store(0, std::sync::atomic::Ordering::Relaxed);
        let ok = crate::diag::catching(|| Spi::get_one::<i64>("SELECT count(*) FROM c WHERE body ==> 'pending'").unwrap().unwrap());
        match ok {
            Ok(n) => assert_eq!(n, 2),
            Err(e) => assert!(e.contains("corrupt"), "{e}"),
        }
        let peak = crate::pending::SCAN_PEAK.load(std::sync::atomic::Ordering::Relaxed);
        assert!(peak < 2 << 20, "the scan's peak allocation: {peak}");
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
    }
}
