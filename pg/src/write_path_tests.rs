//! Tests of the write path's pending records (write-path plan Task 2): pre-analyzed records beside
//! raw ones, the strict decoding both kinds share and the encoded-record limit; and (Task 3) the
//! exactness reference, ordered positions with the fast path and the revisit window, and the
//! measure feature's observers. Checked block access is block_access_tests.rs.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;
    use crate::test_helpers::{bulk_delete, cleanup, entropy_text, exclusion_swap, field, flush_all, log_lines, lsn, pd_batch, pd_table, reference_check, reference_ok, row_ids, rows, twin_bits, twin_tables};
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
        // row 3 is within its bound (911), so it is not analyzed; row 4's (1,598) passes the
        // limit, so it is analyzed in full, and that analysis is its record (b)
        assert_eq!(kinds("p_idx"), ["raw", "raw", "analyzed"]);
        flush_all("p_idx");
        assert_eq!(meta_of("p_idx").pending.rows, 0);
        set_limit(0);
    }

    /// Analyze once (b): an insert under `pending_analyzed = false` whose row passes C16's
    /// preflight bound analyzes the row in full, and writes that analysis as its record, so no
    /// flush or query analyzes the row again. Exact: the record is the one `pending_analyzed =
    /// true` writes, queries answer alike, and the segments flushed from both lists are the same
    /// bytes. A row within its bound stays raw.
    #[pg_test]
    fn checked_rows_stored_analyzed() {
        Spi::run(&format!(
            "CREATE TABLE c (id int, a text, b text[], n int);
             CREATE INDEX c_off ON c USING bitbm25 (a, b, n) WITH (tokenizer = 'whitespace', position_gaps = 'preserve', positions = true, {BIG}, pending_analyzed = false);
             CREATE INDEX c_on ON c USING bitbm25 (a, b, n) WITH (tokenizer = 'whitespace', position_gaps = 'preserve', positions = true, {BIG}, pending_analyzed = true)"
        ))
        .unwrap();
        set_limit(1000);
        let words = |n: usize, w: &str| vec![w; n].join(" ");
        // within its bound (296 + 1): raw
        Spi::run(&format!("INSERT INTO c VALUES (1, '{}', ARRAY['z'], 1)", words(99, "w1"))).unwrap();
        // past their bounds (2,399; two elements 1,199 + 1 + 99), within the limits (800 and 401
        // terms, last positions 799 and 499): analyzed
        Spi::run(&format!("INSERT INTO c VALUES (2, '{} {}', NULL, 2)", words(400, "w2"), words(400, "w1"))).unwrap();
        Spi::run(&format!("INSERT INTO c VALUES (3, NULL, ARRAY['{}', 'z'], NULL)", words(400, "w3"))).unwrap();
        assert_eq!(kinds("c_off"), ["raw", "analyzed", "analyzed"]);
        assert_eq!(kinds("c_on"), ["analyzed", "analyzed", "analyzed"]);
        let (off, on) = (bodies("c_off"), bodies("c_on"));
        assert_eq!(off[1..], on[1..], "the records pending_analyzed = true writes");
        let queries = ["w1", "w2 OR z", "\"w2 w1\"", "w3 AND z", "w1 AND NOT w2"];
        assert_eq!(twin_bits("c_off", "c_on", &queries), "ok");
        flush_all("c_off");
        flush_all("c_on");
        assert_eq!(twin_bits("c_off", "c_on", &queries), "ok", "flushed");
        assert_eq!(segment_sha("c_off", 0), segment_sha("c_on", 0), "the segments flushed");
        set_limit(0);
    }

    /// Analyze once (b) never refuses what the raw path stores: a checked row whose analyzed record
    /// would pass the body limit, while its text is within it, stays raw (and with the limit unset
    /// the same row is stored analyzed).
    #[pg_test]
    fn checked_row_raw_when_analyzed_too_large() {
        Spi::run(&format!("CREATE TABLE d (id int, body text); CREATE INDEX d_idx ON d USING bitbm25 (body) WITH (tokenizer = 'whitespace', positions = true, {BIG}, pending_analyzed = false)")).unwrap();
        // 100 distinct words of two letters: 299 bytes of text, about 5 bytes a term analyzed
        let text = (0..100).map(|i| format!("{}{}", (b'a' + i / 10) as char, (b'a' + i % 10) as char)).collect::<Vec<_>>().join(" ");
        set_limit(250);
        Spi::run("SET bitbm25.test_body_limit = 400").unwrap();
        Spi::run(&format!("INSERT INTO d VALUES (1, '{text}')")).unwrap();
        Spi::run("SET bitbm25.test_body_limit = 0").unwrap();
        Spi::run(&format!("INSERT INTO d VALUES (2, '{text}')")).unwrap();
        assert_eq!(kinds("d_idx"), ["raw", "analyzed"]);
        let b = bodies("d_idx");
        assert!(b[0].len() <= 400 && b[1].len() > 400, "the premise: raw {}, analyzed {} bytes", b[0].len(), b[1].len());
        flush_all("d_idx");
        assert_eq!(meta_of("d_idx").pending.rows, 0);
        set_limit(0);
    }

    /// The buffer of a raw record is made at the record's size, CRC included, where the row's covered
    /// values are large and its text is small, as where its text is large.
    #[pg_test]
    fn raw_records_take_their_size() {
        use bitbm25::Value;
        Spi::run(&format!("CREATE TABLE rs (id int, body text); CREATE INDEX rs_idx ON rs USING bitbm25 (body) WITH ({BIG})")).unwrap();
        let text = |many: bool, items: Vec<String>| Some(crate::row::TextOwned { many, items });
        let key = |n: usize| Value::Keyword(vec![b'k'; n].into());
        let row = |t, values| crate::row::OwnedRow { texts: vec![t], values, impure: Vec::new(), new_paths: Vec::new() };
        let rows = [
            row(text(false, vec!["few words".into()]), vec![Value::Multi((0..5).map(|_| key(100_000)).collect::<Vec<_>>().into())]),
            row(text(false, vec!["few words".into()]), vec![Value::Multi((0..60_000).map(Value::Int).collect::<Vec<_>>().into())]),
            row(text(true, (0..5).map(|_| "t".repeat(100_000)).collect()), vec![Value::Null]),
            row(text(true, vec![String::new(); 400_000]), vec![]),
        ];
        for (i, r) in rows.iter().enumerate() {
            let buf = crate::pending::raw_record(&open_named("rs_idx"), r);
            assert_eq!(buf.len(), crate::pending::RECORD_HEAD + r.encoded_len(), "row {i}: its record");
            assert_eq!(buf.capacity(), buf.len() + 4, "row {i}: the buffer's size");
        }
    }

    /// A raw row of more text than a backend's record buffer keeps between inserts is refused by its
    /// length, like any other, and stored whole when it fits.
    #[pg_test]
    fn long_raw_rows() {
        Spi::run(&format!("CREATE TABLE lr (id int, body text); CREATE INDEX lr_idx ON lr USING bitbm25 (body) WITH (tokenizer = 'whitespace', {BIG}, pending_analyzed = false)")).unwrap();
        let insert = "INSERT INTO lr SELECT 1, 'needle ' || repeat('w1 w2 ', 50000)"; // 300,007 bytes of text
        Spi::run("SET bitbm25.test_body_limit = 300000").unwrap();
        let f = crate::diag_tests::tests::fields(insert);
        assert!(f.iter().any(|f| f == "Its record body takes 300016 bytes of the 300000 it may hold."), "{f:?}");
        assert_eq!(meta_of("lr_idx").pending.rows, 0);
        Spi::run("SET bitbm25.test_body_limit = 300016").unwrap();
        Spi::run(insert).unwrap();
        assert_eq!(kinds("lr_idx"), ["raw+overflow"]);
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM lr WHERE body ==> 'needle AND w2'").unwrap(), Some(1));
        Spi::run(&verify("lr_idx")).unwrap();
    }

    /// Each field of a row C16's bound doesn't cover is tokenized once, whatever comes of the row:
    /// stored analyzed, stored raw (its analyzed record past the body limit), or refused for a
    /// field's positions or the row's span total. Each refusal's fields are pinned, under
    /// `pending_analyzed` off and on.
    #[pg_test]
    fn checked_rows_tokenized_once() {
        Spi::run(&format!(
            "CREATE TABLE koff (id int, a text, b text);
             CREATE INDEX koff_idx ON koff USING bitbm25 (a, b) WITH (tokenizer = 'whitespace', positions = true, {BIG}, pending_analyzed = false);
             CREATE TABLE kon (LIKE koff);
             CREATE INDEX kon_idx ON kon USING bitbm25 (a, b) WITH (tokenizer = 'whitespace', positions = true, {BIG}, pending_analyzed = true)"
        ))
        .unwrap();
        set_limit(1000);
        let words = |n: usize| vec!["x"; n].join(" ");
        // 100 distinct words of two letters: 299 bytes of text, about 5 bytes a term analyzed
        let distinct = (0..100).map(|i| format!("{}{}", (b'a' + i / 10) as char, (b'a' + i % 10) as char)).collect::<Vec<_>>().join(" ");
        let insert = |t: &str, a: &str, b: Option<&str>| format!("INSERT INTO {t} VALUES (1, '{a}', {})", b.map_or("NULL".into(), |b| format!("'{b}'")));
        let tokenized = bitbm25::oracle::take_fields_tokenized;
        let positions = "Shorten or split the row; a row an earlier version indexed past the limit needs deleting or shortening, then REINDEX INDEX on the index.  See bitbm25 error row-positions-over-limit.";
        let too_large = "Shorten or split the row's text and covered values.  See bitbm25 error pending-record-too-large.";
        let invalid = "The row passes a limit of its analyzed record: shorten it, or use an analyzer that emits fewer terms. A stored record refused this way is corrupt: run REINDEX INDEX on the index.  See bitbm25 error analyzed-row-invalid.";
        let (w1001, w600) = (words(1001), words(600));
        // (table, row, body limit, its fields as before, the fields tokenized)
        let refused: [(&str, String, i32, [&str; 4], u64); 6] = [
            ("koff", insert("koff", &w1001, None), 0, ["54000", "bitbm25 index koff_idx: the row at (0,1) passes the position limits", "a field's positions reach at most 999 (row-positions-over-limit)", positions], 1),
            ("koff", insert("koff", &w600, Some(&w600)), 0, ["54000", "bitbm25 index koff_idx: the row at (0,2) passes the position limits", "a row holds at most 1000 terms (row-positions-over-limit)", positions], 2),
            ("koff", insert("koff", &distinct, None), 100, ["54000", "bitbm25 index koff_idx: the row at (0,3) takes more than one pending record holds", "Its record body takes 307 bytes of the 100 it may hold.", too_large], 0),
            ("kon", insert("kon", &w1001, None), 0, ["54000", "a field's positions reach at most 999", "", positions], 1),
            ("kon", insert("kon", &w600, Some(&w600)), 0, ["54000", "a row holds at most 1000 terms", "", invalid], 2),
            ("kon", insert("kon", &distinct, None), 400, ["54000", "bitbm25 index kon_idx: the row at (0,3) takes more than one pending record holds", "Its analyzed terms and covered values take more than the 400 bytes a record body holds.", too_large], 1),
        ];
        // every case's mismatches at once: (case, its fields, fields tokenized)
        let mut wrong = Vec::new();
        for (i, (table, sql, limit, want, fields_tokenized)) in refused.into_iter().enumerate() {
            Spi::run(&format!("SET bitbm25.test_body_limit = {limit}")).unwrap();
            tokenized();
            let f = fields(&sql);
            let n = tokenized();
            if f[..4] != want || n != fields_tokenized {
                wrong.push(format!("case {i} ({table}, limit {limit}): {:?}, {n} fields tokenized (want {fields_tokenized})", &f[..4]));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        // stored: raw (its analyzed record past the body limit; past its bound of 299 under a limit
        // of 250) and analyzed
        set_limit(250);
        Spi::run("SET bitbm25.test_body_limit = 400").unwrap();
        tokenized();
        Spi::run(&insert("koff", &distinct, None)).unwrap();
        assert_eq!(tokenized(), 1, "stored raw: tokenized once");
        Spi::run("SET bitbm25.test_body_limit = 0").unwrap();
        set_limit(1000);
        Spi::run(&insert("koff", &words(400), Some(&words(400)))).unwrap();
        Spi::run(&insert("kon", &words(400), Some(&words(400)))).unwrap();
        assert_eq!(tokenized(), 4, "stored analyzed: each field tokenized once");
        assert_eq!(kinds("koff_idx"), ["raw", "analyzed"]);
        assert_eq!(kinds("kon_idx"), ["analyzed"]);
        set_limit(0);
    }

    /// The record buffer's length-varint slot at its width edges: under body limits whose varint
    /// takes 1, 2 and 3 bytes (the slot's width), sections either side of 128 and 16,384 bytes and
    /// either side of the longest each limit holds, each record that fits read back as
    /// `decode_rows` reads one (the section's length varint, the section, the values half, nothing
    /// after), and every section that doesn't fit refused.
    #[pg_test]
    fn analyzed_record_slot_edges() {
        use bitbm25::{BoundedBuf, Value};
        let row = crate::row::OwnedRow { texts: Vec::new(), values: vec![Value::Int(7), Value::Null, Value::Bool(true)], impure: Vec::new(), new_paths: Vec::new() };
        let mut values = BoundedBuf::new(usize::MAX);
        row.encode_values(&mut values).unwrap();
        let values = values.into_inner();
        let varint_len = |n: usize| (1..).find(|&k| n < 1 << (7 * k)).unwrap();
        // (slot, the varint's width) of each record read back
        let mut read = std::collections::BTreeSet::new();
        for (limit, slot) in [(127, 1), (128, 2), (16_383, 2), (16_384, 3), (2_097_151, 3)] {
            let fits = |len: usize| varint_len(len) + len + values.len() <= limit;
            let longest = (0..limit).rev().find(|&len| fits(len)).unwrap();
            for len in [1, 127, 128, 16_383, 16_384, longest, longest + 1] {
                let section: Vec<u8> = (0..len).map(|i| (i * 31 + len) as u8).collect();
                let framed = crate::pending::frame_analyzed(&section, &row, limit);
                if !fits(len) {
                    assert!(framed.is_err(), "limit {limit}, a section of {len} bytes past the longest it holds, {longest}");
                    continue;
                }
                let (buf, at, got) = framed.unwrap_or_else(|e| panic!("limit {limit}, a section of {len} bytes: {e}"));
                let what = format!("limit {limit} (slot {slot}), a section of {len} bytes");
                assert_eq!((got, at), (slot, slot - varint_len(len)), "{what}: the slot, and the record's start in the buffer");
                let mut body = &buf[at + crate::pending::RECORD_HEAD..];
                assert!(body.len() <= limit, "{what}: a body of {} bytes", body.len());
                assert_eq!(crate::row::read_varint(&mut body), Some(len as u64), "{what}: the length varint");
                let (s, rest) = body.split_at_checked(len).unwrap_or_else(|| panic!("{what}: the section cut short"));
                assert!(s == section, "{what}: the section's bytes");
                assert_eq!(rest, values, "{what}: the values half, nothing after");
                read.insert((slot, varint_len(len)));
            }
        }
        // each width the slot takes, and each width of varint within it
        assert_eq!(read.into_iter().collect::<Vec<_>>(), [(1, 1), (2, 1), (2, 2), (3, 1), (3, 2), (3, 3)]);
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

    /// `test_twin_rows`: the same rows without `scores` (k1 doesn't change the matches), a score
    /// difference with them, statistics judged first (a table with one more row), and a row
    /// difference in either mode.
    #[pg_test]
    fn twin_rows_judges_rows_stats_and_scores() {
        Spi::run(
            "CREATE TABLE r (id int, body text); INSERT INTO r SELECT g, 'w' || g % 10 || repeat(' w' || g % 3, g % 5) FROM generate_series(1, 100) g;
             CREATE INDEX r_a ON r USING bitbm25 (body) WITH (k1 = 1.2); CREATE INDEX r_b ON r USING bitbm25 (body) WITH (k1 = 100, b = 0.1);
             CREATE TABLE r2 (id int, body text); INSERT INTO r2 SELECT g, 'w' || g % 10 || repeat(' w' || g % 3, g % 5) FROM generate_series(1, 100) g;
             INSERT INTO r2 VALUES (101, 'w1 extra');
             CREATE INDEX r2_a ON r2 USING bitbm25 (body) WITH (k1 = 1.2)",
        )
        .unwrap();
        let twin = |a: &str, b: &str, scores: bool| Spi::get_one::<String>(&format!("SELECT bitbm25.test_twin_rows('{a}'::regclass, '{b}'::regclass, ARRAY['w1 OR w2', 'w7']::text[], {scores})")).unwrap().unwrap();
        assert_eq!(twin("r_a", "r_a", true), "ok");
        assert_eq!(twin("r_a", "r_b", false), "ok", "k1 and b change scores, and the order of the hits, not the rows");
        let scored = twin("r_a", "r_b", true);
        assert!(scored.contains("differs") && !scored.starts_with("stats-differ"), "{scored}");
        assert!(twin("r_a", "r2_a", true).starts_with("stats-differ"), "{}", twin("r_a", "r2_a", true));
        let rows = twin("r_a", "r2_a", false);
        assert!(rows != "ok" && !rows.starts_with("stats-differ"), "a row the other lacks: {rows}");
    }

    /// Codex M5: a statistics difference on one query does not hide a score difference on a later
    /// one. Twin tables whose last row differs in one word ('alpha', 'bravo': same row count and
    /// summed lengths) give the same rows, and the same scores on 'w7', but the statistics of 'w1 OR
    /// alpha' differ. With k1 and b changed on one side, 'w7''s scores differ too, and that is the
    /// answer (RED: the first query's stats-differ was returned before 'w7' was scored).
    #[pg_test]
    fn twin_rows_scores_past_stats_difference() {
        Spi::run(
            "CREATE TABLE s1 (id int, body text); INSERT INTO s1 SELECT g, 'w' || g % 10 || repeat(' w' || g % 3, g % 5) FROM generate_series(1, 100) g;
             INSERT INTO s1 VALUES (101, 'w1 alpha');
             CREATE TABLE s2 (id int, body text); INSERT INTO s2 SELECT g, 'w' || g % 10 || repeat(' w' || g % 3, g % 5) FROM generate_series(1, 100) g;
             INSERT INTO s2 VALUES (101, 'w1 bravo');
             CREATE INDEX s1_a ON s1 USING bitbm25 (body) WITH (k1 = 1.2); CREATE INDEX s2_a ON s2 USING bitbm25 (body) WITH (k1 = 1.2);
             CREATE INDEX s2_k ON s2 USING bitbm25 (body) WITH (k1 = 100, b = 0.1)",
        )
        .unwrap();
        let twin = |a: &str, b: &str, scores: bool| Spi::get_one::<String>(&format!("SELECT bitbm25.test_twin_rows('{a}'::regclass, '{b}'::regclass, ARRAY['w1 OR alpha', 'w7']::text[], {scores})")).unwrap().unwrap();
        // positive controls: the rows agree, and only the first query's statistics differ
        assert_eq!(twin("s1_a", "s2_a", false), "ok", "the same rows for both queries");
        let alike = twin("s1_a", "s2_a", true);
        assert!(alike.starts_with("stats-differ: w1 OR alpha: "), "{alike}");
        // negative control: the second query's scores differ, and they are reported
        let scored = twin("s1_a", "s2_k", true);
        assert!(!scored.starts_with("stats-differ") && scored.starts_with("w7: ") && scored.contains("differs"), "{scored}");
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

    // ---- Task 3: the exactness reference, ordered positions, the fast path ----

    /// Pending builds so far: (whole lists, parts built from ranges).
    fn builds() -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (crate::view::PENDING_BUILDS.load(Relaxed), crate::view::PENDING_PART_BUILDS.load(Relaxed))
    }

    fn built_since(before: (u64, u64)) -> (u64, u64) {
        let now = builds();
        (now.0 - before.0, now.1 - before.1)
    }

    fn expired() -> u64 {
        crate::view::PENDING_EXPIRED.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Query `k` of pd through its scan, as any query opens the view.
    fn pd_query(k: usize) {
        rows(&format!("SELECT id, bitbm25.score(ctid) FROM pd WHERE body ==> 'w{} OR z{}' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10", k * 3 % 100, k % 7));
    }

    /// `n` more rows of pd from `from`, one INSERT each.
    fn pd_inserts(from: i32, n: i32) {
        for g in from..from + n {
            Spi::run(&format!("INSERT INTO pd VALUES ({g}, 'w{} w{} z{}')", g % 100, g * 3 % 100, g % 7)).unwrap();
        }
    }

    /// Twenty queries over pd's words.
    fn pd_queries() -> Vec<String> {
        (0..20).map(|k| format!("w{} OR z{}", k * 5, k % 7)).collect()
    }

    fn refs(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    /// The smallest generation advance R16's window expires at for `index`'s blocks now:
    /// (n + 1) × blocks ≥ 2^31.
    fn first_expiring_age(index: &str) -> u64 {
        (1u64 << 31).div_ceil(meta_of(index).blocks as u64) - 1
    }

    /// Preservation: a list nothing appends to is built once, whatever the switch; an append is
    /// built again (positive control).
    #[pg_test]
    fn static_list_built_once() {
        pd_table();
        let mut from = 1001;
        for reuse in ["off", "on"] {
            Spi::run(&format!("SET bitbm25.enable_pending_reuse = {reuse}")).unwrap();
            pd_inserts(from, 300);
            from += 300;
            let before = builds();
            (0..50).for_each(pd_query);
            let (full, delta) = built_since(before);
            assert_eq!(full + delta, 1, "reuse {reuse}: built once");
            pd_inserts(from, 1);
            from += 1;
            let before = builds();
            pd_query(0);
            let (full, delta) = built_since(before);
            assert_eq!(full + delta, 1, "reuse {reuse}: an append is built");
        }
    }

    /// R16's fast path (C3/C4): with the generation unchanged a list is reused at any block count,
    /// here 2^31, where any window has already expired.
    #[pg_test]
    fn static_list_reused_on_huge_index() {
        pd_table();
        Spi::run("SET bitbm25.test_validity_blocks = '2147483648'").unwrap();
        let mut from = 1001;
        for reuse in ["off", "on"] {
            Spi::run(&format!("SET bitbm25.enable_pending_reuse = {reuse}")).unwrap();
            pd_inserts(from, 300);
            from += 300;
            let before = builds();
            (0..50).for_each(pd_query);
            let (full, delta) = built_since(before);
            assert_eq!(full + delta, 1, "reuse {reuse}: built once at 2^31 blocks");
        }
        Spi::run("RESET bitbm25.test_validity_blocks").unwrap();
    }

    /// §4.2: a generation advance inside the window with both endpoints unchanged (an exclusion
    /// swap) reuses the list's build in both modes; an append rebuilds it (positive control), or
    /// with reuse is built alone (R16 orders the positions across the moved generation).
    #[pg_test]
    fn off_mode_reuses_across_moved() {
        pd_table();
        let queries = pd_queries();
        Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
        pd_inserts(1001, 300);
        let before = builds();
        pd_query(0);
        assert_eq!(built_since(before), (1, 0));
        let (g, p) = (meta_of("pd_idx").generation, meta_of("pd_idx").pending);
        exclusion_swap("pd_idx", "pd");
        let after = meta_of("pd_idx");
        assert_eq!((after.generation, after.pending), (g + 1, p), "the generation moved, the endpoints didn't");
        for reuse in ["off", "on", "off", "on"] {
            Spi::run(&format!("SET bitbm25.enable_pending_reuse = {reuse}")).unwrap();
            let before = builds();
            pd_query(1);
            reference_ok("pd_idx", &refs(&queries));
            assert_eq!(built_since(before), (0, 0), "reuse {reuse}: reused across the exclusion swap");
        }
        Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
        pd_inserts(1301, 1);
        let before = builds();
        pd_query(2);
        assert_eq!(built_since(before), (1, 0), "positive control: an append rebuilds");
        // with reuse, an append after a moved generation is a delta: the head is the cache's
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        exclusion_swap("pd_idx", "pd");
        pd_inserts(1302, 1);
        let before = builds();
        pd_query(3);
        reference_ok("pd_idx", &refs(&queries));
        assert_eq!(built_since(before), (0, 1), "reuse on: the append built alone across the moved generation");
        Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
    }

    /// R16's window: a backend idle past it drops its build and builds again, exactly; just
    /// inside it, the build is reused.
    #[pg_test]
    fn idle_reader_rebuilds() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
        pd_batch(1001);
        let queries = pd_queries();
        pd_query(0);
        let n = first_expiring_age("pd_idx");
        let (before, e) = (builds(), expired());
        Spi::run(&format!("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, {n})")).unwrap();
        pd_query(1);
        assert_eq!((built_since(before), expired() - e), ((1, 0), 1), "age {n} expires");
        reference_ok("pd_idx", &refs(&queries));
        let n = first_expiring_age("pd_idx");
        let (before, e) = (builds(), expired());
        Spi::run(&format!("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, {})", n - 1)).unwrap();
        pd_query(2);
        assert_eq!((built_since(before), expired() - e), ((0, 0), 0), "age {} is inside the window", n - 1);
        reference_ok("pd_idx", &refs(&queries));
    }

    /// A rebuild that fails leaves the cache as it was: R16's window still counts from the last
    /// time its head was the list's, so a query past that window drops it (review: dated before
    /// its head was compared, failed rebuilds could carry stale positions past the window).
    #[pg_test]
    fn failed_rebuild_keeps_the_window() {
        for (reuse, one_build) in [("off", (1, 0)), ("on", (0, 1))] {
            pd_table();
            Spi::run(&format!("SET bitbm25.enable_pending_reuse = {reuse}")).unwrap();
            pd_batch(1001);
            pd_query(0);
            let g0 = meta_of("pd_idx").generation;
            flush_all("pd_idx");
            pd_batch(1051);
            let advance = |k: u64| Spi::run(&format!("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, {k})")).unwrap();
            let n = first_expiring_age("pd_idx");
            advance(n - 1 - (meta_of("pd_idx").generation - g0));
            // the head moved: a rebuild, refused (rows of three terms over a limit of one)
            Spi::run("SET bitbm25.test_position_limit = 1").unwrap();
            let f = fields("SELECT id FROM pd WHERE body ==> 'w1 OR z1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
            Spi::run("RESET bitbm25.test_position_limit").unwrap();
            assert_eq!(f[0], "54000", "reuse {reuse}: the rebuild failed: {f:?}");
            advance(1);
            let (before, e) = (builds(), expired());
            pd_query(2);
            assert_eq!((built_since(before), expired() - e), (one_build, 1), "reuse {reuse}: age {n} from the last good date expires");
            reference_ok("pd_idx", &refs(&pd_queries()));
            Spi::run("DROP TABLE pd").unwrap();
        }
    }

    /// Ordinals that wrap past u32::MAX: every batch exact, and with reuse the delta built across
    /// the wrap, whether it falls between the head and the base's tail (the list renumbered to
    /// 2^32 - 3) or between the base's tail and the list's (renumbered so the first batch ends on
    /// 2^32 - 1, as a twin list measures it). W0's unwrapped comparison rebuilt the whole list at
    /// either.
    #[pg_test]
    fn endpoint_cache_across_wrap() {
        let wrap_table = |t: &str| {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, body text);
                 CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace', {BIG});
                 INSERT INTO {t} VALUES (0, 'w0 seed')"
            ))
            .unwrap();
            flush_all(&format!("{t}_idx"));
            let p = meta_of(&format!("{t}_idx")).pending;
            assert!(p.head == p.tail && p.tail.block != 0, "a used, empty list: {p:?}");
        };
        // forty rows of about 250 bytes: more than a page each batch
        let batch = |t: &str, from: i32| {
            Spi::run(&format!("INSERT INTO {t} SELECT g, 'w' || g % 100 || ' w' || g * 3 % 100 || ' z' || g % 7 || ' ' || repeat('pad' || g % 13 || ' ', 40) FROM generate_series({from}, {}) g", from + 39)).unwrap();
        };
        let queries = (0..20).map(|k| format!("w{} OR z{}", k * 5, k % 7)).collect::<Vec<_>>();
        wrap_table("wt");
        let first = meta_of("wt_idx").pending.tail.ordinal;
        batch("wt", 1);
        let step = meta_of("wt_idx").pending.tail.ordinal - first;
        for (t, start) in [("wr", u32::MAX - 2), ("wq", u32::MAX - step)] {
            let index = format!("{t}_idx");
            wrap_table(t);
            Spi::run(&format!("SELECT bitbm25.test_set_pending_ordinal('{index}'::regclass, {start})")).unwrap();
            let p = meta_of(&index).pending;
            assert_eq!((p.head.ordinal, p.tail.ordinal), (start, start));
            Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
            let mut seen = Vec::new();
            let mut tails = Vec::new();
            for b in 0..4 {
                let was = meta_of(&index).pending.tail;
                batch(t, 1 + 40 * b);
                tails.push(meta_of(&index).pending.tail.ordinal);
                assert_ne!(tails[b as usize], was.ordinal, "{t}: batch {b} crosses a page");
                let before = builds();
                reference_ok(&index, &refs(&queries));
                seen.push(built_since(before));
            }
            let p = meta_of(&index).pending;
            assert!(p.tail.ordinal < p.head.ordinal, "{t}: the ordinals wrapped: {p:?}");
            assert_eq!(seen, [(0, 1); 4], "{t}: each batch one part, built alone; tails {tails:?}");
            assert_eq!(parts_of(&index).iter().map(|p| p.0).collect::<Vec<_>>(), [160], "{t}: compacted as merge_plan says");
            if t == "wq" {
                assert_eq!((tails[0], tails[1] < tails[0]), (u32::MAX, true), "the first delta spans the wrap: {tails:?}");
            }
            flush_all(&index);
            Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
            for b in 4..8 {
                batch(t, 1 + 40 * b);
                reference_ok(&index, &refs(&queries));
            }
        }
    }

    /// The reference sees a difference: with one pending row left out of it, it reports one.
    #[pg_test]
    fn reference_check_detects_difference() {
        pd_table();
        pd_batch(1001); // row 1001, 'w1 w3 z0', first on the list
        let r = reference_check("pd_idx", "w1");
        assert!(r.starts_with("ok "), "{r}");
        Spi::run("SET bitbm25.test_reference_leave_one_out = on").unwrap();
        let r = reference_check("pd_idx", "w1");
        assert!(!r.starts_with("ok"), "leaving a row out is a difference: {r}");
        Spi::run("RESET bitbm25.test_reference_leave_one_out").unwrap();
    }

    /// The swap lines `f` logs.
    fn swap_lines(f: impl FnOnce()) -> Vec<String> {
        log_lines("bitbm25 swap:", f)
    }

    /// `bitbm25.trace_swaps` (measure): one line per flush and per exclusion swap, each naming
    /// the generation it published; none when off (positive control).
    #[pg_test]
    fn trace_logs_swaps() {
        pd_table();
        pd_batch(1001);
        assert!(swap_lines(|| flush_all("pd_idx")).is_empty(), "off: no line");
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let (oid, segs) = (open_named("pd_idx").oid().to_u32(), manifest_of("pd_idx").segments.len());
        pd_batch(1051);
        let lines = swap_lines(|| {
            flush_all("pd_idx");
            pd_batch(1101);
            flush_all("pd_idx");
        });
        assert_eq!(lines.len(), 2, "{lines:#?}");
        for (i, l) in lines.iter().enumerate() {
            assert_eq!((field(l, "index"), field(l, "kind"), field(l, "who"), field(l, "op")), (oid.to_string().as_str(), "flush", "other", "0"), "{l}");
            assert_eq!((field(l, "before"), field(l, "added"), field(l, "removed")), ((segs + i).to_string().as_str(), "1", "0"), "{l}");
            assert_eq!(field(l, "incarnation"), meta_of("pd_idx").incarnation.to_string(), "{l}");
            assert!(lsn(field(l, "manifest_claim_lsn")) < lsn(field(l, "lsn")), "{l}");
        }
        let g: Vec<u64> = lines.iter().map(|l| field(l, "generation").parse().unwrap()).collect();
        assert_eq!(g[1], g[0] + 1, "{lines:#?}");
        assert_eq!(g[1], meta_of("pd_idx").generation);
        // VACUUM's: its flush, then its exclusions
        pd_batch(1151);
        let dead: std::collections::HashSet<u64> = row_ids("pd", "id <= 5").into_iter().collect();
        let lines = swap_lines(|| {
            bulk_delete("pd_idx", &dead);
        });
        let kinds: Vec<(&str, &str)> = lines.iter().map(|l| (field(l, "kind"), field(l, "who"))).collect();
        assert_eq!(kinds, [("flush", "vacuum"), ("exclusions", "vacuum")], "{lines:#?}");
        assert_eq!(field(&lines[1], "generation").parse::<u64>().unwrap(), meta_of("pd_idx").generation);
        Spi::run("RESET bitbm25.trace_swaps").unwrap();
    }

    /// P10: a raw INSERT counts a full check only where no bound proves it safe.
    #[pg_test]
    fn raw_preflight_counts() {
        let checked = || Spi::get_one::<i64>("SELECT preflight_checked FROM bitbm25.measure_pending_counters()").unwrap().unwrap();
        Spi::run(&format!(
            "CREATE TABLE pf (id int, body text);
             CREATE INDEX pf_bounded ON pf USING bitbm25 (body) WITH ({BIG}, pending_analyzed = false)"
        ))
        .unwrap();
        let before = checked();
        Spi::run("INSERT INTO pf SELECT g, 'running dogs ' || g FROM generate_series(1, 20) g").unwrap();
        assert_eq!(checked() - before, 0, "the default analyzer is bounded: no check");
        Spi::run(&format!("CREATE INDEX pf_open ON pf USING bitbm25 (body) WITH (stemmer = 'el', max_token_bytes = 237, {BIG}, pending_analyzed = false)")).unwrap();
        let before = checked();
        Spi::run("INSERT INTO pf SELECT g, 'running dogs ' || g FROM generate_series(21, 40) g").unwrap();
        assert_eq!(checked() - before, 20, "no bound for this analyzer: each row checked once");
    }

    /// `measure_manifest_state` names the capture a matched reference is identified by (R25):
    /// the metapage's incarnation and generation, and the pending head and tail as
    /// `ordinal << 16 | offset` (`measure_single_reference`'s arguments), which are
    /// `test_pending_pages`' first and last pages; after a flush the head stays at the old tail.
    #[pg_test]
    fn manifest_state_names_the_capture() {
        Spi::run("CREATE TABLE ms (id int, body text); CREATE INDEX ms_idx ON ms USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, pending_analyzed = false)").unwrap();
        let state = || {
            Spi::connect(|c| {
                let r = c.select("SELECT generation, incarnation, head, tail FROM bitbm25.measure_manifest_state('ms_idx'::regclass)", None, &[]).unwrap().first();
                (1..=4).map(|i| r.get::<i64>(i).unwrap().unwrap()).collect::<Vec<_>>()
            })
        };
        let pages = || {
            Spi::connect(|c| {
                c.select("SELECT ordinal, lower FROM bitbm25.test_pending_pages('ms_idx'::regclass)", None, &[])
                    .unwrap()
                    .map(|r| (r.get::<i64>(1).unwrap().unwrap(), i64::from(r.get::<i32>(2).unwrap().unwrap())))
                    .collect::<Vec<_>>()
            })
        };
        let insert = |from: i64, to: i64| Spi::run(&format!("INSERT INTO ms SELECT g, 'w' || g || ' ' || repeat('fill ', 60) FROM generate_series({from}, {to}) g")).unwrap();
        insert(1, 60);
        let (s, p) = (state(), pages());
        assert!(p.len() >= 2, "{p:?}");
        let m = meta_of("ms_idx");
        assert_eq!(s[..2], [m.generation as i64, m.incarnation as i64], "the metapage's generation and incarnation");
        assert_eq!((s[2], s[3]), (p[0].0 << 16, p[p.len() - 1].0 << 16 | p[p.len() - 1].1), "a list never flushed: its head at the first page's start, its tail at the last's end");
        // a flush (one row past the inserter's threshold): the list empty at the old tail, then grown
        Spi::run("SELECT bitbm25.test_set_pending_rows('ms_idx'::regclass, 16384)").unwrap();
        insert(61, 61);
        Spi::run("SELECT bitbm25.test_set_pending_rows('ms_idx'::regclass, 0)").unwrap();
        let flushed = state();
        assert!(flushed[0] > s[0] && flushed[2] == flushed[3] && flushed[2] & 0xffff != 0, "an empty list at the flushed tail: {flushed:?}");
        insert(62, 100);
        let (s, p) = (state(), pages());
        assert_eq!(s[2], flushed[2], "the head stays");
        assert_eq!((s[2] >> 16, s[3]), (p[0].0, p[p.len() - 1].0 << 16 | p[p.len() - 1].1), "the head on the first page, the tail at the last's end");
        assert_eq!(s[..2], [meta_of("ms_idx").generation as i64, meta_of("ms_idx").incarnation as i64]);
    }

    /// Task 3's measure observers: each answers what it counts, and reads only.
    #[pg_test]
    fn measure_observers() {
        let one = |sql: &str| Spi::get_one::<i64>(sql).unwrap().unwrap();
        let two = |sql: &str| Spi::get_two::<i64, i64>(sql).unwrap();
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
        pd_batch(1001);
        let pages_before = accounting("pd_idx");
        // count passes, swapped to 0 on read
        one("SELECT bitbm25.measure_count_passes()");
        one("SELECT count(*) FROM pd WHERE body ==> 'w1'");
        assert_eq!(one("SELECT bitbm25.measure_count_passes()"), 1);
        assert_eq!(one("SELECT bitbm25.measure_count_passes()"), 0);
        assert_eq!(one("SELECT bitbm25.measure_count_corrections()"), 0, "no stale view, no correction");
        // pending counters: a build, timed; reuse off adds no part
        crate::view::forget(&open_named("pd_idx"));
        let counters = || {
            Spi::connect(|c| {
                let r = c.select("SELECT builds, part_builds, rows_added, compactions, rows_rewritten, expired, build_us, preflight_checked FROM bitbm25.measure_pending_counters()", None, &[]).unwrap().first();
                (1..=8).map(|i| r.get::<i64>(i).unwrap()).collect::<Vec<_>>()
            })
        };
        let before = counters();
        pd_query(0);
        let after = counters();
        assert_eq!(after[0].unwrap() - before[0].unwrap(), 1, "{after:?}");
        assert_eq!(after[1], before[1]);
        assert!(after[2].is_some() && after[3].is_some() && after[4].is_some(), "Task 4's columns: {after:?}");
        assert_eq!((after[2], after[3], after[4]), (before[2], before[3], before[4]), "reuse off: no part, no compaction");
        assert!(after[6].unwrap() > before[6].unwrap(), "the build's time: {before:?} → {after:?}");
        // an idle cache past R16's window, counted as it is dropped
        Spi::run(&format!("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, {})", first_expiring_age("pd_idx"))).unwrap();
        pd_query(1);
        assert_eq!(counters()[5].unwrap() - after[5].unwrap(), 1, "one cache expired");
        // the heap scope: open at live, its peak above it once a build allocates
        let (live, peak) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(true)");
        assert_eq!(live, peak);
        crate::view::forget(&open_named("pd_idx"));
        pd_query(1);
        let (_, after) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(false)");
        assert!(after.unwrap() > live.unwrap(), "a build's allocations reach the peak: {live:?} → {after:?}");
        // the list's rows in order, as the heap has them
        let ids: Vec<(i64, String)> = Spi::connect(|c| c.select("SELECT ordinal, tid::text FROM bitbm25.measure_pending_ids('pd_idx'::regclass)", None, &[]).unwrap().map(|r| (r.get::<i64>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap())).collect());
        let heap: Vec<String> = Spi::connect(|c| c.select("SELECT ctid::text FROM pd WHERE id > 1000 ORDER BY id", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        assert_eq!(ids.iter().map(|x| x.0).collect::<Vec<_>>(), (0..50).collect::<Vec<i64>>());
        assert_eq!(ids.into_iter().map(|x| x.1).collect::<Vec<_>>(), heap);
        // page accounting and manifest state, as the test functions and the metapage say
        let m = Spi::connect(|c| {
            let r = c.select("SELECT * FROM bitbm25.measure_page_accounting('pd_idx'::regclass)", None, &[]).unwrap().first();
            (r.get(1).unwrap().unwrap(), r.get(2).unwrap().unwrap(), r.get(3).unwrap().unwrap(), r.get(4).unwrap().unwrap(), r.get(5).unwrap().unwrap())
        });
        assert_eq!(m, pages_before);
        let state = two("SELECT generation, segments FROM bitbm25.measure_manifest_state('pd_idx'::regclass)");
        assert_eq!(state, (Some(meta_of("pd_idx").generation as i64), Some(manifest_of("pd_idx").segments.len() as i64)));
        // waits: an inserter's flush timed (cumulative counts); a free lock is no wait
        Spi::run("CREATE TABLE fl (id int, body text); CREATE INDEX fl_idx ON fl USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false)").unwrap();
        let waits = || Spi::get_three::<i64, i64, i64>("SELECT waits, flushes, flush_us FROM bitbm25.measure_waits()").unwrap();
        let (w0, f0, us0) = waits();
        Spi::run("INSERT INTO fl SELECT g, repeat('w' || g % 10 || ' ', 400) FROM generate_series(1, 140) g").unwrap();
        let (w1, f1, us1) = waits();
        assert_eq!((w1.unwrap() - w0.unwrap(), f1.unwrap() - f0.unwrap()), (0, 1), "one flush, no wait");
        assert!(us1.unwrap() > us0.unwrap(), "the flush timed");
        // the structure lock held and given back, as pg_locks shows this backend's (a held one is seen)
        let held = || one("SELECT count(*) FROM pg_locks WHERE locktype = 'page' AND relation = 'pd_idx'::regclass AND page = 0 AND pid = pg_backend_pid()");
        let pd_rel = open_named("pd_idx");
        let guard = crate::page::manifest::structure_lock(&pd_rel, true).expect("waited for");
        assert_eq!(held(), 1, "a held structure lock is seen");
        drop(guard);
        let released = Spi::get_one::<f64>("SELECT bitbm25.measure_hold_structure_lock('pd_idx'::regclass, 7, 2)").unwrap().unwrap();
        let now = Spi::get_one::<f64>("SELECT extract(epoch FROM clock_timestamp())::float8").unwrap().unwrap();
        assert!(released > 0.0 && released <= now, "{released} {now}");
        assert_eq!(held(), 0, "given back");
        // only a superuser may hold it
        Spi::run("CREATE ROLE hold_probe; GRANT USAGE ON SCHEMA bitbm25 TO hold_probe; SET ROLE hold_probe").unwrap();
        let f = fields("SELECT bitbm25.measure_hold_structure_lock('pd_idx'::regclass, 7, 0)");
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(f[0], "42501", "{f:?}");
        // scratch: a VACUUM merge's files counted, then nothing
        one("SELECT bitbm25.measure_scratch_peak()");
        Spi::run("CREATE TABLE sc (id int, body text); CREATE INDEX sc_idx ON sc USING bitbm25 (body) WITH (tokenizer = 'whitespace', target_segment_count = 1)").unwrap();
        for b in 0..3 {
            Spi::run(&format!("INSERT INTO sc SELECT g, 'w' || g % 50 || ' x' || g FROM generate_series({}, {}) g", b * 2000, b * 2000 + 1999)).unwrap();
            flush_all("sc_idx");
        }
        assert_eq!(manifest_of("sc_idx").segments.len(), 3);
        cleanup("sc_idx");
        assert_eq!(manifest_of("sc_idx").segments.len(), 1, "VACUUM merged");
        assert!(one("SELECT bitbm25.measure_scratch_peak()") > 0, "the merge's scratch counted");
        assert_eq!(one("SELECT bitbm25.measure_scratch_peak()"), 0, "and released");
        // none of it changed pd's pages but the flush
        assert_eq!(accounting("pd_idx").4, 0, "no page unaccounted");
    }

    // ---- Task 4: per-backend pending parts (R20) ----

    /// This backend's pending parts of `index`: (rows, cached length, actual length), oldest first.
    fn parts_of(index: &str) -> Vec<(i64, i64, i64)> {
        Spi::connect(|c| {
            c.select(&format!("SELECT rows, cached_len, actual_len FROM bitbm25.test_pending_parts('{index}'::regclass)"), None, &[])
                .unwrap()
                .map(|r| (r.get::<i64>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap()))
                .collect()
        })
    }

    /// (part builds, rows added, compactions, rows rewritten) so far.
    fn part_counters() -> [i64; 4] {
        Spi::connect(|c| {
            let r = c.select("SELECT part_builds, rows_added, compactions, rows_rewritten FROM bitbm25.measure_pending_counters()", None, &[]).unwrap().first();
            [1, 2, 3, 4].map(|i| r.get::<i64>(i).unwrap().unwrap())
        })
    }

    fn since(before: [i64; 4]) -> [i64; 4] {
        let now = part_counters();
        std::array::from_fn(|i| now[i] - before[i])
    }

    /// `n` more rows of pd from `from`, in one INSERT (pd_batch's words).
    fn pd_rows(from: i32, n: i32) {
        Spi::run(&format!("INSERT INTO pd SELECT g, 'w' || g % 100 || ' w' || g * 3 % 100 || ' z' || g % 7 FROM generate_series({from}, {}) g", from + n - 1)).unwrap();
    }

    /// R20's invariant: every part holds more rows than all newer parts together; and each part's
    /// cached length is what it writes.
    fn parts_sound(index: &str) -> Vec<(i64, i64, i64)> {
        let p = parts_of(index);
        for (i, part) in p.iter().enumerate() {
            let newer: i64 = p[i + 1..].iter().map(|x| x.0).sum();
            assert!(part.0 > newer, "{index}: part {i} holds {} rows, the newer ones {newer}: {p:?}", part.0);
            assert_eq!(part.1, part.2, "{index}: part {i}'s cached length: {p:?}");
        }
        p
    }

    /// R20 with reuse on: eight batches of 50, each part built alone and compacted as `merge_plan`
    /// says, every answer the reference's, every cached length the length written, and exactly
    /// the batch's rows added each time.
    #[pg_test]
    fn pending_parts_reference_exact() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = pd_queries();
        let want: [&[i64]; 8] = [&[50], &[100], &[100, 50], &[200], &[200, 50], &[200, 100], &[200, 100, 50], &[400]];
        for (b, want) in want.iter().enumerate() {
            pd_batch(1001 + 50 * b as i32);
            let before = part_counters();
            reference_ok("pd_idx", &refs(&queries));
            let p = parts_sound("pd_idx");
            assert_eq!(p.iter().map(|x| x.0).collect::<Vec<_>>(), *want, "batch {b}");
            let d = since(before);
            assert_eq!((d[0], d[1]), (1, 50), "batch {b}: one part of the batch's rows: {d:?}");
        }
    }

    /// Batches of 180, 179, ..., 1 rows (16,290, under the 64 MB threshold): never more than 15
    /// parts, and every 20th batch reference-exact.
    #[pg_test]
    fn parts_descending_batches() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = pd_queries();
        let mut from = 1001;
        for (k, n) in (1..=180).rev().enumerate() {
            pd_rows(from, n);
            from += n;
            pd_query(k);
            let p = parts_sound("pd_idx");
            assert!(p.len() <= 15, "batch {k}: {} parts: {p:?}", p.len());
            if k % 20 == 19 {
                reference_ok("pd_idx", &refs(&queries));
            }
        }
        assert_eq!(meta_of("pd_idx").pending.rows, 16_290);
        assert_eq!(parts_of("pd_idx").iter().map(|p| p.0).sum::<i64>(), 16_290);
        reference_ok("pd_idx", &refs(&queries));
    }

    /// Seeded random batch sizes of 1 to 500: the bound (⌊log2 rows⌋ + 1 parts) holds and every
    /// answer is the reference's.
    #[pg_test]
    fn parts_irregular_batches() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = pd_queries();
        let (mut x, mut from, mut total) = (0x2545_f491_4f6c_dd1du64, 1001, 0i64);
        for k in 0..40 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = (x % 500) as i32 + 1;
            pd_rows(from, n);
            (from, total) = (from + n, total + i64::from(n));
            pd_query(k);
            let p = parts_sound("pd_idx");
            assert!(p.len() as i64 <= 64 - i64::from(total.leading_zeros()), "batch {k}: {} parts over {total} rows: {p:?}", p.len());
            if k % 5 == 4 {
                reference_ok("pd_idx", &refs(&queries));
            }
        }
        reference_ok("pd_idx", &refs(&queries));
    }

    /// I10: a generation bump alone keeps every part: a republished descriptor and an exclusion
    /// swap on a flushed segment between batches (the pending endpoints unchanged, asserted)
    /// build no part and add no row, and the answers stay exact.
    #[pg_test]
    fn parts_survive_generation_bump() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = pd_queries();
        for b in 0..4 {
            pd_batch(1001 + 50 * b);
            reference_ok("pd_idx", &refs(&queries));
            let held = parts_of("pd_idx");
            for bump in ["republish", "exclusion swap"] {
                let (g, p) = (meta_of("pd_idx").generation, meta_of("pd_idx").pending);
                match bump {
                    "republish" => Spi::run("SELECT bitbm25.test_republish('pd_idx'::regclass)").unwrap(),
                    _ => exclusion_swap("pd_idx", "pd"),
                }
                let after = meta_of("pd_idx");
                assert_eq!((after.generation, after.pending), (g + 1, p), "batch {b}, {bump}: the generation moved, the endpoints didn't");
                let before = part_counters();
                reference_ok("pd_idx", &refs(&queries));
                assert_eq!(since(before), [0; 4], "batch {b}, {bump}: no part built, no row added");
                assert_eq!(parts_of("pd_idx"), held, "batch {b}, {bump}: every part kept");
            }
        }
    }

    /// Parts across the ordinal wrap: the list renumbered to 2^32 - 3, batches of more than a page
    /// each, every answer exact, the parts compacted as `merge_plan` says.
    #[pg_test]
    fn parts_across_ordinal_wrap() {
        Spi::run(&format!(
            "CREATE TABLE ow (id int, body text);
             CREATE INDEX ow_idx ON ow USING bitbm25 (body) WITH (tokenizer = 'whitespace', {BIG});
             INSERT INTO ow VALUES (0, 'w0 seed')"
        ))
        .unwrap();
        flush_all("ow_idx");
        Spi::run(&format!("SELECT bitbm25.test_set_pending_ordinal('ow_idx'::regclass, {})", u32::MAX - 2)).unwrap();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = (0..20).map(|k| format!("w{} OR z{}", k * 5, k % 7)).collect::<Vec<_>>();
        let sizes = [40, 40, 20, 20, 40, 80];
        let (mut from, mut tails) = (1, Vec::new());
        for n in sizes {
            Spi::run(&format!("INSERT INTO ow SELECT g, 'w' || g % 100 || ' w' || g * 3 % 100 || ' z' || g % 7 || ' ' || repeat('pad' || g % 13 || ' ', 40) FROM generate_series({from}, {}) g", from + n - 1)).unwrap();
            from += n;
            tails.push(meta_of("ow_idx").pending.tail.ordinal);
            reference_ok("ow_idx", &refs(&queries));
            parts_sound("ow_idx");
        }
        let p = meta_of("ow_idx").pending;
        assert!(p.tail.ordinal < p.head.ordinal, "the ordinals wrapped: {p:?} (tails {tails:?})");
        assert_eq!(parts_of("ow_idx").iter().map(|p| p.0).sum::<i64>(), 240);
    }

    /// R16 with parts: a reader idle past the window drops every part (one expiry counted) and
    /// reads the whole list as one part; the answers stay exact.
    #[pg_test]
    fn parts_idle_reader_expire() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = pd_queries();
        for b in 0..3 {
            pd_batch(1001 + 50 * b);
            pd_query(b as usize);
        }
        assert_eq!(parts_of("pd_idx").iter().map(|p| p.0).collect::<Vec<_>>(), [100, 50]);
        Spi::run(&format!("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, {})", first_expiring_age("pd_idx"))).unwrap();
        let (before, e) = (part_counters(), expired());
        reference_ok("pd_idx", &refs(&queries));
        assert_eq!(expired() - e, 1, "one expiry");
        assert_eq!(since(before), [1, 150, 0, 0], "the whole list read as one part");
        assert_eq!(parts_of("pd_idx").iter().map(|p| p.0).collect::<Vec<_>>(), [150]);
    }

    /// Parts over raw and pre-analyzed records alternately (the index's `pending_analyzed`
    /// toggled between batches): every answer exact.
    #[pg_test]
    fn parts_over_toggled_records() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        let queries = pd_queries();
        for b in 0..8 {
            let analyzed = b % 2 == 0;
            Spi::run(&format!("ALTER INDEX pd_idx SET (pending_analyzed = {analyzed})")).unwrap();
            pd_batch(1001 + 50 * b);
            reference_ok("pd_idx", &refs(&queries));
            parts_sound("pd_idx");
        }
        let k = kinds("pd_idx");
        assert!(k.iter().any(|k| k == "raw") && k.iter().any(|k| k == "analyzed"), "both kinds: {k:?}");
    }

    /// Parts built under older descriptors beside newer jsonb paths (I10): each batch adds a path;
    /// the parts' answers to every path's filter equal a fresh whole build's (a twin index, its
    /// cache forgotten each time), and the text answers the reference's.
    #[pg_test]
    fn parts_with_new_jsonb_paths() {
        for t in ["jp", "jq"] {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, body text, doc jsonb);
                 INSERT INTO {t} SELECT g, 'w' || g % 100 || ' z' || g % 7, jsonb_build_object('p0', 'v' || g % 3) FROM generate_series(1, 500) g;
                 CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH (tokenizer = 'whitespace', {BIG})"
            ))
            .unwrap();
        }
        let queries = pd_queries();
        let answers = |t: &str, paths: i32| -> Vec<Option<Vec<i32>>> {
            (0..paths).map(|p| Spi::get_one(&format!("SELECT array_agg(id ORDER BY id) FROM {t} WHERE body ==> 'z{} OR w{p}' AND doc->>'p{p}' = 'v1'", p % 7)).unwrap()).collect()
        };
        for b in 1..=6 {
            for t in ["jp", "jq"] {
                Spi::run(&format!("INSERT INTO {t} SELECT g, 'w' || g % 100 || ' z' || g % 7, jsonb_build_object('p0', 'v' || g % 3, 'p{b}', 'v' || g % 2) FROM generate_series({}, {}) g", 1000 * b, 1000 * b + 49)).unwrap();
            }
            Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
            let with_parts = answers("jp", b + 1);
            reference_ok("jp_idx", &refs(&queries));
            parts_sound("jp_idx");
            Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
            crate::view::forget(&open_named("jq_idx"));
            let fresh = answers("jq", b + 1);
            assert_eq!(with_parts, fresh, "batch {b}");
            assert!(with_parts.last().unwrap().as_ref().is_some_and(|v| !v.is_empty()), "batch {b}: the new path's filter matches rows");
        }
        assert!(parts_of("jp_idx").len() >= 2, "parts of several descriptors: {:?}", parts_of("jp_idx"));
    }

    /// Preservation: with reuse off a static list is built once and an append rebuilds the whole
    /// list as one part (Task 3's endpoint cache); positive control: reuse on builds the append
    /// alone, as a second part.
    #[pg_test]
    fn reuse_off_endpoint_cache() {
        pd_table();
        Spi::run("SET bitbm25.enable_pending_reuse = off").unwrap();
        let queries = pd_queries();
        pd_batch(1001);
        let (before, parts_before) = (builds(), part_counters());
        (0..10).for_each(pd_query);
        assert_eq!(built_since(before), (1, 0), "built once");
        pd_batch(1051);
        let before = builds();
        pd_query(0);
        reference_ok("pd_idx", &refs(&queries));
        assert_eq!(built_since(before), (1, 0), "an append rebuilds the list");
        assert_eq!(parts_of("pd_idx").iter().map(|p| p.0).collect::<Vec<_>>(), [100], "one part");
        assert_eq!(since(parts_before), [0; 4], "no part built from a range");
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        pd_batch(1101);
        let before = builds();
        reference_ok("pd_idx", &refs(&queries));
        assert_eq!(built_since(before), (0, 1), "positive control: the append built alone");
        assert_eq!(parts_of("pd_idx").iter().map(|p| p.0).collect::<Vec<_>>(), [100, 50]);
    }

    /// A count node and an aggregate node count what opening their views prepared, as the row
    /// scan does: with reuse on, the landed rows' part built ("Pending Prepared" 1), then the
    /// next batch's part merged with it ("Pending Rewritten" the run's rows, "Pending Peak" the
    /// compaction's bytes), beside the bytes the view holds. Under `EXPLAIN (ANALYZE)` each time.
    #[pg_test]
    fn count_nodes_count_their_preparation() {
        Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
        for (t, select) in [("cn", "count(*)"), ("ca", "count(*), sum(v)")] {
            Spi::run(&format!("CREATE TABLE {t} (id int, body text, v int8); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, v) WITH (tokenizer = 'whitespace', {BIG})")).unwrap();
            let sql = format!("SELECT {select} FROM {t} WHERE body ==> 'c'");
            let node = || {
                let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")).unwrap().unwrap().0;
                fn find(v: &serde_json::Value) -> Option<serde_json::Value> {
                    if v.get("Custom Plan Provider").and_then(|p| p.as_str()) == Some("bitbm25 count") {
                        return Some(v.clone());
                    }
                    match v {
                        serde_json::Value::Object(o) => o.values().find_map(find),
                        serde_json::Value::Array(a) => a.iter().find_map(find),
                        _ => None,
                    }
                }
                find(&plan).unwrap_or_else(|| panic!("{sql}: no bitbm25 count node: {plan}"))
            };
            let counters = |n: &serde_json::Value| ["Pending Prepared", "Pending Rewritten", "Pending Peak", "Pending Bytes"].map(|k| n[k].as_i64().unwrap_or_else(|| panic!("{sql}: no {k}: {n}")));
            let batch = |from: i32| Spi::run(&format!("INSERT INTO {t} SELECT g, 'c w' || g % 10, g FROM generate_series({from}, {}) g", from + 49)).unwrap();
            batch(1);
            let [prepared, rewritten, peak, bytes] = counters(&node());
            assert_eq!((prepared, rewritten, peak), (1, 0, 0), "{sql}: the first batch's part built");
            assert!(bytes > 0, "{sql}");
            batch(51);
            let [prepared, rewritten, peak, bytes] = counters(&node());
            assert_eq!(parts_of(&format!("{t}_idx")).iter().map(|p| p.0).collect::<Vec<_>>(), [100], "{sql}");
            assert_eq!((prepared, rewritten), (1, 100), "{sql}: the second batch's part built and merged with the first");
            assert!(peak >= bytes && bytes > 0, "{sql}: the compaction held its inputs and its output: {peak} {bytes}");
            let [prepared, rewritten, peak, _] = counters(&node());
            assert_eq!((prepared, rewritten, peak), (0, 0, 0), "{sql}: the cached part reused");
        }
    }

    /// EXPLAIN ANALYZE's "Pending Peak" of `sql`.
    fn pending_peak(sql: &str) -> i64 {
        let plan = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")).unwrap().unwrap().0;
        fn find(v: &serde_json::Value) -> Option<i64> {
            match v {
                serde_json::Value::Object(o) => o.get("Pending Peak").and_then(serde_json::Value::as_i64).or_else(|| o.values().find_map(find)),
                serde_json::Value::Array(a) => a.iter().find_map(find),
                _ => None,
            }
        }
        find(&plan).unwrap_or_else(|| panic!("no Pending Peak: {plan}"))
    }

    /// I22 (measure): a heap scope opened before the first pending allocation and kept across the
    /// sequence sees a compaction's inputs, the part older than the run and the output live at
    /// once: parts of 4,000 rows (about 7 kB each: a part of tens of MB) and 25, then 25 more,
    /// whose part `merge_plan` merges with the older 25 while the 4,000's part is live. The
    /// scope's peak is at least those four parts' serialized bytes ("Pending Peak", which is that
    /// sum and at least the three `test_pending_parts` shows). What is live after the query is the
    /// retained parts: released (`view::forget`), the heap is back where the scope opened, within
    /// 64 kB, so no compaction input stayed. (A built part holds more than its serialized length:
    /// R25 reports serialized lengths beside memory, never as memory.) Negative control: a scope
    /// reopened before the compacting query (revision 5's bracket) counts only what that query
    /// allocates, the small parts' build and merge (the merge's fixed write buffers included): its
    /// peak is below the parts' sum, the 4,000's part being far larger than all of that, and what
    /// it calls live misses the retained parts. (The scope is read before `test_pending_parts`,
    /// which serializes every part into memory to measure it.)
    #[pg_test]
    fn heap_scope_sees_coexisting_parts() {
        let two = |sql: &str| {
            let (a, b) = Spi::get_two::<i64, i64>(sql).unwrap();
            (a.unwrap(), b.unwrap())
        };
        let mut seen = Vec::new();
        for (t, per_query) in [("hs", false), ("hq", true)] {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, body text);
                 INSERT INTO {t} SELECT g, 'w' || g % 100 FROM generate_series(1, 1000) g;
                 CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace', {BIG})"
            ))
            .unwrap();
            let index = format!("{t}_idx");
            let q = format!("SELECT id FROM {t} WHERE body ==> 'w1 OR z1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
            Spi::run("SET bitbm25.enable_pending_reuse = on").unwrap();
            Spi::run(&q).unwrap(); // the catalogs, the descriptor and the segment mapped: no pending row yet
            let batch = |from: i32, n: i32, bytes: i32| {
                Spi::run(&format!("INSERT INTO {t} SELECT g, 'z' || g % 7 || ' ' || bitbm25.test_entropy_text(g, {bytes}) FROM generate_series({from}, {}) g", from + n - 1)).unwrap()
            };
            let (open, _) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(true)");
            batch(10_001, 4000, 7000);
            Spi::run(&q).unwrap();
            batch(20_001, 25, 100);
            Spi::run(&q).unwrap();
            let before = parts_of(&index);
            assert_eq!(before.iter().map(|p| p.0).collect::<Vec<_>>(), [4000, 25], "{t}");
            batch(30_001, 25, 100);
            let bracket = if per_query { two("SELECT live, peak FROM bitbm25.measure_heap_scope(true)").0 } else { open };
            let sum = pending_peak(&q);
            // read before `parts_of`, which serializes each part to measure it
            let (live, peak) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(false)");
            let after = parts_of(&index);
            assert_eq!(after.iter().map(|p| p.0).collect::<Vec<_>>(), [4000, 50], "{t}: the run of two 25s compacted");
            assert!(sum >= before[0].1 + before[1].1 + after[1].1, "{t}: Pending Peak {sum} holds the 4,000's part, the first 25's and the output: {before:?} {after:?}");
            crate::view::forget(&open_named(&index));
            let (released, _) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(false)");
            assert!(live - released >= after[0].1 + after[1].1, "{t}: the retained parts hold at least their serialized bytes: {} {after:?}", live - released);
            seen.push((t, peak - bracket, sum, live - bracket, live - released));
        }
        pgrx::notice!("heap scope (case, peak over the scope's opening, Pending Peak, live over it, the retained parts' memory): {seen:?}");
        let (_, peak, sum, live, retained) = seen[0];
        assert!(peak >= sum, "the whole-sequence scope's peak {peak} ≥ the parts live at once {sum}: {seen:?}");
        assert!((live - retained).abs() <= 64 << 10, "live after the query {live} is the retained parts {retained}, within 64 kB: {seen:?}");
        let (_, bracket_peak, bracket_sum, bracket_live, bracket_retained) = seen[1];
        assert!(bracket_peak < bracket_sum, "negative control: a scope reopened per query reports a peak {bracket_peak} below the parts live at once {bracket_sum}: {seen:?}");
        assert!(bracket_retained - bracket_live > 64 << 10, "negative control: a scope reopened per query calls {bracket_live} live, missing the retained parts' {bracket_retained}: {seen:?}");
    }

    /// What a backend that searches between inserts holds of the pending rows, reuse off and on, over
    /// the same 12,800 rows in 128 batches with a search after each: the most it keeps after a search,
    /// and the most it holds during one. (At a power of two of equal batches a compaction merges every
    /// part, so the last batch's merge and its rebuild are both over the whole list.) Off keeps one
    /// segment, and holds it while it builds the next over the whole list; on keeps the parts, whose
    /// dictionaries repeat words, and holds a compaction's inputs beside its output. So on may keep more,
    /// at most twice as much, and holds no more at its peak.
    #[pg_test]
    fn reuse_memory_beside_rebuilding() {
        let two = |sql: &str| {
            let (a, b) = Spi::get_two::<i64, i64>(sql).unwrap();
            (a.unwrap(), b.unwrap())
        };
        let mut seen = Vec::new();
        for (t, reuse) in [("mo", "off"), ("mr", "on")] {
            // 60 words a row out of 20,000, the low numbers far more often
            let insert = |from: i32, n: i32| {
                Spi::run(&format!(
                    "INSERT INTO {t} SELECT g, (SELECT string_agg('w' || floor(20000 * power((g::bigint * 7919 + i * 104729) % 10007 / 10007.0::float8, 3))::int, ' ') FROM generate_series(1, 60) i)
                     FROM generate_series({from}, {}) g",
                    from + n - 1
                ))
                .unwrap()
            };
            Spi::run(&format!("CREATE TABLE {t} (id int, body text)")).unwrap();
            insert(1, 1000);
            Spi::run(&format!("CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace', {BIG}); SET bitbm25.enable_pending_reuse = {reuse}")).unwrap();
            let q = format!("SELECT id FROM {t} WHERE body ==> 'w1 OR w70' ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
            Spi::run(&q).unwrap(); // the catalogs, the descriptor and the segment mapped: no pending row yet
            let (base, _) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(true)");
            let (mut kept, mut peak, mut most) = (0, 0, 0);
            for batch in 0..128 {
                insert(1001 + batch * 100, 100);
                two("SELECT live, peak FROM bitbm25.measure_heap_scope(true)");
                Spi::run(&q).unwrap();
                let (live, top) = two("SELECT live, peak FROM bitbm25.measure_heap_scope(false)");
                (kept, peak) = (kept.max(live - base), peak.max(top - base));
                most = most.max(crate::view::cached_parts(&open_named(&format!("{t}_idx"))).len());
            }
            let parts = parts_of(&format!("{t}_idx"));
            assert_eq!(parts.iter().map(|p| p.0).sum::<i64>(), 12_800, "{t}: every row pending, none flushed: {parts:?}");
            assert_eq!(parts.len(), 1, "{t}: the last batch's search left the whole list in one part: {parts:?}");
            seen.push((reuse, kept, peak, most, parts.iter().map(|p| p.1).sum::<i64>()));
        }
        pgrx::notice!("pending memory (reuse, most kept after a search, most held during one, most parts, the list's serialized bytes at the end): {seen:?}");
        let ((_, off_kept, off_peak, ..), (_, on_kept, on_peak, ..)) = (seen[0], seen[1]);
        assert!(on_kept <= 2 * off_kept, "reuse keeps at most twice what a rebuild keeps: {seen:?}");
        assert!(on_peak <= off_peak, "reuse holds no more during a search than a rebuild: {seen:?}");
    }

    /// W7: a tail refused (C11) after `link` extended the file leaves the new block past the
    /// metapage's size, which the accounting counts free and the next extension hands out first
    /// (`alloc::extend`): never a lost page, nor one with two owners.
    #[pg_test]
    fn tail_refused_after_extending_leaves_slack_the_next_extension_takes() {
        Spi::run("CREATE TABLE wt (id int, body text); CREATE INDEX wt_idx ON wt USING bitbm25 (body) WITH (tokenizer = 'whitespace'); INSERT INTO wt VALUES (1, repeat('a ', 2500))").unwrap();
        let tail: i64 = Spi::get_one("SELECT block FROM bitbm25.test_pending_pages('wt_idx'::regclass) ORDER BY ordinal DESC LIMIT 1").unwrap().unwrap();
        let sizes = || Spi::get_two::<i64, i64>("SELECT bitbm25.test_blocks('wt_idx'::regclass), pg_relation_size('wt_idx') / 8192").unwrap();
        let (recorded, file) = sizes();
        assert_eq!(recorded, file);
        let free = accounting("wt_idx").1;
        let flip = format!("SELECT bitbm25.test_corrupt_stamp('wt_idx'::regclass, {tail})");
        Spi::run(&flip).unwrap();
        let f = crate::diag_tests::tests::fields("INSERT INTO wt VALUES (2, repeat('b ', 2500))");
        assert_eq!(f[0], "XX001", "the tail is refused: {f:?}");
        assert_eq!(sizes(), (recorded, Some(file.unwrap() + 1)), "the file was extended past the recorded size");
        Spi::run(&flip).unwrap(); // the stamp flipped back
        let a = accounting("wt_idx");
        assert_eq!((a.1, a.4), (free + 1, 0), "the new block counts free, none unaccounted");
        Spi::run("INSERT INTO wt VALUES (2, repeat('b ', 2500))").unwrap();
        assert_eq!(sizes(), (Some(recorded.unwrap() + 1), Some(file.unwrap() + 1)), "the next extension took that block");
        let a = accounting("wt_idx");
        assert_eq!((a.1, a.4), (free, 0), "every block accounted for");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM wt WHERE body ==> 'a OR b'").unwrap(), Some(2));
    }

    /// The SQLSTATE `f` raised, if any.
    fn caught(f: impl FnOnce()) -> Option<PgSqlErrorCode> {
        use pgrx::pg_sys::panic::CaughtError;
        PgTryBuilder::new(std::panic::AssertUnwindSafe(|| {
            f();
            None
        }))
        .catch_others(|e| match e {
            CaughtError::PostgresError(r) | CaughtError::ErrorReport(r) => Some(r.sql_error_code()),
            CaughtError::RustPanic { .. } => Some(PgSqlErrorCode::ERRCODE_INTERNAL_ERROR),
        })
        .execute()
    }

    /// R16's in-progress check through the metapage (`accept_range`): a read that began in
    /// recovery stands inside the window and is `Overtaken` past it, which raised is
    /// replica-page-reused (40001); one that began on a primary isn't checked, nor any with the
    /// check skipped (negative control). W0's early stamp-mismatch path raises 40001 for a read that began in recovery
    /// even after promotion (C4), index-corrupted otherwise.
    #[pg_test]
    fn accept_range_reads_the_metapage() {
        pd_table();
        pd_batch(1001);
        let rel = open_named("pd_idx");
        let m = meta_of("pd_idx");
        let at = |began| crate::pending::Capture { incarnation: m.incarnation, generation: m.generation, blocks: m.blocks, began_in_recovery: began };
        let range = |began| caught(|| crate::view::accept_range(&rel, &at(began)).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error_in(*e, began)));
        let n = first_expiring_age("pd_idx");
        Spi::run(&format!("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, {})", n - 1)).unwrap();
        assert_eq!(range(true), None, "age {} is inside the window", n - 1);
        Spi::run("SELECT bitbm25.test_advance_generation('pd_idx'::regclass, 1)").unwrap();
        assert_eq!(range(false), None, "began on a primary: not checked");
        Spi::run("SET bitbm25.test_validity_blocks = '1'").unwrap();
        assert_eq!(range(true), None, "at one block, age {n} is inside");
        Spi::run("RESET bitbm25.test_validity_blocks; SET bitbm25.test_skip_completion_check = on").unwrap();
        assert_eq!(range(true), None, "skipped");
        Spi::run("RESET bitbm25.test_skip_completion_check").unwrap();
        let e = || crate::page::chain::ReadError::Shape { why: "a test's mismatch" };
        assert_eq!(caught(|| crate::page::chain::stamp_mismatch_error_in(e(), false)), Some(PgSqlErrorCode::ERRCODE_DATA_CORRUPTED));
        assert_eq!(caught(|| crate::page::chain::stamp_mismatch_error_in(e(), true)), Some(PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE));
        assert_eq!(range(true), Some(PgSqlErrorCode::ERRCODE_T_R_SERIALIZATION_FAILURE), "age {n} is past the window");
    }

    /// fixes-fr7 M4 (the re-check: the recovery counters make the insert path testable): a
    /// backend writing the index is not in recovery, so `aminsert` reads the metapage without
    /// checking the recovery state (fixes-fr6 M4: `read_meta` added a check to every inserted
    /// row; 98eb1cb's insert made none). 100 rows inserted after a first: no check.
    #[pg_test]
    fn an_insert_checks_no_recovery_state() {
        Spi::run("CREATE TABLE ri (id int, body text); CREATE INDEX ri_idx ON ri USING bitbm25 (body); INSERT INTO ri VALUES (0, 'warm')").unwrap();
        let before = crate::testing::recovery_checks();
        Spi::run("INSERT INTO ri SELECT g, 'apple w' || g FROM generate_series(1, 100) g").unwrap();
        assert_eq!(crate::testing::recovery_checks() - before, 0, "100 inserted rows checked the recovery state");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM ri WHERE body ==> 'apple'").unwrap(), Some(100));
    }
}
