//! Tests of a `==>` whose document no scan of its query level returns (`scan::elsewhere`): it answers as
//! the index that reads the document does, or stays an error where the statement doesn't say which one
//! that is. The reference is `outside_tests`' own: the ids that `WHERE body ==> q` returns.

#[pgrx::pg_schema]
mod tests {
    use crate::outside_tests::tests::{both, changed, equal_the_reference, outcome, p_table, plan, rows, t_table, verbose};
    use pgrx::prelude::*;

    const NONE: &str = "0A000 ==> has no bitbm25 index to read its left side with";

    /// A row of a query around the one that holds the `==>`, however deep and wherever it stands.
    #[pg_test]
    fn outer_rows_equal_the_index() {
        t_table();
        equal_the_reference(
            "match_bound(",
            &[
                "SELECT t.id, (SELECT {t.m}) FROM t ORDER BY id",
                "SELECT t.id, (SELECT count(*) FROM o WHERE o.id < 10 AND {t.m}) FROM t ORDER BY id",
                "SELECT t.id, (SELECT count(*) FROM generate_series(1, 3) g WHERE {t.m}) FROM t ORDER BY id",
                "SELECT t.id, (SELECT count(*) FILTER (WHERE {t.m} AND o.id > 0) || ' ' || bool_or({t.m} OR o.id > 100) FROM o WHERE o.id < 10) FROM t ORDER BY id",
                "SELECT t.id, EXISTS (SELECT 1 FROM o WHERE o.id < 10 AND {t.m}) FROM t ORDER BY id",
                "SELECT t.id FROM t WHERE k = 1 OR EXISTS (SELECT 1 FROM o WHERE o.id = t.id % 50 AND {t.m}) ORDER BY id",
                "SELECT t.id FROM t WHERE (SELECT NOT {t.m} FROM flags) ORDER BY id",
                "SELECT t.id FROM t ORDER BY (SELECT {t.m} FROM flags) DESC NULLS LAST, id",
                "SELECT count(*) FILTER (WHERE (SELECT {t.m} FROM flags)) FROM t",
                "SELECT t.id, s.n FROM t, LATERAL (SELECT count(*) AS n FROM o WHERE o.id < 10 AND {t.m}) s ORDER BY t.id",
                "SELECT t.id, s.id FROM t, LATERAL (SELECT o.id FROM o WHERE {t.m} ORDER BY o.id LIMIT 2) s ORDER BY 1, 2",
                "SELECT t.id, s.m FROM t LEFT JOIN LATERAL (SELECT {t.m} AS m FROM o LIMIT 1) s ON true ORDER BY t.id",
                "SELECT o.id, (SELECT {t.m} FROM flags) FROM o LEFT JOIN t ON t.id = o.id ORDER BY o.id",
                "SELECT o.id, (SELECT {s.m} FROM flags) FROM o LEFT JOIN (SELECT id, body FROM t) s ON s.id = o.id ORDER BY o.id",
                // two levels up, through a CTE, and in a level of its own table
                "SELECT t.id, (SELECT count(*) FROM o WHERE o.id < 0 AND (SELECT bool_or({t.m} AND f) FROM flags WHERE f OR o.id > 0)) FROM t ORDER BY id",
                "SELECT t.id, (WITH c AS MATERIALIZED (SELECT {t.m} AS m FROM flags) SELECT m FROM c) FROM t ORDER BY id",
                "SELECT t.id, (SELECT count(*) FROM t x WHERE x.id < 5 AND ({t.m} OR {x.m})) FROM t WHERE t.id < 500 ORDER BY t.id",
                "SELECT t.id, (SELECT {t.m} UNION SELECT NOT {t.m} ORDER BY 1 LIMIT 1) FROM t WHERE t.id < 500 ORDER BY t.id",
                "SELECT k, max(id), (SELECT string_agg(({t.m})::text, ',' ORDER BY t.id) FROM t WHERE t.k = x.k AND t.id < 100) FROM t x GROUP BY k ORDER BY k",
            ],
        );
        // the level's own table is still searched by its index
        let sql = "SELECT count(*) FROM t WHERE t.id < 9 AND (SELECT count(*) FROM t x WHERE x.body ==> 'w1' AND t.body ==> 'w2') > 0";
        assert!(plan("COSTS OFF", sql).contains("Custom Scan (bitbm25"), "{}", plan("COSTS OFF", sql));
        assert_eq!(rows(sql), rows("SELECT count(*) FROM t WHERE t.id < 9 AND body ==> 'w2'"));
        // a group's own column
        let grouped = "SELECT count(*) FROM (SELECT (SELECT t.body ==> 'w1') AS m FROM t GROUP BY body) s WHERE m";
        assert_eq!(rows(grouped), rows("SELECT count(DISTINCT body) FROM t WHERE body ==> 'w1'"));
        // rows that a statement writes
        let hits = rows("SELECT id FROM t WHERE body ==> 'w1' AND id < 200 ORDER BY id");
        Spi::run("UPDATE t SET flag = (SELECT t.body ==> 'w1' FROM flags) WHERE id < 200").unwrap();
        assert_eq!(rows("SELECT id FROM t WHERE flag ORDER BY id"), hits);
        Spi::run("UPDATE t SET flag = NULL; MERGE INTO t USING flags ON t.id < 200 WHEN MATCHED AND (SELECT t.body ==> 'w1' FROM flags) THEN UPDATE SET flag = (SELECT t.body ==> 'w1' FROM flags x)").unwrap();
        assert_eq!(rows("SELECT id FROM t WHERE flag ORDER BY id"), hits, "MERGE");
    }

