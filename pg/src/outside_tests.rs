//! Tests of a `==>` outside WHERE and ON (`shape::bind_outside`): wherever a statement may hold one,
//! it answers as the index does. The reference is the index's own answer: the ids that `WHERE body
//! ==> q` returns, and NULL for a row whose document is NULL.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    /// The query of the shapes below.
    pub(crate) const Q: &str = "w1 OR w12";

    /// `sql`'s rows as text, in its order.
    pub(crate) fn rows(sql: &str) -> Vec<String> {
        Spi::connect(|c| c.select(&format!("SELECT x::text FROM ({sql}) x"), None, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).map(|r| r.get::<String>(1).unwrap().unwrap()).collect())
    }

    /// The rows of a data-modifying statement, as `rows` gives them, by their first column.
    pub(crate) fn changed(sql: &str) -> Vec<String> {
        let mut v: Vec<String> = Spi::connect_mut(|c| c.update(&format!("WITH x AS ({sql}) SELECT x::text FROM x"), None, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        v.sort();
        v
    }

    pub(crate) fn plan(options: &str, sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN ({options}) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    pub(crate) fn verbose(sql: &str) -> String {
        plan("VERBOSE, COSTS OFF", sql)
    }

    /// The first column of `sql`'s one row, or the SQLSTATE and message of the error it raises.
    pub(crate) fn outcome(sql: &str) -> String {
        if Spi::get_one::<bool>("SELECT to_regprocedure('pg_temp.outcome(text)') IS NULL").unwrap().unwrap() {
            Spi::run(
                "CREATE FUNCTION pg_temp.outcome(sql text) RETURNS text LANGUAGE plpgsql AS $f$
                 DECLARE r text;
                 BEGIN
                   EXECUTE sql INTO r;
                   RETURN 'gives ' || coalesce(r, 'NULL');
                 EXCEPTION WHEN OTHERS THEN RETURN SQLSTATE || ' ' || SQLERRM;
                 END $f$",
            )
            .unwrap();
        }
        Spi::get_one::<String>(&format!("SELECT pg_temp.outcome({})", pgrx::spi::quote_literal(sql))).unwrap().unwrap()
    }

    /// `workers` for each Gather wherever the planner may; 0 plans none.
    fn workers(workers: i32) {
        let cost = if workers > 0 { "0" } else { "1000" };
        Spi::run(&format!(
            "SET max_parallel_workers_per_gather = {workers}; SET parallel_setup_cost = {cost}; SET parallel_tuple_cost = {};
             SET min_parallel_table_scan_size = 0; SET bitbm25.max_parallel_workers = {workers}; SET bitbm25.parallel_min_matches = 0",
            if workers > 0 { "0" } else { "0.1" }
        ))
        .unwrap();
    }

    /// `{a.m}` of `sql` for each relation `a` (`{m}`: unqualified) as `a.body ==> Q`, and as what
    /// the index answered: whether `a`'s id is in `hits`, NULL where its body is.
    pub(crate) fn both(sql: &str) -> (String, String) {
        let (mut got, mut want) = (sql.to_string(), sql.to_string());
        for a in ["", "t.", "p.", "x.", "s.", "u1.", "u2.", "excluded."] {
            let hole = format!("{{{a}m}}");
            got = got.replace(&hole, &format!("({a}body ==> '{Q}')"));
            want = want.replace(&hole, &format!("(CASE WHEN {a}body IS NOT NULL THEN {a}id IN (SELECT id FROM hits) END)"));
        }
        (got, want)
    }

    /// Each statement of `sqls` gives the reference's rows, planned with and without workers, and
    /// its `==>` is `f` in the plan (a Values Scan prints no expression: there the rows alone show
    /// it, since a `==>` left as it is raises).
    pub(crate) fn equal_the_reference(f: &str, sqls: &[&str]) {
        for w in [0, 2] {
            workers(w);
            for sql in sqls {
                let (got, want) = both(sql);
                let p = verbose(&got);
                assert!((p.contains(f) || p.contains("Values Scan")) && (sql.contains("==>") || !p.contains("==>")), "{got}\n{p}");
                assert_eq!(rows(&got), rows(&want), "{w} workers: {got}\n{p}");
            }
        }
        workers(0);
    }

    /// `n` rows of name(id, k, body, flag), every 50th body NULL and every 70th empty.
    pub(crate) fn fill(name: &str, n: i32) {
        Spi::run(&format!(
            "INSERT INTO {name} SELECT g, g % 7, CASE WHEN g % 50 = 0 THEN NULL WHEN g % 70 = 0 THEN '' ELSE 'w' || g % 10 || ' w' || g % 13 || ' W' || g % 29 END FROM generate_series(1, {n}) g"
        ))
        .unwrap();
    }

    /// t(id, k, body, flag) of 3,000 rows with a text-only index, `hits` (the ids whose body the
    /// index finds for `Q`), and o(id, q), a table without one.
    pub(crate) fn t_table() {
        Spi::run("CREATE TABLE t (id int PRIMARY KEY, k int, body text, flag boolean)").unwrap();
        fill("t", 3000);
        Spi::run(&format!(
            "CREATE INDEX t_idx ON t USING bitbm25 (body); CREATE TABLE hits AS SELECT id FROM t WHERE body ==> '{Q}';
             CREATE TABLE o AS SELECT g AS id, CASE WHEN g % 9 > 0 THEN 'w' || g % 10 END AS q FROM generate_series(-20, 400, 3) g;
             CREATE TABLE flags AS SELECT true AS f; ANALYZE t, hits, o, flags"
        ))
        .unwrap();
        let (hits, all) = (Spi::get_one::<i64>("SELECT count(*) FROM hits").unwrap().unwrap(), 2940);
        assert!(hits > 100 && hits < all - 100, "{hits} of {all} rows match");
    }

    /// Every place of a SELECT that holds an expression.
    #[pg_test]
    fn select_shapes_equal_the_index() {
        t_table();
        equal_the_reference(
            "match_bound(",
            &[
                "SELECT id, {m} FROM t ORDER BY id",
                "SELECT id, NOT {m}, {m} IS NULL, CASE WHEN {m} THEN 'y' WHEN NOT {m} THEN 'n' ELSE '?' END FROM t ORDER BY id",
                "SELECT id, {m} FROM t ORDER BY id LIMIT 10",
                "SELECT id FROM t ORDER BY {m} DESC NULLS LAST, id",
                "SELECT id, {m} AS hit FROM t ORDER BY hit, id DESC LIMIT 20",
                "SELECT {m}, count(*), sum(id) FROM t GROUP BY 1 ORDER BY 1",
                "SELECT count(*), min(id) FROM t GROUP BY {m}, k ORDER BY 1, 2",
                // (one expression in several places: each is bound alike, so Postgres finds them equal)
                "SELECT {m} FROM t GROUP BY {m} ORDER BY {m}",
                "SELECT {m}, NOT {m}, count(*) FROM t GROUP BY {m} HAVING {m} OR count(*) > 0 ORDER BY {m} DESC",
                "SELECT DISTINCT {m}, k FROM t ORDER BY {m}, k",
                "SELECT {m}, count(*) OVER (PARTITION BY {m}), id FROM t ORDER BY {m}, id",
                "SELECT o.id, (SELECT bool_or({m}) AND NOT bool_and({m}) FROM t WHERE k = o.id % 7) FROM o ORDER BY id",
                "SELECT id, {m} IN (SELECT {m} FROM t WHERE id < 9) FROM t ORDER BY id",
                "SELECT DISTINCT {m} FROM t ORDER BY 1",
                "SELECT DISTINCT ON ({m}) {m}, id FROM t ORDER BY {m}, id",
                "SELECT k, bool_or({m}), every({m}), max(CASE WHEN {m} THEN id END) FROM t GROUP BY k ORDER BY k",
                "SELECT max(CASE WHEN {m} THEN id END) FROM t",
                "SELECT k FROM t GROUP BY k HAVING bool_or({m} AND id < 9) ORDER BY k",
                "SELECT k FROM t GROUP BY k HAVING count(*) FILTER (WHERE {m}) > 70 ORDER BY k",
                "SELECT id, count(*) FILTER (WHERE {m}) OVER (PARTITION BY k ORDER BY id) FROM t ORDER BY id",
                "SELECT id, row_number() OVER (ORDER BY {m} DESC NULLS LAST, id) FROM t ORDER BY id",
                "SELECT id, sum(id) OVER (PARTITION BY {m} ORDER BY id) FROM t ORDER BY id",
                "SELECT id, {m} FROM t WHERE k = 3 AND body ==> 'w2' ORDER BY id",
                "SELECT id, bitbm25.score(ctid), {m} FROM t WHERE body ==> 'w2' ORDER BY id",
                "SELECT id, {m} FROM t WHERE body ==> 'w2' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10",
                "SELECT {m} FROM t UNION SELECT {m} FROM t WHERE k = 1 ORDER BY 1",
                "WITH c AS MATERIALIZED (SELECT id, {m} AS m FROM t) SELECT count(*) FILTER (WHERE m), count(m) FROM c",
                "SELECT id, {m} IN (SELECT f FROM flags) FROM t ORDER BY id",
                "SELECT o.id, (SELECT count(*) FILTER (WHERE {m}) FROM t WHERE t.k = o.id) FROM o ORDER BY id",
                "SELECT t.id, n FROM t, LATERAL generate_series(1, CASE WHEN {t.m} THEN 2 ELSE 0 END) n WHERE t.id < 200 ORDER BY 1, 2",
                "SELECT t.id, v.b FROM t, LATERAL (VALUES (1, {t.m}), (2, NOT {t.m})) v(a, b) WHERE t.id < 200 ORDER BY t.id, v.a",
            ],
        );
        // (a max is also planned as an ordered scan of its argument, which no matcher scan need answer)
        Spi::run("SET bitbm25.enable_matcher_scan = off").unwrap();
        equal_the_reference("match_bound(", &["SELECT max(CASE WHEN {m} THEN id END) FROM t"]);
        Spi::run("RESET bitbm25.enable_matcher_scan").unwrap();
        // the group's own column, whose text the index answered for on each of its rows
        let having = "SELECT body, count(*) FROM t GROUP BY body HAVING count(*) > 0 AND ({m} OR count(*) > 100) ORDER BY body";
        let (got, want) = (having.replace("{m}", &format!("body ==> '{Q}'")), having.replace("{m}", "body IN (SELECT body FROM t WHERE id IN (SELECT id FROM hits))"));
        assert_eq!(rows(&got), rows(&want));
        assert!(!rows(&got).is_empty());
    }

    /// An aggregate's FILTER where the index can't compute the aggregate: no WHERE, one it doesn't
    /// narrow, DISTINCT, grouping sets, joins.
    #[pg_test]
    fn filters_equal_the_index() {
        t_table();
        equal_the_reference(
            "match_bound(",
            &[
                "SELECT count(*), count(*) FILTER (WHERE {m}), count(*) FILTER (WHERE NOT {m}) FROM t",
                "SELECT count(*), count(*) FILTER (WHERE {m}) FROM t WHERE id > 0",
                "SELECT k, count(*) FILTER (WHERE {m} AND id > 9), sum(id) FILTER (WHERE {m} OR k = 1) FROM t GROUP BY k ORDER BY k",
                "SELECT k, count(*) FILTER (WHERE {m}) FROM t WHERE body ==> 'w2' GROUP BY k ORDER BY k",
                "SELECT DISTINCT count(*) FILTER (WHERE {m}) FROM t GROUP BY k ORDER BY 1",
                "SELECT k, grouping(k), count(*) FILTER (WHERE {m}) FROM t GROUP BY ROLLUP (k) ORDER BY 2, 1",
                "SELECT {m}, k % 2, count(*) FROM t GROUP BY GROUPING SETS (({m}), (k % 2), ()) ORDER BY 1, 2, 3",
                "SELECT string_agg(id::text, ',' ORDER BY id) FILTER (WHERE {m}), count(DISTINCT k) FILTER (WHERE {m}) FROM t",
                "SELECT count(*), count(*) FILTER (WHERE {t.m}) FROM t JOIN o ON o.id = t.id",
                "SELECT o.id, {t.m} FROM o LEFT JOIN t ON t.id = o.id ORDER BY o.id",
                "SELECT count(*) FILTER (WHERE {t.m}), count(*) FILTER (WHERE {t.m} IS NULL) FROM o FULL JOIN t ON t.id = o.id",
                "SELECT o.id, s.m FROM o LEFT JOIN (SELECT id, {m} AS m FROM t) s ON s.id = o.id ORDER BY o.id",
                "SELECT o.id, s.m FROM o LEFT JOIN (SELECT id, {m} AS m FROM t) s ON s.id = o.id WHERE s.m IS NOT FALSE ORDER BY o.id",
                "SELECT count(*) FILTER (WHERE {t.m} AND NOT {x.m}) FROM t JOIN t x ON x.id = t.id + 1",
            ],
        );
    }

    /// Queries from a parameter, the same row and another table; documents that are an expression,
    /// an alias, a jsonb path, an array and a varchar: each against the same `==>` in a WHERE.
    #[pg_test]
    fn documents_and_queries_equal_the_index() {
        Spi::run(
            "CREATE TABLE d (id int PRIMARY KEY, body text, v varchar(60), tags text[], meta jsonb, q text);
             INSERT INTO d SELECT g, CASE WHEN g % 11 > 0 THEN 'Red' || g % 5 || ' blue' || g % 3 END, 'Red' || g % 7, CASE WHEN g % 6 > 0 THEN ARRAY['red' || g % 5, 'x y', NULL] END,
               jsonb_build_object('k', 'red' || g % 4, 'a', jsonb_build_object('b', 'deep' || g % 3)), CASE WHEN g % 8 > 0 THEN 'red' || g % 5 END FROM generate_series(1, 400) g;
             CREATE INDEX d_idx ON d USING bitbm25 (body, v, tags, meta, (lower(body || '!')), (bitbm25.alias(body, 'grams')) bitbm25_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3)) WITH (positions = true);
             CREATE TABLE qs (n int, q text); INSERT INTO qs VALUES (1, 'red1'), (2, 'red2 OR blue1'), (3, NULL); ANALYZE d",
        )
        .unwrap();
        for (doc, q) in [
            ("body", "red1"),
            ("v", "red3"),
            // (across two elements, which follow on by default)
            ("tags", "\"red2 x\""),
            ("tags", "red2"),
            ("meta->>'k'", "red2"),
            ("meta->'a'->>'b'", "deep1"),
            ("meta->>'missing'", "red2"),
            ("lower(body || '!')", "red1 blue*"),
            ("bitbm25.alias(body, 'grams')", "lue"),
        ] {
            let hits = rows(&format!("SELECT id FROM d WHERE {doc} ==> '{q}' ORDER BY id"));
            assert_eq!(hits.is_empty(), doc.contains("missing"), "{doc}");
            let sql = format!("SELECT id, {doc} ==> '{q}' AS m, {doc} IS NULL AS n FROM d");
            assert!(verbose(&sql).contains("match_bound("), "{}", verbose(&sql));
            assert_eq!(rows(&format!("SELECT id FROM ({sql} OFFSET 0) s WHERE m ORDER BY id")), hits, "{doc} ==> {q}");
            assert_eq!(rows(&format!("SELECT id FROM ({sql} OFFSET 0) s WHERE (m IS NULL) <> n")), Vec::<String>::new(), "{doc}: NULL where the document is, and only there");
        }
        // elements that stand apart: a phrase within one, never across two
        Spi::run("CREATE TABLE apart AS SELECT id, tags FROM d; CREATE INDEX ON apart USING bitbm25 (tags) WITH (positions = true, position_gaps = 'preserve')").unwrap();
        for (q, found) in [("\"x y\"", true), ("\"red2 x\"", false)] {
            let hits = rows(&format!("SELECT id FROM apart WHERE tags ==> '{q}' ORDER BY id"));
            assert_eq!(!hits.is_empty(), found, "{q}");
            assert_eq!(rows(&format!("SELECT id FROM (SELECT id, tags ==> '{q}' AS m FROM apart OFFSET 0) s WHERE m ORDER BY id")), hits, "{q}");
        }
        // the query of the same row, and of another table's
        let own = rows("SELECT id FROM d WHERE body ==> q ORDER BY id");
        assert!(!own.is_empty());
        assert_eq!(rows("SELECT id FROM (SELECT id, body ==> q AS m FROM d OFFSET 0) s WHERE m ORDER BY id"), own);
        let joined = "SELECT n, id FROM (SELECT qs.n, d.id, d.body ==> qs.q AS m FROM qs CROSS JOIN d OFFSET 0) s WHERE m ORDER BY 1, 2";
        assert_eq!(rows(joined), rows("SELECT 1 AS n, id FROM d WHERE body ==> 'red1' UNION ALL SELECT 2, id FROM d WHERE body ==> 'red2 OR blue1' ORDER BY 1, 2"));
        // a parameter: planned for its value, and for any value
        Spi::run("PREPARE p(text) AS SELECT count(*) FILTER (WHERE body ==> $1) FROM d").unwrap();
        let want: i64 = Spi::get_one("SELECT count(*) FROM d WHERE body ==> 'red1'").unwrap().unwrap();
        for mode in ["force_custom_plan", "force_generic_plan"] {
            Spi::run(&format!("SET plan_cache_mode = {mode}")).unwrap();
            assert_eq!(Spi::get_one::<i64>("EXECUTE p('red1')").unwrap().unwrap(), want, "{mode}");
        }
        assert_eq!(Spi::get_one::<i64>("EXECUTE p(NULL)").unwrap().unwrap(), 0);
    }

    /// `==> ANY (array)`: SQL's `= ANY` over what the index finds for the array in a WHERE.
    #[pg_test]
    fn any_of_several_queries_equals_the_index() {
        t_table();
        Spi::run("DROP INDEX t_idx; CREATE INDEX t_more ON t USING bitbm25 (body, k, id)").unwrap();
        for (array, null_element) in [("ARRAY['w1', 'w12']", false), ("ARRAY['w1', NULL, 'w12']", true), ("ARRAY['nosuch']", false), ("ARRAY[NULL]::text[]", true), ("ARRAY['w1 w2', 'w5 AND NOT w12', 'W0*']", false)] {
            Spi::run(&format!("CREATE TABLE any_hits AS SELECT id FROM t WHERE body ==> ANY ({array})")).unwrap();
            for w in [0, 2] {
                workers(w);
                for sql in [
                    "SELECT id, {any}, NOT {any} FROM t ORDER BY id",
                    "SELECT id FROM t ORDER BY {any} DESC NULLS LAST, id LIMIT 500",
                    "SELECT {any}, count(*) FROM t GROUP BY {any} ORDER BY 1",
                    "SELECT count(*), count(*) FILTER (WHERE {any}), count(*) FILTER (WHERE NOT {any}) FROM t WHERE id > 0",
                    "SELECT k, bool_or({any}) FROM t GROUP BY k HAVING bool_or({any}) IS NOT NULL ORDER BY k",
                    "SELECT id, count(*) FILTER (WHERE {any}) OVER (PARTITION BY k ORDER BY id) FROM t ORDER BY id",
                ] {
                    let got = sql.replace("{any}", &format!("(body ==> ANY ({array}))"));
                    let want = sql.replace("{any}", &format!("(CASE WHEN id IN (SELECT id FROM any_hits) THEN true WHEN body IS NOT NULL AND NOT {null_element} THEN false END)"));
                    let p = verbose(&got);
                    assert!((p.contains("match_bound(") || p.contains("bitbm25 count")) && !p.contains("==>"), "{got}\n{p}");
                    assert_eq!(rows(&got), rows(&want), "{w} workers: {got}\n{p}");
                }
            }
            workers(0);
            Spi::run("DROP TABLE any_hits").unwrap();
        }
        assert_eq!(rows("SELECT DISTINCT body ==> ANY (ARRAY[]::text[]) FROM t"), ["(f)"], "of none, for a NULL document too");
        assert_eq!(rows("SELECT DISTINCT body ==> ANY (NULL::text[]) FROM t"), ["()"]);
        // the index computes a FILTER with one as it did beside a WHERE, and without a WHERE by its cost
        for w in [" WHERE body ==> 'w2'", ""] {
            let sql = format!("SELECT k, count(*), count(*) FILTER (WHERE body ==> ANY (ARRAY['w1', 'w5'])) FROM t{w} GROUP BY k ORDER BY k");
            assert!(plan("COSTS OFF", &sql).contains("bitbm25 count"), "{}", plan("COSTS OFF", &sql));
            let by_index = rows(&sql);
            Spi::run("SET bitbm25.enable_aggregate_scan = off").unwrap();
            assert!(verbose(&sql).contains("match_bound("), "{}", verbose(&sql));
            assert_eq!(by_index, rows(&sql), "{sql}");
            Spi::run("RESET bitbm25.enable_aggregate_scan").unwrap();
        }
        // the array of a parameter, and of the row's own columns
        Spi::run("PREPARE a(text[]) AS SELECT count(*) FILTER (WHERE body ==> ANY ($1)) FROM t HAVING count(*) > 0").unwrap();
        let want: i64 = Spi::get_one("SELECT count(*) FROM t WHERE body ==> 'w1 OR w5'").unwrap().unwrap();
        for mode in ["force_custom_plan", "force_generic_plan"] {
            Spi::run(&format!("SET plan_cache_mode = {mode}")).unwrap();
            assert_eq!(Spi::get_one::<i64>("EXECUTE a(ARRAY['w1', 'w5', NULL])").unwrap().unwrap(), want, "{mode}");
            assert_eq!(Spi::get_one::<i64>("EXECUTE a(NULL)").unwrap().unwrap(), 0, "{mode}");
        }
        Spi::run("CREATE TABLE own AS SELECT id, k, body, 'w' || id % 7 AS q FROM t; CREATE INDEX ON own USING bitbm25 (body, k, id)").unwrap();
        assert_eq!(rows("SELECT count(*), count(*) FILTER (WHERE a IS NOT DISTINCT FROM b), count(*) FILTER (WHERE a) > 100 FROM (SELECT body ==> ANY (ARRAY[q, 'w12']) AS a, body ==> q OR body ==> 'w12' AS b FROM own OFFSET 0) s"), ["(3000,3000,t)"]);
        for w in ["", " WHERE body ==> 'w1'"] {
            let sql = |m: &str| rows(&format!("SELECT count(*), count(*) FILTER (WHERE {m}) FROM own{w}"));
            assert_eq!(sql("body ==> ANY (ARRAY[q])"), sql("body ==> q"));
        }
        // arrays of texts; what is refused is refused in either place
        Spi::run("CREATE TABLE lists AS SELECT id, ARRAY['red' || id % 5, NULL, 'x y'] AS tags FROM t; CREATE INDEX ON lists USING bitbm25 (tags)").unwrap();
        let hits = rows("SELECT id FROM lists WHERE tags ==> ANY (ARRAY['red1', 'red4 AND y']) ORDER BY id");
        assert_eq!(hits.len(), 1200);
        assert_eq!(rows("SELECT id FROM (SELECT id, tags ==> ANY (ARRAY['red1', 'red4 AND y']) AS m FROM lists OFFSET 0) s WHERE m ORDER BY id"), hits);
        assert_eq!(outcome("SELECT body ==> ANY (ARRAY['w1', '(']) FROM t"), outcome("SELECT 1 FROM t WHERE body ==> ANY (ARRAY['w1', '('])"));
        assert_eq!(outcome("SELECT body ==> ALL (ARRAY['w1', 'w2']) FROM t"), "0A000 ==> has no bitbm25 index to read its left side with");
    }

    /// `==> ANY (array)` over a partitioned table, by each row's own partition's index.
    #[pg_test]
    fn any_of_several_queries_over_partitions() {
        p_table();
        let hits = rows("SELECT id FROM p WHERE body ==> ANY (ARRAY['w1', 'w12 w3']) ORDER BY id");
        assert!(verbose("SELECT body ==> ANY (ARRAY['w1']) FROM p").contains("match_bound_part("));
        assert_eq!(rows("SELECT id FROM (SELECT id, body ==> ANY (ARRAY['w1', 'w12 w3']) AS m FROM p OFFSET 0) s WHERE m ORDER BY id"), hits);
        assert!(!hits.is_empty());
    }

    /// Views and SQL functions, whose `==>` Postgres flattens into the statement or plans on its own.
    #[pg_test]
    fn views_and_functions_equal_the_index() {
        t_table();
        Spi::run(&format!(
            "CREATE VIEW v AS SELECT id, k, body, body ==> '{Q}' AS m FROM t; CREATE VIEW fenced WITH (security_barrier) AS SELECT * FROM v;
             CREATE VIEW grouped AS SELECT k, count(*) FILTER (WHERE body ==> '{Q}') AS n FROM t GROUP BY k;
             CREATE FUNCTION hit(body text) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 ==> '{Q}' $$;
             CREATE FUNCTION hits_of(int) RETURNS bigint LANGUAGE sql STABLE AS $$ SELECT count(*) FILTER (WHERE body ==> '{Q}') FROM t WHERE k = $1 $$"
        ))
        .unwrap();
        for (sql, want) in [
            ("SELECT id, m FROM v ORDER BY id", "SELECT id, {m} FROM t ORDER BY id"),
            ("SELECT id, m FROM fenced ORDER BY id", "SELECT id, {m} FROM t ORDER BY id"),
            ("SELECT k, n FROM grouped ORDER BY k", "SELECT k, count(*) FILTER (WHERE {m}) FROM t GROUP BY k ORDER BY k"),
            ("SELECT id, hit(body) FROM t ORDER BY id", "SELECT id, {m} FROM t ORDER BY id"),
            ("SELECT k, hits_of(k) FROM generate_series(0, 6) k ORDER BY k", "SELECT k, count(*) FILTER (WHERE {m}) FROM t GROUP BY k ORDER BY k"),
        ] {
            assert_eq!(rows(sql), rows(&both(want).1), "{sql}");
        }
    }

    /// UPDATE's SET, RETURNING, a MERGE's conditions and actions: on u1 as `==>`, on u2, which holds
    /// the same rows, as the reference; both end alike.
    #[pg_test]
    fn writes_equal_the_index() {
        t_table();
        Spi::run("CREATE TABLE u1 (LIKE t INCLUDING ALL); CREATE TABLE u2 (LIKE t INCLUDING ALL); INSERT INTO u1 SELECT * FROM t WHERE id <= 400; INSERT INTO u2 SELECT * FROM u1; ANALYZE u1, u2").unwrap();
        for sql in [
            "UPDATE {t} SET flag = {m} WHERE id > 20 RETURNING id, flag",
            "UPDATE {t} SET k = k + 1 WHERE k = 2 RETURNING id, {m}, k",
            "UPDATE {t} SET flag = NOT {t.m} FROM o WHERE o.id = {t}.id RETURNING {t}.id, o.q, flag, {t.m}",
            "DELETE FROM {t} WHERE k = 5 RETURNING id, {m}",
            "MERGE INTO {t} USING o ON o.id = {t}.id WHEN MATCHED AND {t.m} THEN UPDATE SET k = -1 WHEN MATCHED AND NOT {t.m} THEN DELETE WHEN MATCHED THEN UPDATE SET flag = {t.m} RETURNING {t}.id, merge_action(), {t.m}",
            "MERGE INTO {t} USING (SELECT * FROM o WHERE id < 90) o ON o.id = {t}.id WHEN NOT MATCHED BY SOURCE AND {t.m} THEN UPDATE SET k = -2 RETURNING {t}.id, {t.m}",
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
        // the new version's text decides in RETURNING
        assert_eq!(changed("UPDATE u1 SET body = CASE WHEN id = 1 THEN 'fresh w1' ELSE 'stale' END WHERE id IN (1, 3) RETURNING id, body ==> 'w1'"), ["(1,t)", "(3,f)"]);
        #[cfg(feature = "pg18")]
        assert_eq!(changed("UPDATE u1 SET body = CASE WHEN id = 1 THEN 'stale' ELSE 'fresh w1' END WHERE id IN (1, 3) RETURNING id, old.body ==> 'w1', new.body ==> 'w1'"), ["(1,t,f)", "(3,f,t)"]);
    }

    /// A row-level security policy's WITH CHECK, on the row an UPDATE makes.
    #[pg_test]
    fn with_check_on_update() {
        Spi::run(
            "CREATE TABLE sec (id int, body text); INSERT INTO sec VALUES (1, 'open one'), (2, 'open two'); CREATE INDEX ON sec USING bitbm25 (body);
             ALTER TABLE sec ENABLE ROW LEVEL SECURITY; CREATE POLICY see ON sec FOR SELECT USING (true);
             CREATE POLICY keep ON sec FOR UPDATE USING (true) WITH CHECK (body ==> 'open');
             CREATE ROLE clerk; GRANT SELECT, UPDATE ON sec TO clerk; SET ROLE clerk",
        )
        .unwrap();
        Spi::run("UPDATE sec SET body = 'open again' WHERE id = 1").unwrap();
        let refused = outcome("UPDATE sec SET body = 'closed' WHERE id = 2");
        Spi::run("RESET ROLE").unwrap();
        assert!(refused.starts_with("42501 new row violates row-level security policy"), "{refused}");
        assert_eq!(rows("SELECT * FROM sec ORDER BY id"), ["(1,\"open again\")", "(2,\"open two\")"]);
    }

    /// p(id, k, body, flag), three partitions by id whose own indexes analyze differently (the
    /// second by whitespace alone, case kept), and `hits`.
    pub(crate) fn p_table() {
        Spi::run(
            "CREATE TABLE p (id int, k int, body text, flag boolean) PARTITION BY RANGE (id);
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (MINVALUE) TO (1000);
             CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (1000) TO (2000);
             CREATE TABLE p3 (flag boolean, body text, k int, id int); ALTER TABLE p ATTACH PARTITION p3 FOR VALUES FROM (2000) TO (MAXVALUE)",
        )
        .unwrap();
        fill("p", 3000);
        Spi::run(&format!(
            "UPDATE p SET body = replace(body, 'w1 ', 'W1, ') WHERE id % 3 = 0;
             CREATE INDEX p_idx ON ONLY p USING bitbm25 (body);
             CREATE INDEX p1_i ON p1 USING bitbm25 (body); CREATE INDEX p2_i ON p2 USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve'); CREATE INDEX p3_i ON p3 USING bitbm25 (body);
             ALTER INDEX p_idx ATTACH PARTITION p1_i; ALTER INDEX p_idx ATTACH PARTITION p2_i; ALTER INDEX p_idx ATTACH PARTITION p3_i;
             CREATE TABLE hits AS SELECT id FROM p WHERE body ==> '{Q}'; CREATE TABLE o AS SELECT g AS id FROM generate_series(-20, 3000, 7) g; ANALYZE p, hits, o"
        ))
        .unwrap();
        // the partitions do read one text differently
        assert_eq!(rows("SELECT id FROM p WHERE id IN (21, 1011) AND body ==> 'w1'"), ["(21)"]);
    }

    /// Over a partitioned table each row is read as its own partition's index reads it.
    #[pg_test]
    fn partitions_equal_their_indexes() {
        p_table();
        equal_the_reference(
            "match_bound_part(",
            &[
                "SELECT id, {m} FROM p ORDER BY id",
                "SELECT {m}, count(*), sum(id) FROM p GROUP BY 1 ORDER BY 1",
                "SELECT {m} FROM p GROUP BY {m} ORDER BY {m}",
                "SELECT DISTINCT ON ({m}) {m}, id FROM p ORDER BY {m}, id",
                "SELECT count(*), count(*) FILTER (WHERE {m}) FROM p",
                "SELECT k, count(*) FILTER (WHERE {m}) FROM p WHERE id > 500 GROUP BY k HAVING bool_or({m}) ORDER BY k",
                "SELECT k, count(*) FILTER (WHERE {m}) FROM p GROUP BY ROLLUP (k) ORDER BY 1",
                "SELECT id, count(*) FILTER (WHERE {m}) OVER (PARTITION BY k ORDER BY id) FROM p ORDER BY id",
                "SELECT o.id, {p.m} FROM o LEFT JOIN p ON p.id = o.id ORDER BY o.id",
                "SELECT o.id, s.m FROM o LEFT JOIN (SELECT id, {m} AS m FROM p) s ON s.id = o.id ORDER BY o.id",
                "SELECT p.id, n FROM p, LATERAL generate_series(1, CASE WHEN {p.m} THEN 2 ELSE 0 END) n WHERE p.id < 1100 ORDER BY 1, 2",
                "SELECT id, {m} FROM p WHERE body ==> 'w2' ORDER BY id LIMIT 30",
            ],
        );
        // rows written from what is matched, which the partition's tableoid travels with
        Spi::run("CREATE TABLE written (id int, m bool)").unwrap();
        let (got, want) = both("INSERT INTO written SELECT id, {m} FROM p RETURNING id, m");
        assert_eq!(changed(&got), changed(&want));
        for (one, other) in [("p", "o"), ("o", "p")] {
            // p as the target, and as the other table of the statement
            let set = if one == "p" { "flag = {p.m}" } else { "id = o.id" };
            for sql in [
                format!("UPDATE {one} SET {set} FROM {other} WHERE p.id = o.id AND p.id < 1500 RETURNING p.id, {{p.m}}"),
                format!("MERGE INTO {one} USING {other} ON p.id = o.id WHEN MATCHED AND {{p.m}} THEN UPDATE SET {set} RETURNING p.id, {{p.m}}"),
                format!("DELETE FROM {one} USING {other} WHERE p.id = o.id AND p.id > 2500 RETURNING p.id, {{p.m}}"),
            ] {
                let (got, want) = both(&sql);
                // (each run on the same rows: the first one's changes are undone)
                Spi::run("CREATE TABLE p_copy AS SELECT * FROM p; CREATE TABLE o_copy AS SELECT * FROM o").unwrap();
                let got_rows = changed(&got);
                Spi::run("TRUNCATE p, o; INSERT INTO p SELECT * FROM p_copy; INSERT INTO o SELECT * FROM o_copy").unwrap();
                assert_eq!(got_rows, changed(&want), "{sql}");
                assert!(!got_rows.is_empty(), "{sql}");
                Spi::run("TRUNCATE p, o; INSERT INTO p SELECT * FROM p_copy; INSERT INTO o SELECT * FROM o_copy; DROP TABLE p_copy, o_copy").unwrap();
            }
        }
        // a row that an UPDATE moves is read by its new partition's index, its old version by the old one's
        Spi::run("INSERT INTO p VALUES (-5, 0, 'W1, moved')").unwrap();
        assert_eq!(rows("SELECT body ==> 'w1' AS m FROM p WHERE id = -5"), ["(t)"]);
        #[cfg(feature = "pg18")]
        assert_eq!(changed("UPDATE p SET id = 1999 WHERE id = -5 RETURNING old.id, new.id, old.body ==> 'w1', new.body ==> 'w1', body ==> 'w1'"), ["(-5,1999,t,f,f)"]);
        #[cfg(not(feature = "pg18"))]
        assert_eq!(changed("UPDATE p SET id = 1999 WHERE id = -5 RETURNING id, body ==> 'w1'"), ["(1999,f)"]);
        // a partition without an index under the table's names itself
        Spi::run("CREATE TABLE p0 (id int, k int, body text, flag boolean); ").unwrap();
        assert!(outcome("SELECT bitbm25.match_bound_part('w1', 'w1', 'p0'::regclass, 'p_idx'::regclass, 1::int2)").contains("==> on a row of \"p0\", which has no index under \"p_idx\""));
    }

    /// Every query form, on each row: the select list's answer is WHERE's, or both raise the same.
    /// The queries are the TIN comparison's, over its texts, as five indexes read them.
    #[pg_test]
    fn every_query_form_equals_the_index() {
        let texts: Vec<String> = include_str!("../../fixtures/tin-analysis/corpus.txt").lines().map(String::from).collect();
        Spi::run("CREATE TABLE docs (id int, body text)").unwrap();
        for (i, text) in texts.iter().enumerate() {
            Spi::run_with_args("INSERT INTO docs VALUES ($1, $2)", &[(i as i32 + 1).into(), text.as_str().into()]).unwrap();
        }
        Spi::run("INSERT INTO docs VALUES (0, ''), (-1, NULL); INSERT INTO docs SELECT 1000 + n, t FROM bitbm25.test_corpus(300, 41, 40) WITH ORDINALITY AS c(t, n)").unwrap();
        let mut checked = (0, 0);
        let mut check = |table: &str, q: &str| {
            let q = pgrx::spi::quote_literal(q);
            let digest = "coalesce(string_agg(id::text, ',' ORDER BY id), 'none')";
            let want = outcome(&format!("SELECT {digest} FROM {table} WHERE body ==> {q}"));
            // (rows whose document isn't NULL have an answer)
            let got = outcome(&format!("SELECT {digest} || CASE WHEN count(*) FILTER (WHERE m IS NULL AND body IS NOT NULL) > 0 THEN ' and NULLs' ELSE '' END FROM (SELECT id, body, body ==> {q} AS m FROM {table} OFFSET 0) s WHERE m OR m IS NULL AND body IS NOT NULL"));
            assert_eq!(got, want, "{table}: {q}");
            if want.starts_with("gives ") { checked.0 += 1 } else { checked.1 += 1 }
        };
        let options = ["positions = true", "tokenizer = 'whitespace', positions = true", "positions = true, position_gaps = 'preserve'", "positions = true, position_gaps = 'collapse'", "positions = false"];
        for (i, with) in options.iter().enumerate() {
            Spi::run(&format!("CREATE TABLE docs{i} AS SELECT * FROM docs; CREATE INDEX ON docs{i} USING bitbm25 (body) WITH ({with}); ANALYZE docs{i}")).unwrap();
            for line in include_str!("../t/lead_queries.txt").lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
                check(&format!("docs{i}"), line.split('\t').nth(1).expect("a query"));
            }
        }
        // TIN's analysis options
        for long in ["truncate", "discard"] {
            for graphemes in ["retain", "discard"] {
                for gaps in ["collapse", "preserve"] {
                    let table = format!("a_{long}_{graphemes}_{gaps}");
                    Spi::run(&format!("CREATE TABLE {table} AS SELECT * FROM docs WHERE id < 1100; CREATE INDEX ON {table} USING bitbm25 (body) WITH (long_tokens = '{long}', graphemes = '{graphemes}', max_token_bytes = 4, position_gaps = '{gaps}', positions = true)")).unwrap();
                    for line in include_str!("../t/lead_analysis_queries.txt").lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
                        check(&table, line.split('\t').nth(1).expect("a query"));
                    }
                }
            }
        }
        assert!(checked.0 > 800 && checked.1 > 20, "{checked:?} queries answered and refused");
    }

    /// Which index reads the document: a partial one only where WHERE (or a policy) implies its
    /// predicate, never a retired one, and none where two read it differently.
    #[pg_test]
    fn the_index_that_reads_the_document() {
        const NONE: &str = "0A000 ==> has no bitbm25 index to read its left side with";
        Spi::run("CREATE TABLE c (id int, live boolean, body text); INSERT INTO c VALUES (1, true, 'Alpha,beta'), (2, false, 'beta'); CREATE INDEX c_live ON c USING bitbm25 (body) WHERE live").unwrap();
        let all = "SELECT string_agg((body ==> 'beta')::text, ',' ORDER BY id) FROM c";
        assert_eq!(outcome(all), NONE);
        assert_eq!(outcome(&format!("{all} WHERE live")), "gives true");
        assert_eq!(outcome("SELECT string_agg(coalesce((c.body ==> 'beta')::text, '-'), ',' ORDER BY g) FROM generate_series(1, 2) g LEFT JOIN c ON c.id = g AND c.live"), "gives true,-");
        assert_eq!(outcome("SELECT string_agg((c.body ==> 'beta')::text, ',') FROM c FULL JOIN (SELECT 1 AS id) o ON o.id = c.id AND c.live"), NONE);
        // a second index that reads the text alike, then one that doesn't
        Spi::run("CREATE INDEX c_all ON c USING bitbm25 (body, id)").unwrap();
        assert_eq!(outcome(all), "gives true,true");
        Spi::run("CREATE INDEX c_ws ON c USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        assert_eq!(outcome(all), NONE);
        Spi::run("ALTER INDEX c_all SET (retired = true); ALTER INDEX c_live SET (retired = true)").unwrap();
        assert_eq!(outcome(all), "gives false,true");
        Spi::run("ALTER INDEX c_all RESET (retired); ALTER INDEX c_ws SET (retired = true)").unwrap();
        assert_eq!(outcome(all), "gives true,true");
        // of two that differ in the positions they keep, the one that has them answers phrases
        let phrase = all.replace("beta", "\"alpha beta\"");
        assert!(outcome(&phrase).contains("position"), "{}", outcome(&phrase));
        Spi::run("DROP INDEX c_ws; CREATE INDEX c_pos ON c USING bitbm25 (body) WITH (positions = true)").unwrap();
        assert_eq!((outcome(all).as_str(), outcome(&phrase).as_str()), ("gives true,true", "gives true,false"));
        // position gaps change a phrase's answer
        Spi::run("CREATE INDEX c_gaps ON c USING bitbm25 (body) WITH (positions = true, position_gaps = 'preserve')").unwrap();
        assert_eq!(outcome(all), NONE);
        // a partitioned table's two indexes agree at the top, but not in a partition
        Spi::run(
            "CREATE TABLE cp (id int, body text) PARTITION BY RANGE (id); CREATE TABLE cp1 PARTITION OF cp FOR VALUES FROM (0) TO (10); INSERT INTO cp VALUES (1, 'Alpha,beta');
             CREATE INDEX cp_a ON cp USING bitbm25 (body); CREATE INDEX cp_b ON ONLY cp USING bitbm25 (body); CREATE INDEX cp1_b ON cp1 USING bitbm25 (body) WITH (tokenizer = 'whitespace')",
        )
        .unwrap();
        assert_eq!(outcome("SELECT body ==> 'beta' FROM cp"), "gives true");
        Spi::run("ALTER INDEX cp_b ATTACH PARTITION cp1_b").unwrap();
        assert_eq!(outcome("SELECT body ==> 'beta' FROM cp"), NONE);
    }

    /// What stays an error, with the words that say why.
    #[pg_test]
    fn what_no_index_reads_is_refused() {
        const NONE: &str = "0A000 ==> has no bitbm25 index to read its left side with";
        Spi::run(
            "CREATE TABLE bare (id int, body text); INSERT INTO bare VALUES (1, 'x'); CREATE TABLE t (id int, body text); INSERT INTO t VALUES (1, 'x'); CREATE INDEX t_idx ON t USING bitbm25 (body);
             CREATE TABLE old (id int, body text); CREATE TABLE young () INHERITS (old); INSERT INTO young VALUES (1, 'x'); CREATE INDEX ON old USING bitbm25 (body); CREATE INDEX ON young USING bitbm25 (body)",
        )
        .unwrap();
        for sql in [
            "SELECT body ==> 'x' FROM bare",
            "SELECT 'x'::text ==> 'x'",
            "SELECT upper(body) ==> 'x' FROM t",
            "SELECT max(body) ==> 'x' FROM t",
            "SELECT body ==> 'x' FROM old",
            "SELECT s.body ==> 'x' FROM (SELECT max(body) AS body FROM t) s",
            "SELECT body ==> 'x' FROM (SELECT body FROM t UNION ALL SELECT body FROM t) u",
        ] {
            assert_eq!(outcome(sql), NONE, "{sql}");
        }
        assert_eq!(outcome("SELECT body ==> 'x' FROM ONLY old UNION ALL SELECT body ==> 'x' FROM t LIMIT 1"), NONE, "a flattened UNION ALL's arm");
        // a row must reach it: a statement that never evaluates it runs
        assert_eq!(outcome("SELECT count(CASE WHEN id > 1 THEN body ==> 'x' END) FROM bare"), "gives 0");
        // a query the parser refuses is refused at the first row that has a document
        assert_eq!(outcome("SELECT body ==> '(' FROM t"), outcome("SELECT 1 FROM t WHERE body ==> '('"));
    }

    /// Postgres prices a FILTER by its own copy of the expression: a `==>` costs a match there too,
    /// not one operator, so workers share a count that few rows would not be worth them for.
    #[pg_test]
    fn a_filter_costs_its_matches() {
        t_table();
        let total = |sql: &str| {
            let p = Spi::get_one::<pgrx::Json>(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap().unwrap().0;
            p[0]["Plan"]["Total Cost"].as_f64().unwrap()
        };
        Spi::run("SET max_parallel_workers_per_gather = 0; SET bitbm25.enable_aggregate_scan = off").unwrap();
        let (plain, filtered) = (total("SELECT count(*) FROM t"), total(&format!("SELECT count(*) FILTER (WHERE body ==> '{Q}') FROM t")));
        // 3,000 rows at 6,000 operators of 0.0025 a match
        assert!(filtered - plain > 40_000.0, "{plain} with no FILTER, {filtered} with it");
        assert!(filtered - plain < 50_000.0, "{plain} with no FILTER, {filtered} with it");
        Spi::run("SET max_parallel_workers_per_gather = 2; SET min_parallel_table_scan_size = 0; SET parallel_setup_cost = 1000").unwrap();
        let p = plan("COSTS OFF", &format!("SELECT count(*) FILTER (WHERE body ==> '{Q}') FROM t"));
        assert!(p.contains("Partial Aggregate"), "{p}");
        assert!(!plan("COSTS OFF", "SELECT count(*) FILTER (WHERE body = 'w1') FROM t").contains("Partial"));
    }

    /// A FILTER the index computes is planned as it always was: the index's aggregate alone, its
    /// `==>` a leaf of the scan's tree, through whichever index of those that agree.
    #[pg_test]
    fn a_filter_the_index_computes_stays_there() {
        t_table();
        Spi::run("CREATE INDEX t_both ON t USING bitbm25 (body, k, id)").unwrap();
        // (t_both covers k; the match is bound to t_idx, the older one)
        for sql in [
            "SELECT k, count(*), sum(id) FILTER (WHERE {m}) FROM t WHERE body ==> 'w2' AND k >= 0 GROUP BY k ORDER BY k",
            "SELECT count(*) FILTER (WHERE NOT {m} OR k = 1) FROM t WHERE body ==> 'w2' AND k >= 0",
            "SELECT id, count(*) FILTER (WHERE {m}) OVER () FROM t WHERE body ==> 'w2' AND k >= 0 ORDER BY bitbm25.score(ctid) DESC, id LIMIT 5",
        ] {
            let (got, want) = both(sql);
            let p = verbose(&got);
            assert!(p.contains("Custom Scan (bitbm25 count)") && !p.contains("Aggregate") && !p.contains("WindowAgg"), "{got}\n{p}");
            let bound = Spi::get_one::<pg_sys::Oid>("SELECT 't_idx'::regclass::oid").unwrap().unwrap();
            // (a window's value prints as a placeholder, not as the function it stands for)
            assert!(p.contains(&format!("'{}'::oid", bound.to_u32())) || p.contains("bitbm25.window_value("), "{got}\n{p}");
            assert_eq!(rows(&got), rows(&want), "{got}");
        }
    }

    // ---- the aggregate from the whole index ----

    /// `sql`'s rows from the index's aggregate, from Postgres's over each row, and by the
    /// reference, which are one; and whether the planner took the index's by its cost.
    fn three_ways(sql: &str) -> bool {
        let (got, want) = both(sql);
        let took = plan("COSTS OFF", &got).contains("Custom Scan (bitbm25 count)");
        let first = rows(&got);
        Spi::run("SET bitbm25.enable_aggregate_scan = off").unwrap();
        let p = plan("COSTS OFF", &got);
        assert!(!p.contains("bitbm25 count"), "{p}");
        let second = rows(&got);
        Spi::run("RESET bitbm25.enable_aggregate_scan").unwrap();
        assert_eq!(first, second, "{got}: the index's rows, then Postgres's");
        assert_eq!(first, rows(&want), "{got}");
        took
    }

    /// With no WHERE, or one that no scan of the index is left for, an aggregate whose FILTER
    /// searches is computed from every row the index holds, when it holds every row they read.
    #[pg_test]
    fn aggregates_of_the_whole_index() {
        t_table();
        // text alone, NULL in some rows: only what asks for a match in each aggregate
        assert!(three_ways("SELECT count(*) FILTER (WHERE {m}) FROM t"));
        assert!(three_ways("SELECT count(*) FILTER (WHERE NOT {m}), count(*) FILTER (WHERE {m}) FROM t HAVING count(*) FILTER (WHERE {m}) > 0"));
        assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t"));
        assert!(!three_ways("SELECT count(*) FILTER (WHERE {m}) FROM t HAVING count(*) > 0"));
        // (nor does an index of an expression hold them, whatever its column says)
        Spi::run("CREATE TABLE expr_t (id int, body text NOT NULL); INSERT INTO expr_t SELECT id, coalesce(body, 'none') FROM t; CREATE INDEX ON expr_t USING bitbm25 ((nullif(body, 'none')))").unwrap();
        let sql = "SELECT count(*), count(*) FILTER (WHERE nullif(body, 'none') ==> 'w1') FROM expr_t";
        assert!(!plan("COSTS OFF", sql).contains("bitbm25"));
        assert_eq!(rows(sql), [format!("(3000,{})", rows("SELECT id FROM t WHERE body ==> 'w1'").len())]);
        // the same table, its text never NULL
        Spi::run("CREATE TABLE full_t AS SELECT * FROM t WHERE body IS NOT NULL; CREATE INDEX ON full_t USING bitbm25 (body); ANALYZE full_t").unwrap();
        assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM full_t"));
        Spi::run("ALTER TABLE full_t ALTER body SET NOT NULL").unwrap();
        assert!(three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM full_t"));
        // a plan made while it was NOT NULL is made again when it no longer is; a constraint that
        // isn't validated says nothing of the rows there
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE whole AS SELECT count(*), count(*) FILTER (WHERE body ==> 'w1') FROM full_t").unwrap();
        let counted = |all: i64| assert_eq!(Spi::get_one::<i64>("EXECUTE whole").unwrap().unwrap(), all);
        counted(2940);
        Spi::run("ALTER TABLE full_t ALTER body DROP NOT NULL; INSERT INTO full_t VALUES (0, 0, NULL)").unwrap();
        counted(2941);
        #[cfg(feature = "pg18")]
        {
            Spi::run("ALTER TABLE full_t ADD CONSTRAINT said NOT NULL body NOT VALID").unwrap();
            counted(2941);
            assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM full_t"));
        }
        // a varchar column's text
        Spi::run("CREATE TABLE vc (id int, body varchar(60) NOT NULL); INSERT INTO vc SELECT id, body FROM t WHERE body IS NOT NULL; CREATE INDEX ON vc USING bitbm25 (body); ANALYZE vc").unwrap();
        assert!(three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM vc"));
        // an index that covers another column holds every row, those without a text too
        Spi::run("CREATE INDEX t_more ON t USING bitbm25 (body, k, id)").unwrap();
        for sql in [
            "SELECT count(*), count(*) FILTER (WHERE {m}), count(*) FILTER (WHERE NOT {m}) FROM t",
            "SELECT count(*), count(*) FILTER (WHERE {m}) FROM t WHERE id > 0",
            "SELECT count(*), sum(id) FILTER (WHERE {m} AND k < 3), max(id) FILTER (WHERE {m}), array_agg(id ORDER BY id) FILTER (WHERE {m} AND id < 99) FROM t",
            "SELECT k, count(*), count(*) FILTER (WHERE {m}) FROM t GROUP BY k ORDER BY k",
            "SELECT k, avg(id) FILTER (WHERE {m}) FROM t WHERE k <> 2 GROUP BY k HAVING count(*) FILTER (WHERE {m}) > 70 ORDER BY k",
        ] {
            assert!(three_ways(sql), "{sql}");
        }
        // no scan narrowed it: EXPLAIN says so
        let p = plan("COSTS OFF", &both("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t").0);
        assert!(p.contains("Predicate: true") && p.contains("Index: t_more"), "{p}");
        // rows still pending in the index, changed and deleted ones
        Spi::run("INSERT INTO t SELECT id + 5000, k, body FROM t WHERE id <= 60; INSERT INTO hits SELECT id + 5000 FROM hits WHERE id <= 60; DELETE FROM t WHERE id % 11 = 0; UPDATE t SET k = 1 WHERE id % 13 = 0").unwrap();
        assert!(three_ways("SELECT k, count(*), count(*) FILTER (WHERE {m}) FROM t GROUP BY k ORDER BY k"));
        // a dis-max whose tie-breaker splits its leaves, after other FILTERs' leaves and a WHERE's
        let dismax = "SELECT count(*) FILTER (WHERE body ==> 'w1'), count(*) FILTER (WHERE body ==> 'w2'), count(*) FILTER (WHERE bitbm25.disjunction_max(ARRAY[body ==> 'w3', body ==> 'w1'], 0.3)) FROM t";
        for w in ["", " WHERE body ==> 'w1 OR w2' AND NOT body ==> 'w5'"] {
            let sql = format!("{dismax}{w}");
            let got = rows(&sql);
            assert_eq!(got, rows(&sql.replace("bitbm25.disjunction_max(ARRAY[body ==> 'w3', body ==> 'w1'], 0.3)", "body ==> 'w3 OR w1'")), "{sql}");
            assert!(plan("COSTS OFF", &sql).contains("bitbm25 count"), "{sql}");
        }
        // few rows
        Spi::run("CREATE TABLE few (LIKE t INCLUDING ALL)").unwrap();
        fill("few", 10);
        Spi::run("ANALYZE few").unwrap();
        for w in ["", "WHERE id > 0", "WHERE k >= 0"] {
            assert!(three_ways(&format!("SELECT count(*), count(*) FILTER (WHERE {{m}}) FROM few {w}")), "{w}");
        }
        // what holds no ==> plans as ever
        for sql in ["SELECT count(*) FROM t", "SELECT count(*), max(id) FILTER (WHERE k = 1) FROM t", "SELECT k, count(*) FROM t GROUP BY k"] {
            assert!(!plan("COSTS OFF", sql).contains("bitbm25"), "{sql}");
        }
    }

    /// Where the index's aggregate would miss rows or show hidden ones, each row is tested instead.
    #[pg_test]
    fn aggregates_the_index_leaves_to_postgres() {
        t_table();
        Spi::run("DROP INDEX t_idx; CREATE INDEX t_part ON t USING bitbm25 (body, k, id) WHERE k < 3").unwrap();
        assert!(three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t WHERE k < 3"));
        assert!(outcome("SELECT count(*) FILTER (WHERE body ==> 'w1') FROM t").starts_with("0A000"), "a partial index that WHERE doesn't imply");
        Spi::run("CREATE INDEX t_more ON t USING bitbm25 (body, k, id)").unwrap();
        // a condition the index doesn't cover, a sample, an expression it doesn't compute
        assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t WHERE flag IS NULL"));
        assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t TABLESAMPLE SYSTEM (100)"));
        assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m} AND flag IS NULL) FROM t"));
        // more groups than work_mem holds, and no page all-visible: the index's all the same, over
        // temporary files, which cost less than a match a row
        Spi::run("SET work_mem = '64kB'").unwrap();
        assert!(three_ways("SELECT id, count(*), count(*) FILTER (WHERE {m}) FROM t GROUP BY id ORDER BY id"));
        assert!(three_ways("SELECT count(*), count(DISTINCT id) FILTER (WHERE NOT {m}) FROM t"));
        Spi::run("RESET work_mem").unwrap();
        // a policy that hides rows; the owner, whom none restricts
        Spi::run("ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY odd ON t USING (id % 2 = 1); CREATE ROLE reader; GRANT SELECT ON t, hits TO reader; SET ROLE reader").unwrap();
        assert!(!three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t"));
        let seen: i64 = Spi::get_one("SELECT count(*) FROM t").unwrap().unwrap();
        Spi::run("RESET ROLE").unwrap();
        assert_eq!(seen, 1500);
        assert!(three_ways("SELECT count(*), count(*) FILTER (WHERE {m}) FROM t"));
    }

    /// A jsonb path: rows without it are in the index all the same, and one deeper than the index
    /// goes is tested on each row, beside a WHERE too.
    #[pg_test]
    fn aggregates_over_jsonb_paths() {
        let deep = |leaf: &str| (0..21).rev().fold(format!("\"{leaf}\""), |v, i| format!("{{\"p{i}\": {v}}}"));
        let path = (0..20).map(|i| format!("->'p{i}'")).collect::<String>() + "->>'p20'";
        Spi::run(&format!(
            "CREATE TABLE js (id int, body text, meta jsonb); CREATE INDEX js_idx ON js USING bitbm25 (body, meta);
             INSERT INTO js SELECT g, 'x', CASE g % 4 WHEN 0 THEN NULL WHEN 1 THEN '{{\"k\": \"red one\"}}' WHEN 2 THEN '{{\"k\": null}}' ELSE '{}' END::jsonb FROM generate_series(1, 400) g; ANALYZE js",
            deep("red two")
        ))
        .unwrap();
        for w in ["", "WHERE body ==> 'x'"] {
            let near = format!("SELECT count(*), count(*) FILTER (WHERE meta->>'k' ==> 'red'), count(*) FILTER (WHERE NOT meta->>'k' ==> 'two') FROM js {w}");
            assert!(plan("COSTS OFF", &near).contains("bitbm25 count"), "{}", plan("COSTS OFF", &near));
            assert_eq!(rows(&near), ["(400,100,100)"], "{w}");
            let far = format!("SELECT count(*), count(*) FILTER (WHERE meta{path} ==> 'two') FROM js {w}");
            assert!(!plan("COSTS OFF", &far).contains("bitbm25 count"), "{}", plan("COSTS OFF", &far));
            assert_eq!(rows(&far), ["(400,100)"], "{w}");
        }
    }

    /// `==> ANY (SELECT ..)` where Postgres keeps the subquery beside the scan, and tests each of its rows:
    /// under NOT, in an OR, in ON, correlated, and over partitions. The reference asks for an array of them.
    #[pg_test]
    fn any_of_a_subquery_beside_the_scan() {
        t_table();
        Spi::run("CREATE TABLE asked (id int, q text); INSERT INTO asked VALUES (1, 'w1'), (1, 'w2 AND w3'), (2, 'nosuch'), (3, NULL), (3, 'w5'); ANALYZE asked").unwrap();
        for sql in [
            "SELECT id FROM t WHERE NOT ({t.body} ==> {SELECT q FROM asked WHERE id < 3}) ORDER BY id",
            "SELECT id FROM t WHERE NOT ({t.body} ==> {SELECT q FROM asked}) ORDER BY id",
            "SELECT id FROM t WHERE NOT ({t.body} ==> {SELECT q FROM asked WHERE id > 9}) ORDER BY id",
            "SELECT id FROM t WHERE k = 1 OR {t.body} ==> {SELECT q FROM asked} ORDER BY id",
            "SELECT id FROM t WHERE body ==> 'w0 OR w1' AND NOT ({t.body} ==> {SELECT q FROM asked WHERE id < 3}) ORDER BY id",
            "SELECT count(*) FROM t WHERE NOT ({t.body} ==> {SELECT q FROM asked WHERE id < 3})",
            "SELECT o.id, t.id FROM o LEFT JOIN t ON t.id = o.id AND NOT ({t.body} ==> {SELECT q FROM asked WHERE id < 3}) ORDER BY 1, 2",
        ] {
            let of = |any: &str, end: &str| sql.replace("{t.body}", "t.body").replace("==> {", any).replace('}', end);
            let (got, want) = (of("==> ANY (", ")"), of("==> ANY (ARRAY(", "))"));
            assert!(verbose(&got).contains("SubPlan"), "{}", verbose(&got));
            assert_eq!(rows(&got), rows(&want), "{got}\n{}", verbose(&got));
            // (a NULL query leaves NOT nothing that is true)
            assert_eq!(rows(&got).is_empty(), sql.contains("WHERE NOT ({t.body} ==> {SELECT q FROM asked})"), "{got}");
        }
        // (an array can't be of the row's own)
        Spi::run("CREATE TABLE found AS SELECT a.id AS asked, x.id FROM asked a, LATERAL (SELECT id FROM t WHERE body ==> a.q OFFSET 0) x").unwrap();
        let own = "SELECT id FROM t WHERE k < 0 OR body ==> ANY (SELECT q FROM asked a WHERE a.id = t.k % 3 + 1) ORDER BY id";
        assert!(verbose(own).contains("SubPlan"), "{}", verbose(own));
        assert_eq!(rows(own), rows("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM found f WHERE f.id = t.id AND f.asked = t.k % 3 + 1) ORDER BY id"));
        assert!(!rows(own).is_empty());
        // one with a query of its own, whose answer is compared, stays the scan's
        Spi::run("CREATE TABLE flag (f boolean); INSERT INTO flag VALUES (true); ANALYZE flag").unwrap();
        let fixed = "SELECT id FROM t WHERE k = 1 OR (body ==> 'w1') IN (SELECT f FROM flag) ORDER BY id";
        assert!(!verbose(fixed).contains("match_bound("), "{}", verbose(fixed));
        assert_eq!(rows(fixed), rows("SELECT id FROM t WHERE k = 1 OR body ==> 'w1' ORDER BY id"));
        // a policy's
        let kept = rows("SELECT id FROM t WHERE NOT (body ==> ANY (ARRAY(SELECT q FROM asked WHERE id < 3))) ORDER BY id");
        Spi::run("ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY unasked ON t USING (NOT (body ==> ANY (SELECT q FROM asked WHERE id < 3))); CREATE ROLE reader; GRANT SELECT ON t, asked TO reader; SET ROLE reader").unwrap();
        let (seen, searched) = (rows("SELECT id FROM t ORDER BY id"), rows("SELECT id FROM t WHERE body ==> 'w0' ORDER BY id"));
        Spi::run("RESET ROLE; DROP POLICY unasked ON t; ALTER TABLE t DISABLE ROW LEVEL SECURITY").unwrap();
        assert_eq!(seen, kept);
        assert_eq!(searched, rows("SELECT id FROM t WHERE body ==> 'w0' AND NOT (body ==> ANY (ARRAY(SELECT q FROM asked WHERE id < 3))) ORDER BY id"));
        // SQL's ALL over a subquery's rows (of an array it is refused), and a parent, whose children's indexes
        // aren't its own
        assert_eq!(rows("SELECT id FROM t WHERE body ==> ALL (SELECT q FROM asked WHERE id = 1) ORDER BY id"), rows("SELECT id FROM t WHERE body ==> 'w1' AND body ==> 'w2 AND w3' ORDER BY id"));
        Spi::run("CREATE TABLE old (id int, body text); CREATE TABLE young () INHERITS (old); INSERT INTO young VALUES (1, 'w1'); CREATE INDEX ON old USING bitbm25 (body); CREATE INDEX ON young USING bitbm25 (body)").unwrap();
        let parent = outcome("SELECT id FROM old WHERE NOT (body ==> ANY (SELECT q FROM asked WHERE id < 3))");
        const REFUSED: [&str; 2] = ["has no bitbm25 index to read its left side with", "needs a bitbm25 index on that column"];
        assert!(REFUSED.iter().any(|m| parent.contains(m)), "{parent}");
        let arms = outcome("SELECT id FROM (SELECT id, body FROM t UNION ALL SELECT id, body FROM t WHERE id < 0) u WHERE NOT (body ==> ANY (SELECT q FROM asked WHERE id < 3))");
        assert!(REFUSED.iter().any(|m| arms.contains(m)), "{arms}");
    }

    /// The same over partitions, each row by its own partition's index. (Apart: tests that make the same tables
    /// in another order can wait for each other.)
    #[pg_test]
    fn any_of_a_subquery_beside_a_scan_of_partitions() {
        p_table();
        let of = |any: &str| format!("SELECT id FROM p WHERE NOT (body ==> ANY ({any})) ORDER BY id");
        let queries = "SELECT q FROM (VALUES ('w1'), ('w2 AND w3')) a (q)";
        assert!(verbose(&of(queries)).contains("SubPlan"), "{}", verbose(&of(queries)));
        assert_eq!(rows(&of(queries)), rows(&of(&format!("ARRAY({queries})"))));
    }

    /// An index whose options changed since it was built is refused outside WHERE as in it.
    #[pg_test]
    fn an_index_to_rebuild_is_refused_outside_where_too() {
        t_table();
        Spi::run("ALTER INDEX t_idx SET (tokenizer = 'whitespace')").unwrap();
        let refused = outcome("SELECT 1 FROM t WHERE body ==> 'w1'");
        assert!(refused.contains("REINDEX"), "{refused}");
        for sql in ["SELECT body ==> 'w1' FROM t", "SELECT count(*), count(*) FILTER (WHERE body ==> 'w1') FROM t", "SELECT count(*) FILTER (WHERE body ==> 'w1') FROM t"] {
            assert_eq!(outcome(sql), refused, "{sql}");
        }
        Spi::run("REINDEX INDEX t_idx").unwrap();
        assert!(outcome("SELECT count(*) FILTER (WHERE body ==> 'w1') FROM t").starts_with("gives "));
    }
}
