//! Tests of a `==>` whose document no scan of its query level returns (`scan::elsewhere`): it answers as
//! the index that reads the document does, or stays an error where the statement doesn't say which one
//! that is. The reference is `outside_tests`' own: the ids that `WHERE body ==> q` returns.

#[pgrx::pg_schema]
mod tests {
    use crate::outside_tests::tests::{equal_the_reference, outcome, p_table, plan, rows, t_table, verbose};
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
        let hashed = |sql: &str| assert!(verbose(sql).contains("hashed SubPlan"), "{}", verbose(sql));
        // an operand of the comparison that is hashed: moved out of the EXISTS
        let moved = "SELECT raw.id, (SELECT count(*) FROM d WHERE id > 0 AND (d.id < 0 OR EXISTS (SELECT 1 FROM f WHERE f.word = CASE WHEN d.body ==> 'alpha' THEN 'yes' END))) FROM raw";
        hashed(moved);
        assert_eq!(rows(moved), ["(1,1500)"]);
        let selected = "SELECT raw.id, (SELECT count(*) FILTER (WHERE EXISTS (SELECT 1 FROM f WHERE f.word = CASE WHEN d.body ==> 'alpha' THEN 'yes' END)) FROM d) FROM raw";
        hashed(selected);
        assert_eq!(rows(selected), ["(1,1500)"]);
        // (the same, once an SQL function is inlined)
        Spi::run("CREATE FUNCTION alpha(body text) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 ==> 'alpha' $$").unwrap();
        assert_eq!(rows(&selected.replace("d.body ==> 'alpha'", "alpha(d.body)")), ["(1,1500)"]);
        // a clause that stays in it, on a row two levels up
        let stays = "SELECT raw.id, (SELECT (SELECT count(*) FROM f x WHERE EXISTS (SELECT 1 FROM f WHERE f.id = x.id AND d.body ==> 'alpha') OR x.id < 0) FROM d WHERE d.id = 1) FROM raw";
        hashed(stays);
        assert_eq!(rows(stays), ["(1,3000)"]);
    }
}