    /// Queries that are stored in a table, for each row of the documents': the pairs that a scan of the
    /// index finds for each query, under custom and generic plans.
    #[pg_test]
    fn stored_queries_equal_the_index() {
        t_table();
        Spi::run(
            "CREATE TABLE alerts (id int PRIMARY KEY, q text); INSERT INTO alerts VALUES (1, 'w1'), (2, 'w2 AND w3'), (3, 'w5 AND NOT w12'), (4, NULL), (5, 'nosuch'), (6, 'W2* OR w0');
             CREATE TABLE pairs AS SELECT a.id AS alert, x.id FROM alerts a, LATERAL (SELECT id FROM t WHERE body ==> a.q OFFSET 0) x; ANALYZE alerts, pairs",
        )
        .unwrap();
        assert_eq!(rows("SELECT count(DISTINCT alert) FROM pairs"), ["(4)"]);
        for (got, want) in [
            ("SELECT t.id, (SELECT array_agg(a.id ORDER BY a.id) FROM alerts a WHERE t.body ==> a.q) FROM t ORDER BY id", "SELECT t.id, (SELECT array_agg(alert ORDER BY alert) FROM pairs WHERE id = t.id) FROM t ORDER BY id"),
            ("SELECT id FROM t WHERE k < 0 OR EXISTS (SELECT 1 FROM alerts a WHERE t.body ==> a.q) ORDER BY id", "SELECT DISTINCT id FROM pairs ORDER BY id"),
            ("SELECT id FROM t WHERE body IS NOT NULL AND (k < 0 OR NOT EXISTS (SELECT 1 FROM alerts a WHERE t.body ==> a.q AND a.id < 3)) ORDER BY id", "SELECT id FROM t WHERE body IS NOT NULL AND id NOT IN (SELECT id FROM pairs WHERE alert < 3) ORDER BY id"),
            ("SELECT t.id, a.id FROM t, LATERAL (SELECT id FROM alerts WHERE t.body ==> q ORDER BY id LIMIT 1) a ORDER BY 1", "SELECT id, min(alert) FROM pairs GROUP BY id ORDER BY 1"),
        ] {
            assert_eq!(rows(got), rows(want), "{got}\n{}", verbose(got));
        }
        Spi::run("PREPARE s(text) AS SELECT count(*) FROM t WHERE k < 0 OR EXISTS (SELECT 1 FROM alerts WHERE id = 1 AND t.body ==> $1)").unwrap();
        let want: i64 = Spi::get_one("SELECT count(*) FROM t WHERE body ==> 'w2 w3'").unwrap().unwrap();
        for mode in ["force_custom_plan", "force_generic_plan"] {
            Spi::run(&format!("SET plan_cache_mode = {mode}")).unwrap();
            assert_eq!(Spi::get_one::<i64>("EXECUTE s('w2 w3')").unwrap().unwrap(), want, "{mode}");
            assert_eq!(Spi::get_one::<i64>("EXECUTE s(NULL)").unwrap().unwrap(), 0, "{mode}");
        }
    }

