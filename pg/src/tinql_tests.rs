//! TINQL through Postgres (query-language plan, addendum Tasks 10-14): the per-field parser and
//! its GUC on every parse site, the error ids, errors at their leaf, the positions HINT, and the
//! Lead manifest on our side.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn ids(sql: &str) -> Vec<i32> {
        let mut v: Vec<i32> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        v.sort_unstable();
        v
    }

    fn one(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    fn explain(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF, VERBOSE) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// Runs `sql` in a PL/pgSQL block that catches its error and returns the error's fields:
    /// SQLSTATE, message, detail, hint, context, table, constraint.
    fn fields(sql: &str) -> Vec<String> {
        let block = format!(
            "CREATE OR REPLACE FUNCTION pg_temp.diag() RETURNS text[] LANGUAGE plpgsql AS $f$
             DECLARE s text; m text; d text; h text; c text; t text; k text;
             BEGIN
               EXECUTE {};
               RETURN NULL;
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT, d = PG_EXCEPTION_DETAIL,
                 h = PG_EXCEPTION_HINT, c = PG_EXCEPTION_CONTEXT, t = TABLE_NAME, k = CONSTRAINT_NAME;
               RETURN ARRAY[s, m, d, h, c, t, k];
             END $f$",
            pgrx::spi::quote_literal(sql)
        );
        Spi::run(&block).unwrap();
        Spi::get_one::<Vec<Option<String>>>("SELECT pg_temp.diag()").unwrap().unwrap_or_else(|| panic!("no error from {sql}")).into_iter().map(|f| f.unwrap_or_default()).collect()
    }

    #[pg_test]
    fn fuzzy_transposition_guc() {
        Spi::run("CREATE TABLE f (id int, body text); INSERT INTO f VALUES (1, 'abcd'), (2, 'acbd'), (3, 'xyz'); CREATE INDEX f_idx ON f USING bitbm25 (body) WITH (positions = true)").unwrap();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.fuzzy_transposition_cost").unwrap().unwrap(), "2");
        assert_eq!(ids("SELECT id FROM f WHERE body ==> 'abcd~1'"), [1], "a swap is two edits at TIN's cost");
        Spi::run("SET bitbm25.fuzzy_transposition_cost = 1").unwrap();
        assert_eq!(ids("SELECT id FROM f WHERE body ==> 'abcd~1'"), [1, 2]);
        assert_eq!(fields("SET bitbm25.fuzzy_transposition_cost = 3")[0], "22023");
        let f = fields("SET bitbm25.fuzzy_transposition_costs = 1");
        assert!(f[1].contains("bitbm25.fuzzy_transposition_costs"), "a misspelt setting is refused: {f:?}");
    }

    /// The tables of `options_reach_every_parse_site`: `p1` (one field) and `p2` (two fields),
    /// each also as `p1m`/`p2m` with `max_token_bytes = 4`. Rows 1 `abcd`, 2 `acbd`, then 200 of
    /// `xyz`; `note` is never covered.
    fn fill_paths() {
        for (t, cols, extra) in [("p1", "(body)", ""), ("p2", "(title, body)", ""), ("p1m", "(body)", ", max_token_bytes = 4"), ("p2m", "(title, body)", ", max_token_bytes = 4")] {
            Spi::run(&format!(
                "CREATE TABLE {t} (id int, title text, body text, note int);
                 INSERT INTO {t} VALUES (1, 't', 'abcd', 1), (2, 't', 'acbd', 2);
                 INSERT INTO {t} SELECT i, 't', 'xyz', i FROM generate_series(3, 202) i;
                 CREATE INDEX {t}_idx ON {t} USING bitbm25 {cols} WITH (positions = true{extra});
                 ANALYZE {t}"
            ))
            .unwrap();
        }
        Spi::run("CREATE FUNCTION label(i int, q text) RETURNS text VOLATILE LANGUAGE plpgsql AS $$ BEGIN RETURN q; END $$").unwrap();
    }

    /// Every parse site reads the field's options and the GUC: the plain and general row scans,
    /// the plain and tree counts, the matcher, and the per-row leaf (whose parse the EvalPlanQual
    /// recheck shares). `abcd~1` finds the swap `acbd` only at cost 1; `abcdefg*` is longer than
    /// the index keeps a term on the `m` tables.
    #[pg_test]
    fn options_reach_every_parse_site() {
        fill_paths();
        let paths = |t1: &str, t2: &str, q: &str| -> Vec<(String, &'static str)> {
            let q = q.replace('\'', "''");
            vec![
                (format!("SELECT id FROM {t1} WHERE body ==> '{q}'"), "Predicate: Leaf 0"),
                (format!("SELECT id FROM {t2} WHERE title ==> 'zz' OR body ==> '{q}'"), "Predicate: (Leaf 0 OR Leaf 1)"),
                (format!("SELECT count(*) FROM {t1} WHERE body ==> '{q}'"), "bitbm25 count"),
                (format!("SELECT count(*) FROM {t2} WHERE title ==> 'zz' OR body ==> '{q}'"), "bitbm25 count"),
                (format!("SELECT id FROM {t1} WHERE body ==> '{q}' OR note < 0"), "Mode: matcher"),
                (format!("SELECT id FROM {t1} WHERE body ==> '*' AND (body ==> label(id, '{q}')) IS TRUE"), "label(id, "),
            ]
        };
        for cost in [2, 1] {
            Spi::run(&format!("SET bitbm25.fuzzy_transposition_cost = {cost}")).unwrap();
            let want: &[i32] = if cost == 1 { &[1, 2] } else { &[1] };
            for (sql, shape) in paths("p1", "p2", "abcd~1") {
                assert!(explain(&sql).contains(shape), "{sql}: {}", explain(&sql));
                if sql.starts_with("SELECT count") {
                    assert_eq!(one(&sql), want.len() as i64, "{sql} at cost {cost}");
                } else {
                    assert_eq!(ids(&sql), want, "{sql} at cost {cost}");
                }
            }
        }
        for (sql, shape) in paths("p1m", "p2m", "abcdefg*") {
            assert!(explain(&sql).contains(shape), "{sql}: {}", explain(&sql));
            let f = fields(&sql);
            assert_eq!(f[0], "42601", "{sql}: {f:?}");
            assert_eq!(f[1], "the literal \"abcdefg\" is 7 bytes; the index cuts terms at 4: shorten it below that", "{sql}: {f:?}");
        }
    }

    /// Arrays: under `preserve` 100 positions separate elements (the index's placement), under
    /// `collapse` they follow on. (A regression check: the query side's gaps show once analysis
    /// drops tokens, `analysis_options_reach_tinql`.)
    #[pg_test]
    fn preserve_arrays_in_query_and_index() {
        for gaps in ["preserve", "collapse"] {
            Spi::run(&format!(
                "CREATE TABLE pa_{gaps} (id int, tags text[]); INSERT INTO pa_{gaps} VALUES (1, ARRAY['w1 w2', 'w3 w4']), (2, ARRAY['w9']);
                 CREATE INDEX pa_{gaps}_idx ON pa_{gaps} USING bitbm25 (tags) WITH (positions = true, position_gaps = '{gaps}')"
            ))
            .unwrap();
            let phrase = ids(&format!("SELECT id FROM pa_{gaps} WHERE tags ==> '\"w2 w3\"'"));
            assert_eq!(phrase, if gaps == "preserve" { vec![] } else { vec![1] }, "{gaps}");
            assert_eq!(ids(&format!("SELECT id FROM pa_{gaps} WHERE tags ==> 'w2 NEAR/150 w3'")), [1], "{gaps}");
        }
    }

    /// The analysis piece's options reach TINQL through the field's resolved analyzers: a word
    /// removed by stopwords alone drops out, one removed by `min_token_bytes` matches nothing; a
    /// `search_<option>` changes queries only; in a phrase a dropped word holds its place under
    /// `preserve` and closes up under `collapse` (the query side placed as the index side).
    #[pg_test]
    fn analysis_options_reach_tinql() {
        let rows = "VALUES (1, 'running a cat'), (2, 'running cat'), (3, 'the dog')";
        for (t, field, with) in [
            ("s_pre", "stopwords = 'en', positions = true", "position_gaps = 'preserve'"),
            ("s_col", "stopwords = 'en', positions = true", "position_gaps = 'collapse'"),
            ("short", "min_token_bytes = 3", "positions = false"),
            ("search", "search_stopwords = 'en'", "positions = false"),
            ("plain", "positions = false", "positions = false"),
        ] {
            Spi::run(&format!("CREATE TABLE {t} (id int, body text); INSERT INTO {t} {rows}; CREATE INDEX ON {t} USING bitbm25 (body bitbm25_text_ops ({field})) WITH ({with})")).unwrap();
        }
        let q = |t: &str, q: &str| ids(&format!("SELECT id FROM {t} WHERE body ==> {}", pgrx::spi::quote_literal(q)));
        assert_eq!(q("s_pre", "the cat"), [1, 2]);
        assert_eq!(q("s_pre", "the"), Vec::<i32>::new());
        assert_eq!(q("s_pre", "\"running the cat\""), [1]);
        assert_eq!(q("s_col", "\"running the cat\""), [1, 2]);
        assert_eq!(q("short", "a cat"), Vec::<i32>::new());
        assert_eq!(q("short", "a OR cat"), [1, 2]);
        // the index keeps stopwords, its queries drop them
        assert_eq!(q("search", "the cat"), [1, 2]);
        assert_eq!(q("search", "the dog"), [3]);
        assert_eq!(q("plain", "the cat"), Vec::<i32>::new());
    }

    /// Every TINQL error id reaches SQL with its SQLSTATE, its HINT's id, the caret's CONTEXT
    /// and the index.
    #[pg_test]
    fn tinql_errors_have_ids() {
        Spi::run("CREATE TABLE e (body text); INSERT INTO e VALUES ('a b'); CREATE INDEX e_idx ON e USING bitbm25 (body) WITH (positions = true, max_token_bytes = 4)").unwrap();
        for (q, state, id, context) in [
            ("\"\"", "42601", "tinql-empty", "character 1: \"\""),
            ("a~4294967296", "22003", "tinql-number-out-of-range", "character 3: a~4294967296"),
            ("ab* TO c", "42601", "tinql-wildcard-in-range", "character 1: ab*"),
            ("wi-fi TO z", "42601", "tinql-bad-range-bound", "character 1: wi-fi"),
            ("MATCHES (", "2201B", "tinql-bad-regex", "character 9: MATCHES ("),
            ("abcdefg*", "42601", "tinql-literal-split", "character 1: abcdefg*"),
            ("a NEAR/3 *", "42601", "tinql-match-all-in-span", "character 10: a NEAR/3 *"),
            ("a^10001", "42601", "tinql-boost-out-of-range", "character 2: a^10001"),
            ("NOT a", "42601", "query-syntax", "character 1: NOT"),
        ] {
            let f = fields(&format!("SELECT * FROM e WHERE body ==> '{q}'"));
            assert_eq!(f[0], state, "{q}: {f:?}");
            assert!(f[3].ends_with(&format!("See bitbm25 error {id}.")), "{q}: {f:?}");
            assert!(f[4].contains(&format!("bitbm25 query text, {context}")), "{q}: {f:?}");
            assert_eq!((f[5].as_str(), f[6].as_str()), ("e", "e_idx"), "{q}: {f:?}");
        }
    }

    /// b1: one field without positions; b2: two fields without positions, `note` not covered;
    /// b4: two fields and a covered `note`; b3: one row of 70,000 distinct terms.
    fn fill_build_errors() {
        Spi::run(
            "CREATE TABLE b1 (id int, body text); INSERT INTO b1 SELECT i, 'a b' FROM generate_series(1, 50) i;
             CREATE INDEX b1_idx ON b1 USING bitbm25 (body);
             CREATE TABLE b2 (id int, title text, body text, note int); INSERT INTO b2 SELECT i, 'x', 'a b', i FROM generate_series(1, 50) i;
             CREATE INDEX b2_idx ON b2 USING bitbm25 (title, body);
             CREATE TABLE b4 (id int, title text, body text, note int); INSERT INTO b4 SELECT i, 'x', 'a b', i FROM generate_series(1, 50) i;
             CREATE INDEX b4_idx ON b4 USING bitbm25 (title, body, note);
             ANALYZE b1, b2, b4",
        )
        .unwrap();
    }

    /// An error found while the search was built, raised at its leaf: caret, CONTEXT, the table
    /// and index, and no engine leaf number in DETAIL.
    fn at_leaf(sql: &str, table: &str, context: &str) {
        let f = fields(sql);
        assert!(f[4].contains(context), "{sql}: {f:?}");
        assert_eq!((f[5].as_str(), f[6].as_str()), (table, format!("{table}_idx").as_str()), "{sql}: {f:?}");
        assert!(!f[2].contains("leaf"), "{sql}: {f:?}");
    }

    #[pg_test]
    fn build_error_at_its_leaf() {
        fill_build_errors();
        let phrase = "bitbm25 query text, character 1: \"a b\"";
        for (sql, table, shape) in [
            ("SELECT id FROM b2 WHERE title ==> 'x' AND body ==> '\"a b\"'", "b2", "Predicate:"),
            ("SELECT id FROM b1 WHERE body ==> '\"a b\"'", "b1", "Predicate: Leaf 0"),
            ("SELECT count(*) FROM b1 WHERE body ==> '\"a b\"'", "b1", "bitbm25 count"),
            ("SELECT count(*) FROM b2 WHERE title ==> 'x' AND body ==> '\"a b\"'", "b2", "bitbm25 count"),
            ("SELECT id FROM b2 WHERE body ==> '\"a b\"' OR note < 0", "b2", "Mode: matcher"),
            ("SELECT count(*), sum(note) FROM b4 WHERE title ==> 'x' AND body ==> '\"a b\"'", "b4", "bitbm25 count"),
        ] {
            assert!(explain(sql).contains(shape), "{sql}: {}", explain(sql));
            assert_eq!(fields(sql)[0], "55000", "{sql}");
            at_leaf(sql, table, phrase);
        }
    }

    #[pg_test]
    fn expansion_limit_at_its_pattern() {
        Spi::run(
            "CREATE TABLE b3 (body text); INSERT INTO b3 SELECT string_agg('x' || g, ' ') FROM generate_series(1, 70000) g;
             CREATE INDEX b3_idx ON b3 USING bitbm25 (body) WITH (tokenizer = 'whitespace')",
        )
        .unwrap();
        let sql = "SELECT * FROM b3 WHERE body ==> 'y OR x*'";
        let f = fields(sql);
        assert_eq!(f[0], "54000", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error query-too-many-terms."), "{f:?}");
        at_leaf(sql, "b3", "bitbm25 query text, character 6: y OR x*");
    }

    /// The positions HINT from the catalog: the index's columns, opclasses and options, the field
    /// with positions on, a jsonb path's case, and a partition's.
    #[pg_test]
    fn positions_hint_from_catalog() {
        Spi::run(
            "CREATE TABLE pt (id int, title text, body text, meta jsonb); INSERT INTO pt VALUES (1, 'x', 'a b', '{\"c\": \"a b\"}');
             CREATE INDEX pt_idx ON pt USING bitbm25 (title, body bitbm25_text_ops (k1 = 2)) WITH (b = 0.5) WHERE id > 0;
             CREATE TABLE pj (id int, title text, meta jsonb); INSERT INTO pj VALUES (1, 'x', '{\"c\": \"a b\"}');
             CREATE INDEX pj_idx ON pj USING bitbm25 (title, meta)",
        )
        .unwrap();
        let q = |sql: &str| Spi::get_one::<String>(sql).unwrap().unwrap();
        let (db, system) = (q("SELECT current_database()::text"), q("SELECT system_identifier::text FROM pg_control_system()"));
        let (oid, nsp, ops) = (q("SELECT 'pt_idx'::regclass::oid::text"), q("SELECT quote_ident(relnamespace::regnamespace::text) FROM pg_class WHERE relname = 'pt'"), q("SELECT quote_ident(n.nspname) FROM pg_opclass o JOIN pg_namespace n ON n.oid = o.opcnamespace WHERE opcname = 'bitbm25_text_ops'"));
        let f = fields("SELECT * FROM pt WHERE id > 0 AND body ==> '\"a b\"'");
        assert_eq!(f[0], "55000", "{f:?}");
        let want = format!("CREATE INDEX CONCURRENTLY pt_idx_positions_{oid} ON {nsp}.pt USING bitbm25 (title {ops}.bitbm25_text_ops, body {ops}.bitbm25_text_ops (k1 = '2', positions = 'true')) WITH (b = '0.5', retired = 'true') WHERE (id > 0); DO $swap$");
        // first the check of the database, the cluster and the old index, then the CREATE
        assert!(f[3].starts_with(&format!("DO $swap$ DECLARE old_idx oid := {oid}; differs text; BEGIN IF pg_catalog.current_database() <> '{db}' OR (SELECT system_identifier FROM pg_catalog.pg_control_system()) <> {system} THEN")), "{}", f[3]);
        assert!(f[3].contains(&format!("END $swap$; {want}")), "{}\n{want}", f[3]);
        assert!(f[3].contains(&format!("DO $swap$ DECLARE old_idx oid := {oid}; new_idx regclass := pg_catalog.to_regclass('{nsp}.pt_idx_positions_{oid}');")), "{}", f[3]);
        assert!(f[3].ends_with(&format!("DROP INDEX CONCURRENTLY IF EXISTS {nsp}.pt_idx_retired_{oid}; -- a copy of the index with positions on this field, built beside it and swapped in; run it as one file: env -u PGSERVICE -u PGHOSTADDR psql -X -v ON_ERROR_STOP=1 -d '<connection string of the writable primary>' -f <file>.  See bitbm25 error phrase-needs-positions.")), "{}", f[3]);
        let f = fields("SELECT * FROM pj WHERE meta->>'c' ==> '\"a b\"'");
        assert_eq!(f[0], "55000", "{f:?}");
        assert!(f[3].contains(&format!("(title {ops}.bitbm25_text_ops (positions = 'false'), meta {ops}.bitbm25_json_ops) WITH (positions = 'true', retired = 'true');")), "{}", f[3]);
        Spi::run(
            "CREATE TABLE pp (id int, body text) PARTITION BY RANGE (id); CREATE TABLE pp1 PARTITION OF pp FOR VALUES FROM (0) TO (100);
             INSERT INTO pp VALUES (1, 'a b'); CREATE INDEX pp_idx ON pp USING bitbm25 (body)",
        )
        .unwrap();
        let f = fields("SELECT * FROM pp1 WHERE body ==> '\"a b\"'");
        assert!(f[3].starts_with(&format!("This index is on a partition, so it can't be swapped alone: build the partitioned index {nsp}.pp_idx again with positions = true on this field.")), "{}", f[3]);
    }

    /// Every line of t/lead_queries.txt on our side (t/030 compares with Lead, which isn't here):
    /// on the four tables t/030 builds, a `same` line answers, a `superset` line answers as its
    /// equivalent does, `refused` lines are tinql-unsupported-construct and `error` lines fail.
    /// The Lead tests' corpus as `docs` (the analysis fixtures' lines, then 2,000 oracle::corpus
    /// rows) and `pg_temp.digest(table, query)`: the rows' count and digest, or the error's
    /// SQLSTATE and HINT.
    fn manifest_corpus() {
        let corpus = include_str!("../../fixtures/tin-analysis/corpus.txt");
        let rows: Vec<String> = corpus.lines().enumerate().map(|(i, l)| format!("({}, {})", i + 1, pgrx::spi::quote_literal(l))).collect();
        Spi::run(&format!(
            "CREATE TABLE docs (id int, body text); INSERT INTO docs VALUES {};
             INSERT INTO docs SELECT 1000 + n, t FROM bitbm25.test_corpus(2000, 41, 40) WITH ORDINALITY AS c(t, n);
             CREATE FUNCTION pg_temp.digest(t text, q text) RETURNS text LANGUAGE plpgsql AS $f$
             DECLARE r text; s text; m text;
             BEGIN
               EXECUTE format($q$SELECT count(*) || ' rows ' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM %I WHERE body ==> %L$q$, t, q) INTO r;
               RETURN r;
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = PG_EXCEPTION_HINT;
               RETURN 'error ' || s || ' ' || m;
             END $f$",
            rows.join(", ")
        ))
        .unwrap();
    }

    fn digest(t: &str, q: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT pg_temp.digest({}, {})", pgrx::spi::quote_literal(t), pgrx::spi::quote_literal(q))).unwrap().unwrap()
    }

    #[pg_test]
    fn lead_manifest_here() {
        manifest_corpus();
        Spi::run(
            "CREATE TABLE docs_ws AS SELECT * FROM docs; CREATE TABLE docs_pre AS SELECT * FROM docs; CREATE TABLE docs_col AS SELECT * FROM docs;
             CREATE INDEX docs_idx ON docs USING bitbm25 (body) WITH (positions = true);
             CREATE INDEX docs_ws_idx ON docs_ws USING bitbm25 (body) WITH (tokenizer = 'whitespace', positions = true);
             CREATE INDEX docs_pre_idx ON docs_pre USING bitbm25 (body) WITH (positions = true, position_gaps = 'preserve');
             CREATE INDEX docs_col_idx ON docs_col USING bitbm25 (body) WITH (positions = true, position_gaps = 'collapse');
             SET bitbm25.fuzzy_transposition_cost = 2;",
        )
        .unwrap();
        let (mut seen, mut matched, mut runs) = (std::collections::BTreeMap::<&str, usize>::new(), 0, 0);
        for line in include_str!("../t/lead_queries.txt").lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let mut f = line.split('\t');
            let (kind, q) = (f.next().unwrap(), f.next().unwrap());
            let rest: Vec<&str> = f.collect();
            let only = rest.iter().find_map(|r| r.strip_prefix("only="));
            let equivalent = rest.iter().find(|r| !r.starts_with("only="));
            for table in ["docs", "docs_ws", "docs_pre", "docs_col"].into_iter().filter(|t| only.is_none_or(|o| o.split(',').any(|x| x == *t))) {
                let got = digest(table, q);
                match kind {
                    "same" => {
                        assert!(!got.starts_with("error"), "{table}: {q}: {got}");
                        matched += !got.starts_with("0 rows") as usize;
                        runs += 1;
                    }
                    "superset" => {
                        assert!(!got.starts_with("error"), "{table}: {q}: {got}");
                        assert_eq!(got, digest(table, equivalent.expect("an equivalent")), "{table}: {q} as {equivalent:?}");
                    }
                    "refused" => assert!(got.ends_with("See bitbm25 error tinql-unsupported-construct."), "{table}: {q}: {got}"),
                    "error" => assert!(got.starts_with("error"), "{table}: {q}: {got}"),
                    // a documented difference from Lead (t/030 notes Lead's rows): ours answers
                    "differs" => assert!(!got.starts_with("error"), "{table}: {q}: {got}"),
                    other => panic!("unknown kind {other}"),
                }
            }
            *seen.entry(kind).or_default() += 1;
        }
        // query shape (piece 3): boosts and AT LEAST moved from refused to same, error and superset
        assert!(seen["same"] >= 132 && seen["superset"] >= 5 && !seen.contains_key("refused") && seen["error"] >= 10 && seen["differs"] >= 4, "{seen:?}");
        assert!(matched > runs / 2, "most same lines match rows: {matched} of {runs} runs");
    }

    /// Every line of t/lead_analysis_queries.txt on our side (t/031 compares with Lead, which isn't
    /// here), under t/031's 16 option sets: a `same` line answers, a `refused` one is
    /// tinql-unsupported-construct.
    #[pg_test]
    fn lead_analysis_manifest_here() {
        manifest_corpus();
        let mut sets = Vec::new();
        for long in ["truncate", "discard"] {
            for graphemes in ["retain", "discard"] {
                for max in [4, 7] {
                    for gaps in ["collapse", "preserve"] {
                        let t = format!("a_{long}_{graphemes}_{max}_{gaps}");
                        Spi::run(&format!("CREATE TABLE {t} AS SELECT * FROM docs; CREATE INDEX ON {t} USING bitbm25 (body) WITH (long_tokens = '{long}', graphemes = '{graphemes}', max_token_bytes = {max}, position_gaps = '{gaps}', positions = true)")).unwrap();
                        sets.push(t);
                    }
                }
            }
        }
        let (mut runs, mut matched) = (0, 0);
        for line in include_str!("../t/lead_analysis_queries.txt").lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let (kind, q) = line.split_once('\t').unwrap();
            for t in &sets {
                let got = digest(t, q);
                match kind {
                    "same" => {
                        assert!(!got.starts_with("error"), "{t}: {q}: {got}");
                        matched += !got.starts_with("0 rows") as usize;
                        runs += 1;
                    }
                    "refused" => assert!(got.ends_with("See bitbm25 error tinql-unsupported-construct."), "{t}: {q}: {got}"),
                    other => panic!("unknown kind {other}"),
                }
            }
        }
        assert!(runs >= 300 && matched > 0, "{matched} of {runs} runs match rows");
    }
}