    /// Documents that are an expression, an alias, a jsonb path, an array and a varchar.
    #[pg_test]
    fn outer_documents_equal_the_index() {
        Spi::run(
            "CREATE TABLE d (id int PRIMARY KEY, body text, v varchar(60), tags text[], meta jsonb);
             INSERT INTO d SELECT g, CASE WHEN g % 11 > 0 THEN 'Red' || g % 5 || ' blue' || g % 3 END, 'Red' || g % 7, CASE WHEN g % 6 > 0 THEN ARRAY['red' || g % 5, 'x y', NULL] END,
               jsonb_build_object('k', 'red' || g % 4, 'a', jsonb_build_object('b', 'deep' || g % 3)) FROM generate_series(1, 400) g;
             CREATE INDEX d_idx ON d USING bitbm25 (body, v, tags, meta, (lower(body || '!')), (bitbm25.alias(body, 'grams')) bitbm25_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3)) WITH (positions = true); ANALYZE d",
        )
        .unwrap();
        for (doc, q) in [
            ("body", "red1"),
            ("v", "red3"),
            ("tags", "\"red2 x\""),
            ("meta->>'k'", "red2"),
            ("meta->'a'->>'b'", "deep1"),
            ("lower(body || '!')", "red1 blue*"),
            ("bitbm25.alias(body, 'grams')", "lue"),
        ] {
            let hits = rows(&format!("SELECT id FROM d WHERE {doc} ==> '{q}' ORDER BY id"));
            assert!(!hits.is_empty(), "{doc}");
            let sql = format!("SELECT id FROM d WHERE (SELECT bool_or({doc} ==> '{q}' AND g > 0) FROM generate_series(1, 2) g) ORDER BY id");
            assert!(verbose(&sql).contains("match_bound("), "{}", verbose(&sql));
            assert_eq!(rows(&sql), hits, "{doc} ==> {q}");
            assert_eq!(rows(&format!("SELECT id FROM d WHERE (SELECT {doc} ==> '{q}') IS NULL <> ({doc} IS NULL)")), Vec::<String>::new(), "{doc}: NULL where the document is, and only there");
        }
        assert_eq!(outcome("SELECT count(*) FROM d WHERE (SELECT upper(body) ==> 'red1')"), NONE, "an expression that no index holds");
    }

    /// Which index reads an outer row's document: as `outside_tests::the_index_that_reads_the_document`.
    #[pg_test]
    fn the_index_that_reads_an_outer_row() {
        Spi::run("CREATE TABLE c (id int, live boolean, body text); INSERT INTO c VALUES (1, true, 'Alpha,beta'), (2, false, 'beta')").unwrap();
        let all = "SELECT string_agg((SELECT c.body ==> 'beta')::text, ',' ORDER BY id) FROM c";
        assert_eq!(outcome(all), NONE, "no index");
        Spi::run("CREATE INDEX c_live ON c USING bitbm25 (body) WHERE live").unwrap();
        assert_eq!(outcome(all), NONE, "a partial one");
        assert_eq!(outcome(&format!("{all} WHERE live")), "gives true", "a partial one whose predicate WHERE implies");
        // a plan follows its indexes
        Spi::run(&format!("SET plan_cache_mode = force_generic_plan; PREPARE kept AS {all}")).unwrap();
        let kept = "EXECUTE kept";
        assert_eq!(outcome(kept), NONE);
        Spi::run("CREATE INDEX c_all ON c USING bitbm25 (body, id)").unwrap();
        assert_eq!((outcome(all).as_str(), outcome(kept).as_str()), ("gives true,true", "gives true,true"));
        Spi::run("CREATE INDEX c_ws ON c USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert_eq!((outcome(all).as_str(), outcome(kept).as_str()), (NONE, NONE), "two that read it differently");
        Spi::run("ALTER INDEX c_all SET (retired = true)").unwrap();
        assert_eq!((outcome(all).as_str(), outcome(kept).as_str()), ("gives false,true", "gives false,true"), "a retired one");
        Spi::run("ALTER INDEX c_all RESET (retired); DROP INDEX c_ws").unwrap();
        assert_eq!((outcome(all).as_str(), outcome(kept).as_str()), ("gives true,true", "gives true,true"));
        // of two that differ in the positions they keep, the one that has them
        let phrase = all.replace("beta", "\"alpha beta\"");
        assert!(outcome(&phrase).contains("position"), "{}", outcome(&phrase));
        Spi::run("CREATE INDEX c_pos ON c USING bitbm25 (body) WITH (positions = true)").unwrap();
        assert_eq!(outcome(&phrase), "gives true,false");
        Spi::run("DROP INDEX c_pos, c_all").unwrap();
        assert_eq!((outcome(all).as_str(), outcome(kept).as_str()), (NONE, NONE), "none again");
        // an inheritance parent's index says nothing of its children's rows
        Spi::run(
            "CREATE TABLE old (id int, body text); CREATE TABLE young () INHERITS (old); INSERT INTO old VALUES (1, 'x'); CREATE INDEX ON old USING bitbm25 (body); CREATE INDEX ON young USING bitbm25 (body)",
        )
        .unwrap();
        assert_eq!(outcome("SELECT (SELECT old.body ==> 'x') FROM old"), NONE);
        assert_eq!(outcome("SELECT (SELECT old.body ==> 'x') FROM ONLY old"), "gives true");
    }

    /// Over a partitioned table the row's own partition's index reads it, which its `tableoid` names.
    #[pg_test]
    fn outer_rows_of_partitions() {
        p_table();
        equal_the_reference(
            "match_bound_part(",
            &[
                "SELECT p.id, (SELECT {p.m}) FROM p ORDER BY id",
                "SELECT p.id FROM p WHERE (SELECT count(*) FROM generate_series(1, 2) WHERE {p.m}) = 2 ORDER BY id",
                "SELECT o.id, (SELECT {p.m} FROM hits LIMIT 1) FROM o LEFT JOIN p ON p.id = o.id ORDER BY o.id",
                "SELECT p.id, s.n FROM p, LATERAL (SELECT count(*) AS n FROM o WHERE o.id < 10 AND {p.m}) s WHERE p.id > 900 ORDER BY p.id",
                "SELECT p.id, (SELECT (SELECT {p.m} FROM hits LIMIT 1) FROM hits LIMIT 1) FROM p ORDER BY id",
                // (a LATERAL subquery that is itself in one that Postgres pulls up, and on a side that can be NULL)
                "SELECT x.id, x.n FROM (SELECT p.id, s.n FROM p, LATERAL (SELECT count(*) AS n FROM o WHERE o.id < 10 AND {p.m}) s) x ORDER BY x.id",
                "SELECT o.id, x.n FROM o LEFT JOIN (SELECT p.id, s.n FROM p, LATERAL (SELECT {p.m} AS n FROM hits LIMIT 1) s) x ON x.id = o.id ORDER BY o.id",
                // the rows of a query that groups them, not its groups
                "SELECT k, count(*) FROM p WHERE (SELECT {p.m} FROM hits LIMIT 1) GROUP BY k ORDER BY k",
                "SELECT k, count(*) FILTER (WHERE (SELECT {p.m} FROM hits LIMIT 1)) FROM p GROUP BY k HAVING count(*) > 0 ORDER BY k",
            ],
        );
        let hits = rows("SELECT id FROM p WHERE body ==> 'w1' AND id BETWEEN 990 AND 1010 ORDER BY id");
        Spi::run("CREATE TEMP TABLE seen AS SELECT 0 AS id; WITH w AS (UPDATE p SET k = k WHERE id BETWEEN 990 AND 1010 RETURNING id, (SELECT p.body ==> 'w1') AS m) INSERT INTO seen SELECT id FROM w WHERE m").unwrap();
        assert_eq!(rows("SELECT id FROM seen WHERE id > 0 ORDER BY id"), hits);
        // a group's text may be that of rows in several partitions, which read it differently
        assert_eq!(outcome("SELECT (SELECT p.body ==> 'w1') FROM p GROUP BY body"), NONE);
    }

    /// Postgres plans an EXISTS a second time as a hashed ANY, and simplifies its WHERE under the query
    /// around it, where a Var's number and level name another table: no document is read by that one's
    /// index. In each statement every table is its query's first, and `body` its second column.
    #[pg_test]
    fn an_exists_reads_its_own_tables() {
        Spi::run(
            "CREATE TABLE raw (id int, body text); INSERT INTO raw VALUES (1, 'Alpha,beta'); CREATE INDEX ON raw USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve');
             CREATE TABLE d (id int, body text); INSERT INTO d SELECT g, CASE WHEN g % 2 = 1 THEN 'Alpha,beta' ELSE 'gamma' END FROM generate_series(1, 3000) g; CREATE INDEX ON d USING bitbm25 (body);
             CREATE TABLE f (id int, body text, word text); INSERT INTO f SELECT g, '', CASE WHEN g < 3000 THEN 'word' || g ELSE 'yes' END FROM generate_series(1, 3000) g; ANALYZE raw, d, f",
        )
        .unwrap();
        assert_eq!(rows("SELECT count(*) FROM raw WHERE body ==> 'alpha'"), ["(0)"]);
        // (each run as it stands: a query around it would give its tables other numbers)
        let hashed = |sql: &str| assert!(verbose(sql).contains("hashed SubPlan"), "{}", verbose(sql));
        // an operand of the comparison that is hashed: moved out of the EXISTS
        let moved = "SELECT (SELECT count(*) FROM d WHERE id > 0 AND (d.id < 0 OR EXISTS (SELECT 1 FROM f WHERE f.word = CASE WHEN d.body ==> 'alpha' THEN 'yes' END))) FROM raw";
        hashed(moved);
        assert_eq!(outcome(moved), "gives 1500");
        let selected = "SELECT (SELECT count(*) FILTER (WHERE EXISTS (SELECT 1 FROM f WHERE f.word = CASE WHEN d.body ==> 'alpha' THEN 'yes' END)) FROM d) FROM raw";
        hashed(selected);
        assert_eq!(outcome(selected), "gives 1500");
        // (the same, once an SQL function is inlined)
        Spi::run("CREATE FUNCTION alpha(body text) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 ==> 'alpha' $$").unwrap();
        assert_eq!(outcome(&selected.replace("d.body ==> 'alpha'", "alpha(d.body)")), "gives 1500");
        // (and where the comparison itself is in an SQL function, or the `==>` in an SQL operator)
        Spi::run(
            "CREATE FUNCTION yes_if(word text, body text) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 = CASE WHEN $2 ==> 'alpha' THEN 'yes' END $$;
             CREATE FUNCTION finds(body text, word text) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 ==> 'alpha' $$; CREATE OPERATOR ~>> (LEFTARG = text, RIGHTARG = text, FUNCTION = finds)",
        )
        .unwrap();
        for (from, to) in [("f.word = CASE WHEN d.body ==> 'alpha' THEN 'yes' END", "yes_if(f.word, d.body)"), ("d.body ==> 'alpha'", "d.body ~>> 'alpha'")] {
            for sql in [moved, selected] {
                let sql = sql.replace(from, to);
                hashed(&sql);
                assert_eq!(outcome(&sql), "gives 1500", "{sql}");
            }
        }
        // a function in FROM of a subquery that is pulled up is simplified a level off: right, or an error
        let pulled = outcome("SELECT (SELECT (SELECT count(*) FROM (SELECT u FROM unnest(ARRAY[d.body ==> 'alpha']) u) s WHERE u) FROM d WHERE d.id = 1) FROM raw");
        assert!(pulled == "gives 1" || pulled.contains("no bitbm25 index"), "{pulled}");
        // a clause that stays in it, on a row two levels up
        let stays = "SELECT (SELECT (SELECT count(*) FROM f x WHERE EXISTS (SELECT 1 FROM f WHERE f.id = x.id AND d.body ==> 'alpha') OR x.id < 0) FROM d WHERE d.id = 1) FROM raw";
        hashed(stays);
        assert_eq!(outcome(stays), "gives 3000");
    }

    /// The row that an INSERT writes, in RETURNING and ON CONFLICT DO UPDATE: on u1 as `==>`, on u2 as the
    /// reference; both end alike.
    #[pg_test]
    fn inserted_rows_equal_the_index() {
        t_table();
        Spi::run("CREATE TABLE u1 (LIKE t INCLUDING ALL); CREATE TABLE u2 (LIKE t INCLUDING ALL)").unwrap();
        for sql in [
            "INSERT INTO {t} SELECT * FROM t WHERE id <= 400 RETURNING id, {m}, NOT {m}, CASE WHEN {m} THEN k END",
            "INSERT INTO {t} (body, id) SELECT body, id FROM t WHERE id BETWEEN 401 AND 500 RETURNING (SELECT {t.m} FROM flags), (SELECT count(*) FROM o WHERE o.id < 10 AND {t.m}), id",
            "INSERT INTO {t} SELECT id, k + 1, body FROM t WHERE id BETWEEN 300 AND 700 ON CONFLICT (id) DO UPDATE SET k = excluded.k, flag = {excluded.m} WHERE {t.m} RETURNING id, k, flag, {m}",
            "INSERT INTO {t} SELECT id, -1, body FROM t WHERE id < 300 ON CONFLICT (id) DO UPDATE SET k = (SELECT count(*) FROM o WHERE o.id < 10 AND {excluded.m}) WHERE NOT {excluded.m} OR {t.m} RETURNING id, k, {m}",
        ] {
            let run = |t: &str| {
                let (got, want) = both(&sql.replace("{t.m}", &format!("{{{t}.m}}")).replace("{t}", t));
                changed(if t == "u1" { &got } else { &want })
            };
            let got = run("u1");
            assert_eq!(got, run("u2"), "{sql}");
            assert!(!got.is_empty(), "{sql}");
            assert_eq!(rows("SELECT * FROM u1 ORDER BY id"), rows("SELECT * FROM u2 ORDER BY id"), "{sql}");
        }
        // each version's own text
        Spi::run("CREATE TABLE v (id int PRIMARY KEY, body text, was boolean, now boolean); CREATE INDEX ON v USING bitbm25 (body, (lower(body || '!'))); INSERT INTO v VALUES (1, 'old one')").unwrap();
        let meet = "INSERT INTO v VALUES (1, 'new two') ON CONFLICT (id) DO UPDATE SET body = excluded.body, was = v.body ==> 'one', now = excluded.body ==> 'one'";
        assert_eq!(changed(&format!("{meet} RETURNING was, now, body ==> 'two', lower(body || '!') ==> 'two'")), ["(t,f,t,t)"]);
        #[cfg(feature = "pg18")]
        assert_eq!(changed("INSERT INTO v VALUES (1, 'third'), (2, 'other') ON CONFLICT (id) DO UPDATE SET body = excluded.body RETURNING id, old.body ==> 'two', new.body ==> 'third', lower(old.body || '!') ==> 'two', (SELECT old.body ==> 'two')"), ["(1,t,t,t,t)", "(2,,f,,)"]);
        // a query's own rows beside it
        assert_eq!(changed("INSERT INTO v SELECT 10 + x.id, x.body FROM (SELECT id, body FROM t WHERE body ==> 'w1' ORDER BY id LIMIT 2) x RETURNING id, body ==> 'w1'"), ["(11,t)", "(21,t)"]);
    }

    /// A policy's and a view's checks of the row that an INSERT makes, and of the one it meets.
    #[pg_test]
    fn checks_of_inserted_rows() {
        Spi::run(
            "CREATE TABLE sec (id int PRIMARY KEY, body text); INSERT INTO sec VALUES (1, 'open one'), (2, 'shut two'); CREATE INDEX ON sec USING bitbm25 (body);
             CREATE VIEW open_sec AS SELECT * FROM sec WHERE body ==> 'open' WITH CHECK OPTION;
             ALTER TABLE sec ENABLE ROW LEVEL SECURITY; CREATE POLICY see ON sec FOR SELECT USING (true);
             CREATE POLICY add ON sec FOR INSERT WITH CHECK (body ==> 'open'); CREATE POLICY keep ON sec FOR UPDATE USING (body ==> 'open OR ajar') WITH CHECK (body ==> 'open');
             CREATE TABLE secp (id int, body text) PARTITION BY RANGE (id); CREATE TABLE secp1 PARTITION OF secp FOR VALUES FROM (0) TO (10); CREATE TABLE secp2 PARTITION OF secp FOR VALUES FROM (10) TO (20);
             CREATE INDEX secp_idx ON ONLY secp USING bitbm25 (body); CREATE INDEX secp1_i ON secp1 USING bitbm25 (body); CREATE INDEX secp2_i ON secp2 USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve');
             ALTER INDEX secp_idx ATTACH PARTITION secp1_i; ALTER INDEX secp_idx ATTACH PARTITION secp2_i;
             ALTER TABLE secp ENABLE ROW LEVEL SECURITY; CREATE POLICY see ON secp FOR SELECT USING (true); CREATE POLICY add ON secp FOR INSERT WITH CHECK (body ==> 'open');
             CREATE ROLE clerk; GRANT SELECT, INSERT, UPDATE ON sec, secp TO clerk; SET ROLE clerk",
        )
        .unwrap();
        let results = [
            "INSERT INTO sec VALUES (3, 'open three') RETURNING id",
            "INSERT INTO sec VALUES (4, 'closed four') RETURNING id",
            "INSERT INTO sec VALUES (1, 'open again') ON CONFLICT (id) DO UPDATE SET body = excluded.body RETURNING body",
            "INSERT INTO sec VALUES (1, 'open again') ON CONFLICT (id) DO UPDATE SET body = 'closed' RETURNING body",
            "INSERT INTO sec VALUES (2, 'open again') ON CONFLICT (id) DO UPDATE SET body = excluded.body RETURNING body",
            // (one text, which the row's own partition's index reads)
            "INSERT INTO secp VALUES (1, 'Open,one') RETURNING id",
            "INSERT INTO secp VALUES (11, 'Open,one') RETURNING id",
            "INSERT INTO secp VALUES (11, 'open one') RETURNING id",
        ]
        .map(outcome);
        Spi::run("RESET ROLE").unwrap();
        const REFUSED: &str = "42501 new row violates row-level security policy";
        assert_eq!((results[0].as_str(), results[2].as_str()), ("gives 3", "gives open again"));
        assert!(results[1].starts_with(REFUSED) && results[3].starts_with(REFUSED) && results[4].starts_with("42501"), "{results:?}");
        assert!(results[5] == "gives 1" && results[6].starts_with(REFUSED) && results[7] == "gives 11", "{results:?}");
        assert_eq!(rows("SELECT * FROM sec ORDER BY id"), ["(1,\"open again\")", "(2,\"shut two\")", "(3,\"open three\")"]);
        assert_eq!(outcome("INSERT INTO open_sec VALUES (5, 'open five') RETURNING id"), "gives 5");
        assert!(outcome("INSERT INTO open_sec VALUES (6, 'closed') RETURNING id").starts_with("44000"));
    }

    /// A row inserted into a partitioned table is read by the index of the partition it goes to, and
    /// `excluded` by that of the row it met.
    #[pg_test]
    fn inserted_rows_of_partitions() {
        p_table();
        Spi::run("CREATE UNIQUE INDEX ON p (id); CREATE TABLE copy AS SELECT * FROM p; TRUNCATE p").unwrap();
        for sql in [
            "INSERT INTO p SELECT * FROM copy RETURNING id, {m}, (SELECT {p.m} FROM hits LIMIT 1)",
            "INSERT INTO p SELECT * FROM copy ON CONFLICT (id) DO UPDATE SET flag = {excluded.m} WHERE NOT {p.m} OR {excluded.m} RETURNING id, flag, {m}",
        ] {
            let (got, want) = both(sql);
            Spi::run("CREATE TABLE before AS SELECT * FROM p").unwrap();
            let got = changed(&got);
            Spi::run("TRUNCATE p; INSERT INTO p SELECT * FROM before; DROP TABLE before").unwrap();
            assert_eq!(got, changed(&want), "{sql}");
            assert!(got.len() > 1000, "{sql}");
        }
        // one text, read by two partitions' indexes
        assert_eq!(changed("INSERT INTO p (id, body) VALUES (-1, 'W1, x'), (1999000, 'W1, x') RETURNING id, body ==> 'w1'"), ["(-1,t)", "(1999000,t)"]);
        Spi::run("DELETE FROM p WHERE id = 1500").unwrap();
        assert_eq!(changed("INSERT INTO p (id, body) VALUES (1500, 'W1, x') RETURNING body ==> 'w1', body ==> 'W1,'"), ["(f,t)"]);
    }

    /// Which index reads an inserted row: no WHERE implies a partial one's predicate; of two that read
    /// it differently, none.
    #[pg_test]
    fn the_index_that_reads_an_inserted_row() {
        Spi::run("CREATE TABLE c (id int, body text); CREATE INDEX c_some ON c USING bitbm25 (body) WHERE id > 0").unwrap();
        let sql = "INSERT INTO c VALUES (1, 'Alpha,beta') RETURNING body ==> 'beta'";
        assert_eq!(outcome(sql), NONE);
        Spi::run(&format!("SET plan_cache_mode = force_generic_plan; PREPARE kept AS {sql}; CREATE INDEX c_all ON c USING bitbm25 (body)")).unwrap();
        let both = || (outcome(sql), outcome("EXECUTE kept"));
        let twice = |s: &str| (s.to_string(), s.to_string());
        assert_eq!(both(), twice("gives true"));
        Spi::run("CREATE INDEX c_ws ON c USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert_eq!(both(), twice(NONE));
        Spi::run("ALTER INDEX c_all SET (retired = true)").unwrap();
        assert_eq!(both(), twice("gives false"));
        Spi::run("DROP INDEX c_ws").unwrap();
        assert_eq!(both(), twice(NONE));
        assert_eq!(rows("SELECT count(*) FROM c"), ["(4)"], "a row whose match can't be told isn't written");
        // (its own table's `==>` in an EXISTS that Postgres plans a second time)
        Spi::run("DROP INDEX c_all; CREATE INDEX ON c USING bitbm25 (body) WITH (tokenizer = 'whitespace'); CREATE TABLE d (id int, body text); INSERT INTO d SELECT g, 'Alpha,beta' FROM generate_series(1, 3000) g; CREATE INDEX ON d USING bitbm25 (body); ANALYZE d").unwrap();
        let sql = "INSERT INTO c SELECT g, 'x' FROM generate_series(1, 3000) g RETURNING EXISTS (SELECT 1 FROM d WHERE d.id = c.id AND d.body ==> 'beta') AS found";
        assert!(verbose(sql).contains("hashed SubPlan"), "{}", verbose(sql));
        Spi::run(&format!("CREATE TEMP TABLE seen (found boolean); WITH w AS ({sql}) INSERT INTO seen SELECT * FROM w")).unwrap();
        assert_eq!(rows("SELECT found, count(*) FROM seen GROUP BY 1"), ["(t,3000)"]);
    }

    /// The output of a subquery or CTE that Postgres plans on its own, whose column is plainly a table's:
    /// in WHERE, where each row is tested, and outside.
    #[pg_test]
    fn outputs_of_subqueries_equal_the_index() {
        t_table();
        let s = "(SELECT id, k, body FROM t ORDER BY id LIMIT 800) s";
        equal_the_reference(
            "match_bound(",
            &[
                &format!("SELECT s.id, {{s.m}} FROM {s} ORDER BY id"),
                &format!("SELECT s.id FROM {s} WHERE {{s.m}} ORDER BY id"),
                &format!("SELECT s.id FROM {s} WHERE NOT {{s.m}} AND s.k = 2 OR {{s.m}} IS NULL ORDER BY id"),
                &format!("SELECT s.id FROM {s} ORDER BY {{s.m}} DESC NULLS LAST, id LIMIT 300"),
                &format!("SELECT {{s.m}}, count(*) FROM {s} GROUP BY {{s.m}} ORDER BY 1"),
                &format!("SELECT DISTINCT {{s.m}}, k FROM {s} ORDER BY 1, 2"),
                &format!("SELECT k, count(*) FILTER (WHERE {{s.m}}) FROM {s} GROUP BY k HAVING bool_or({{s.m}}) ORDER BY k"),
                &format!("SELECT s.id, (SELECT {{s.m}} FROM flags) FROM {s} ORDER BY id"),
                &format!("SELECT o.id, {{s.m}} FROM o LEFT JOIN {s} ON s.id = o.id ORDER BY o.id"),
                &format!("SELECT o.id, s.id FROM o JOIN {s} ON s.id = o.id AND ({{s.m}} OR o.q = 'w3') ORDER BY o.id"),
                "SELECT s.id, {s.m} FROM (SELECT min(id) AS id, body FROM t GROUP BY body) s ORDER BY id",
                "SELECT s.id, {s.m} FROM (SELECT DISTINCT id, body FROM t) s ORDER BY id",
                "SELECT s.id FROM (SELECT DISTINCT ON (k) id, body FROM t ORDER BY k, id DESC) s WHERE {s.m} ORDER BY id",
                "SELECT s.id FROM (SELECT id, body, row_number() OVER (ORDER BY id) AS n FROM t) s WHERE {s.m} AND n < 300 ORDER BY id",
                "SELECT s.id, {s.m} FROM (SELECT t.id, t.body, o.q FROM o JOIN t USING (id) ORDER BY 1 LIMIT 50) s ORDER BY id",
                "SELECT s.id, {s.m} FROM (SELECT o.id, t.body FROM o LEFT JOIN t USING (id) WHERE t.id IS NOT NULL ORDER BY 1 LIMIT 50) s ORDER BY id",
                // one in another, and through a view that isn't flattened
                "SELECT s.id FROM (SELECT * FROM (SELECT id, body AS body, k FROM t ORDER BY id DESC LIMIT 400) x ORDER BY k, id LIMIT 200) s WHERE {s.m} ORDER BY id",
                "WITH s AS MATERIALIZED (SELECT id, body FROM t) SELECT s.id, {s.m} FROM s ORDER BY id",
                "WITH s AS MATERIALIZED (SELECT id, body FROM t) SELECT s.id FROM s WHERE {s.m} ORDER BY id",
                "WITH s AS (SELECT id, body FROM t WHERE k < 4), s2 AS (SELECT * FROM s OFFSET 0) SELECT s.id FROM s2 s, s y WHERE y.id = s.id AND {s.m} ORDER BY id",
                "SELECT o.id, (WITH s AS MATERIALIZED (SELECT id, body FROM t WHERE t.id = o.id) SELECT {s.m} FROM s) FROM o ORDER BY id",
                "SELECT o.id, x.m FROM o, LATERAL (SELECT {s.m} AS m FROM (SELECT id, body FROM t WHERE t.id = o.id LIMIT 1) s) x ORDER BY o.id",
            ],
        );
        Spi::run("CREATE VIEW fenced WITH (security_barrier) AS SELECT id, body FROM t WHERE k < 5").unwrap();
        equal_the_reference("match_bound(", &["SELECT s.id, {s.m} FROM fenced s ORDER BY id", "SELECT s.id FROM fenced s WHERE {s.m} ORDER BY id"]);
        // rows that a statement writes from one
        let want = rows("SELECT id FROM t WHERE body ==> 'w1' AND id <= 100 ORDER BY id");
        Spi::run("CREATE TABLE written AS SELECT id, body ==> 'w1' AS m FROM (SELECT id, body FROM t ORDER BY id LIMIT 100) s").unwrap();
        assert_eq!(rows("SELECT id FROM written WHERE m ORDER BY id"), want);
        // of a query and of a parameter
        Spi::run("PREPARE s(text) AS SELECT count(*) FROM (SELECT body FROM t ORDER BY id LIMIT 100) s WHERE body ==> $1").unwrap();
        for mode in ["force_custom_plan", "force_generic_plan"] {
            Spi::run(&format!("SET plan_cache_mode = {mode}")).unwrap();
            assert_eq!(Spi::get_one::<i64>("EXECUTE s('w1')").unwrap().unwrap(), want.len() as i64, "{mode}");
        }
        assert_eq!(rows("SELECT count(*) FROM (SELECT id, body FROM t ORDER BY id LIMIT 200) s JOIN o ON s.body ==> o.q AND o.id = 1"), rows("SELECT count(*) FROM t WHERE id <= 200 AND body ==> (SELECT q FROM o WHERE id = 1)"));
    }

    /// A clause that Postgres pushes down into the subquery is still answered by the index's scan there,
    /// and a highlight still finds the query in it.
    #[pg_test]
    fn clauses_pushed_down_stay_searches() {
        t_table();
        for sub in ["SELECT DISTINCT id, body FROM t", "SELECT body, min(id) AS id FROM t GROUP BY body", "SELECT id, body FROM t UNION SELECT id, body FROM t WHERE k = 1", "SELECT id, body FROM (SELECT DISTINCT id, body FROM t) x GROUP BY id, body"] {
            let sql = format!("SELECT s.id FROM ({sub}) s WHERE s.body ==> 'w1' ORDER BY id");
            let p = verbose(&sql);
            assert!(p.contains("Custom Scan (bitbm25") && !p.contains("match_bound("), "{sql}\n{p}");
            assert_eq!(rows(&sql), rows(&format!("SELECT id FROM ({sub}) s WHERE id IN (SELECT id FROM t WHERE body ==> 'w1') ORDER BY id")), "{sql}");
        }
        // the same `==>` beside the one that goes inside, in an EXISTS, in a view, and conditions that can't go
        let hits = rows("SELECT id FROM t WHERE body ==> 'w1' ORDER BY id");
        let both = "SELECT s.id, s.body ==> 'w1' AS m FROM (SELECT DISTINCT id, body FROM t) s WHERE s.body ==> 'w1' AND s.id > 0";
        assert_eq!(rows(&format!("SELECT id FROM ({both} OFFSET 0) x WHERE m ORDER BY id")), hits);
        assert!(verbose(both).contains("Custom Scan (bitbm25") && verbose(both).contains("match_bound("), "{}", verbose(both));
        Spi::run(&format!("CREATE VIEW inside AS {both}")).unwrap();
        assert_eq!(rows("SELECT id FROM inside WHERE m ORDER BY id"), hits, "a view");
        for sql in [
            "SELECT s.id FROM (SELECT DISTINCT id, body FROM t) s WHERE s.body ==> 'w1' OR s.id < 0 ORDER BY id",
            "SELECT s.id FROM (SELECT DISTINCT ON (id) id, body FROM t ORDER BY id, body) s WHERE s.body ==> 'w1' ORDER BY id",
            "SELECT s.id FROM (SELECT DISTINCT id, body FROM t) s JOIN flags ON true WHERE s.body ==> 'w1' ORDER BY s.id",
            "SELECT s.id FROM (SELECT DISTINCT id, body FROM t) s WHERE s.body ==> (SELECT 'w1' FROM flags) ORDER BY id",
            "SELECT s.id FROM (SELECT id, body, row_number() OVER (ORDER BY id) FROM t) s WHERE s.body ==> 'w1' ORDER BY id",
            "SELECT s.id FROM (SELECT DISTINCT id, body FROM t) s WHERE s.id < 0 OR EXISTS (SELECT 1 FROM (SELECT DISTINCT id, body FROM t) x WHERE x.id = s.id AND x.body ==> 'w1') ORDER BY id",
        ] {
            assert_eq!(rows(sql), hits, "{sql}\n{}", verbose(sql));
        }
        // a column that a subquery hands on, which Postgres copies with its one place in the text
        Spi::run("CREATE FUNCTION is_w1(text) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 ==> 'w1' $$; CREATE TABLE two AS SELECT id, body, 'w2'::text AS title FROM t; CREATE INDEX ON two USING bitbm25 (body, title); ANALYZE two").unwrap();
        for sql in [
            "SELECT x.id, x.b ==> 'w1' AS m FROM (SELECT s.id, s.body AS b FROM (SELECT DISTINCT id, body FROM t) s) x WHERE x.b ==> 'w0 OR w1 OR w2'",
            "WITH s AS (SELECT DISTINCT id, body FROM t), x AS (SELECT id, body AS b FROM s) SELECT x.id, x.b ==> 'w1' AS m FROM x WHERE x.b ==> 'w0 OR w1 OR w2'",
            "SELECT x.id, is_w1(x.b) AS m FROM (SELECT s.id, s.body AS b FROM (SELECT DISTINCT id, body FROM t) s) x WHERE x.b ==> 'w0 OR w1 OR w2'",
            "SELECT x.id, x.body ==> 'w1' AS m FROM (SELECT * FROM (SELECT DISTINCT id, body, title FROM two) s) x WHERE x.title ==> 'w2'",
            "SELECT id, m FROM (SELECT id, body ==> 'w1' AS m FROM (SELECT DISTINCT id, body FROM t) s) x WHERE m",
            "SELECT x.id, true AS m FROM (SELECT s.id, s.body AS b FROM (SELECT DISTINCT id, body FROM t) s) x WHERE x.b ==> 'w0 OR w1 OR w2' AND (x.b ==> 'w1' OR x.id < 0)",
        ] {
            let want = rows("SELECT id FROM t WHERE body ==> 'w1' AND body ==> 'w0 OR w1 OR w2' ORDER BY id");
            assert_eq!(rows(&format!("SELECT id FROM ({sql} OFFSET 0) y WHERE m ORDER BY id")), want, "{sql}\n{}", verbose(sql));
        }
        let marked = "SELECT s.id, h.marked FROM (SELECT DISTINCT id, body FROM t WHERE id < 200) s, LATERAL (SELECT bitbm25.highlight(s.body) AS marked OFFSET 0) h WHERE s.body ==> 'w1' ORDER BY s.id";
        assert_eq!(rows(marked), rows("SELECT id, bitbm25.highlight(body) FROM t WHERE id < 200 AND body ==> 'w1' ORDER BY id"));
        assert!(rows(marked)[0].contains("<b>") || rows(marked)[0].contains("<mark>"), "{}", rows(marked)[0]);
    }

    /// An output that isn't plainly one table's column, or whose table has no one index that reads it.
    #[pg_test]
    fn outputs_that_stay_refused() {
        t_table();
        Spi::run("CREATE TABLE e (id int, live boolean, body text); INSERT INTO e VALUES (1, true, 'Alpha,beta'); CREATE INDEX e_live ON e USING bitbm25 (body) WHERE live; CREATE TABLE unread AS SELECT * FROM t LIMIT 3").unwrap();
        for sub in [
            "SELECT max(body) AS body FROM t",
            "SELECT body || '' AS body FROM t LIMIT 1",
            "SELECT coalesce(t.body, unread.body) AS body FROM t FULL JOIN unread USING (id) LIMIT 1",
            "SELECT body FROM unread LIMIT 1",
            "(SELECT body FROM t LIMIT 1) UNION ALL (SELECT body FROM unread LIMIT 1)",
            "(SELECT body FROM t LIMIT 1) UNION ALL (SELECT body FROM t LIMIT 1)",
            "SELECT body FROM t UNION SELECT body FROM unread",
            "SELECT body FROM e LIMIT 1",
        ] {
            assert_eq!(outcome(&format!("SELECT s.body ==> 'w1' FROM ({sub}) s")), NONE, "{sub}");
        }
        assert_eq!(outcome("SELECT count(*) FROM ((SELECT body FROM t LIMIT 1) UNION ALL (SELECT body FROM t LIMIT 1)) s WHERE s.body ==> 'w1'"), NONE, "a UNION ALL's arms");
        assert_eq!(outcome("WITH s AS (UPDATE t SET k = k WHERE id < 9 RETURNING body) SELECT count(*) FILTER (WHERE body ==> 'w1') FROM s"), NONE, "what a statement returns");
        assert_eq!(outcome("SELECT s.body ==> 'beta' FROM (SELECT body FROM e WHERE live LIMIT 1) s"), "gives true", "a partial index that the subquery's WHERE implies");
        Spi::run("CREATE INDEX t_ws ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve')").unwrap();
        assert_eq!(outcome("SELECT s.body ==> 'w1' FROM (SELECT body FROM t ORDER BY id LIMIT 1) s"), NONE, "two that read it differently");
        Spi::run("ALTER INDEX t_idx SET (retired = true)").unwrap();
        assert_eq!(outcome("SELECT s.body ==> 'W1' FROM (SELECT body FROM t ORDER BY id LIMIT 1) s"), "gives true");
        Spi::run("CREATE TABLE parted (id int, body text) PARTITION BY RANGE (id); CREATE TABLE parted1 PARTITION OF parted DEFAULT; INSERT INTO parted VALUES (1, 'w1'); CREATE INDEX ON parted USING bitbm25 (body)").unwrap();
        assert_eq!(outcome("SELECT body ==> 'w1' FROM parted"), "gives true");
        assert_eq!(outcome("SELECT s.body ==> 'w1' FROM (SELECT body FROM parted LIMIT 1) s"), NONE, "a partitioned table's");
    }

    /// An EXISTS over a subquery's output names its own table by the same number and column.
    #[pg_test]
    fn an_exists_beside_a_subquery() {
        Spi::run(
            "CREATE TABLE raw (id int, body text); INSERT INTO raw SELECT g, 'x' FROM generate_series(1, 3000) g; CREATE INDEX ON raw USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve');
             CREATE TABLE d (id int, body text); INSERT INTO d SELECT g, CASE WHEN g % 2 = 1 THEN 'Alpha,beta' ELSE 'gamma' END FROM generate_series(1, 3000) g; CREATE INDEX ON d USING bitbm25 (body); ANALYZE raw, d",
        )
        .unwrap();
        let sql = "SELECT count(*) FROM (SELECT EXISTS (SELECT 1 FROM d WHERE d.id = s.id AND d.body ==> 'alpha') AS found FROM (SELECT id, body FROM raw LIMIT 5000) s OFFSET 0) x WHERE found";
        let p = verbose(sql);
        assert!(p.contains("hashed SubPlan") && p.contains("Custom Scan (bitbm25"), "{p}");
        assert_eq!(rows(sql), ["(1500)"]);
    }
}
