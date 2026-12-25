//! Tests of query shape (piece 3): boosts, constants and `AT LEAST` at every leaf, `==> ANY`,
//! `bitbm25.alias`, `bitbm25.disjunction_max`, query text from another relation, several indexes.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn ids(sql: &str) -> Vec<i32> {
        let mut v: Vec<i32> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
        v.sort_unstable();
        v
    }

    /// Pairs of ints, sorted.
    fn pairs(sql: &str) -> Vec<(i32, i32)> {
        let mut v: Vec<(i32, i32)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap())).collect());
        v.sort_unstable();
        v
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

    fn authors_posts() {
        Spi::run(
            "CREATE TABLE authors (id int, topics text); INSERT INTO authors VALUES (1, 'apple'), (2, 'pie'), (3, NULL);
             CREATE TABLE posts (id int, author int, body text);
             INSERT INTO posts VALUES (1, 1, 'apple pie'), (2, 1, 'apple'), (3, 2, 'pie'), (4, 2, NULL), (5, 3, 'tart');
             CREATE INDEX posts_body ON posts USING bitbm25 (body)",
        )
        .unwrap();
    }

    /// A `==>` outside the quals whose text comes from another table: for each pair, whether the
    /// post matches its author's text, NULL where either is.
    #[pg_test]
    fn select_list_match_answers_per_pair() {
        authors_posts();
        let sql = "SELECT a.id, p.id, p.body ==> a.topics FROM authors a, posts p WHERE p.author = a.id ORDER BY 2";
        let got = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<bool>(3).unwrap())).collect::<Vec<_>>());
        assert_eq!(got, [(1, 1, Some(true)), (1, 2, Some(true)), (2, 3, Some(true)), (2, 4, None), (3, 5, None)]);
    }

    /// The same through a subquery's WHERE: for each pair, whether the post matches its author's
    /// text as a constant query would.
    #[pg_test]
    fn select_list_rewrite_returns_the_right_rows() {
        authors_posts();
        let got = pairs("SELECT a.id, p.id FROM authors a, posts p WHERE EXISTS (SELECT 1 FROM posts p2 WHERE p2.id = p.id AND p2.body ==> a.topics) IS TRUE");
        // per author, the constant query's rows
        let mut want = Vec::new();
        for (a, q) in [(1, "apple"), (2, "pie")] {
            for p in ids(&format!("SELECT id FROM posts WHERE body ==> '{q}'")) {
                want.push((a, p));
            }
        }
        want.sort_unstable();
        assert_eq!(want, [(1, 1), (1, 2), (2, 1), (2, 3)]);
        assert_eq!(got, want);
        // as a select-list column too, every pair present once
        let all: i64 = Spi::get_one("SELECT count(*) FROM (SELECT a.id, p.id, EXISTS (SELECT 1 FROM posts p2 WHERE p2.id = p.id AND p2.body ==> a.topics) AS m FROM authors a, posts p) s WHERE m").unwrap().unwrap();
        assert_eq!(all, 4);
    }

    fn explain(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// Task 11: an alias of a column is a field of its own, with its own analysis.
    #[pg_test]
    fn alias_is_its_own_field() {
        Spi::run(
            "CREATE TABLE items (id int, description text); INSERT INTO items VALUES (1, 'shoes'), (2, 'shop'), (3, 'boots');
             CREATE INDEX items_idx ON items USING bitbm25 (description, (bitbm25.alias(description, 'grams')) bitbm25_text_ops (tokenizer = 'ngram', ngram_min = 3, ngram_max = 3))",
        )
        .unwrap();
        assert_eq!(ids("SELECT id FROM items WHERE bitbm25.alias(description, 'grams') ==> 'sho'"), [1, 2]);
        assert_eq!(ids("SELECT id FROM items WHERE description ==> 'sho'"), Vec::<i32>::new());
        let e = explain("SELECT id FROM items WHERE bitbm25.alias(description, 'grams') ==> 'sho'");
        assert!(e.contains("Custom Scan (bitbm25)") && e.contains("Predicate: Leaf 0"), "{e}");
        assert_eq!(Spi::get_one::<String>("SELECT bitbm25.alias('a'::text, 'x')").unwrap().unwrap(), "a");
        assert!(Spi::get_one::<bool>("SELECT bitbm25.alias(NULL::text, 'x') IS NULL").unwrap().unwrap());
        let def = Spi::get_one::<String>("SELECT pg_get_indexdef('items_idx'::regclass)").unwrap().unwrap();
        assert!(def.contains("bitbm25.alias(description, 'grams'::text)"), "{def}");
    }

    /// Task 11: the two settings exist before the prefix is reserved.
    #[pg_test]
    fn gucs_registered_before_reservation() {
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.debug_multi_index").unwrap().unwrap(), "auto");
        assert_eq!(fields("SET bitbm25.debug_multi_index = 'bogus'")[0], "22023");
        assert!(!fields("SET bitbm25.enable_index_probes = off")[0].is_empty(), "a misspelt setting under the reserved prefix is an error");
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.debug_multi_index").unwrap().unwrap(), "intersect");
    }

    /// (id, score) of `sql`'s rows, by id.
    fn id_scores(sql: &str) -> Vec<(i32, f32)> {
        let mut v: Vec<(i32, f32)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap())).collect());
        v.sort_by_key(|x| x.0);
        v
    }

    fn count(sql: &str) -> i64 {
        Spi::get_one::<i64>(sql).unwrap().unwrap()
    }

    /// Task 10: `^N` and `^=c` reach every leaf: the row scan, the count path, the matcher and a
    /// per-row leaf.
    #[pg_test]
    fn boost_and_constant_scores() {
        Spi::run(
            "CREATE TABLE b (id int, body text); INSERT INTO b VALUES (1, 'apple pie'), (2, 'apple'), (3, 'pie pie');
             CREATE INDEX b_idx ON b USING bitbm25 (body) WITH (positions = true);
             CREATE FUNCTION label(int) RETURNS text LANGUAGE sql VOLATILE AS $$ SELECT 'pie^=3' $$",
        )
        .unwrap();
        let sc = |q: &str| id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM b WHERE body ==> '{q}'"));
        // both weigh apple 2: bit for bit
        let (a, b) = (sc("apple^2 pie"), sc("apple apple pie"));
        assert_eq!(a.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), b.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        assert_eq!(sc("pie^=3"), [(1, 3.0), (3, 3.0)]);
        let (neg, plain) = (sc("(apple)^-0.5"), sc("apple"));
        assert_eq!(neg.iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2]);
        for (n, p) in neg.iter().zip(&plain) {
            assert!(n.1 < 0.0 && (n.1 - -0.5 * p.1).abs() <= f32::EPSILON * p.1.abs(), "{n:?} vs -0.5 x {p:?}");
        }
        assert_eq!(sc("*^=0.5"), [(1, 0.5), (2, 0.5), (3, 0.5)]);
        for (q, want) in [("pie^=3", vec![1, 3]), ("(apple)^-0.5", vec![1, 2]), ("*^=0.5", vec![1, 2, 3]), ("apple^2 pie", vec![1])] {
            let n = want.len() as i64;
            let c = format!("SELECT count(*) FROM b WHERE body ==> '{q}'");
            assert!(explain(&c).contains("bitbm25 count"), "{q}: {}", explain(&c));
            assert_eq!(count(&c), n, "{q}: count");
            let m = format!("SELECT id FROM b WHERE body ==> '{q}' OR id < 0");
            assert!(explain(&m).contains("Mode: matcher"), "{q}: {}", explain(&m));
            assert_eq!(ids(&m), want, "{q}: matcher");
        }
        // a per-row leaf whose text holds a constant: the same rows, no error
        assert_eq!(ids("SELECT id FROM b WHERE (body ==> label(id)) IS TRUE"), [1, 3]);
    }

    /// Task 10: the three new TINQL ids reach SQL with their SQLSTATEs, HINTs and carets.
    #[pg_test]
    fn tinql_shape_errors_have_ids() {
        Spi::run("CREATE TABLE e (body text); INSERT INTO e VALUES ('a b'); CREATE INDEX e_idx ON e USING bitbm25 (body) WITH (positions = true)").unwrap();
        for (q, state, id, context, detail) in [
            ("a^10001", "42601", "tinql-boost-out-of-range", Some("character 2: a^10001"), Some("factor = 10001")),
            ("a OR b^=1", "42601", "tinql-constant-not-whole-query", Some("character 6: a OR b^=1"), None),
            ("(AT LEAST 4 OF [a b c d e f g h i]) WITHIN 20", "42601", "tinql-at-least-too-wide", None, Some("combinations = 126")),
            ("a ^2", "42601", "query-syntax", None, None),
        ] {
            let f = fields(&format!("SELECT * FROM e WHERE body ==> '{q}'"));
            assert_eq!(f[0], state, "{q}: {f:?}");
            assert!(f[3].ends_with(&format!("See bitbm25 error {id}.")), "{q}: {f:?}");
            if let Some(c) = context {
                assert!(f[4].contains(&format!("bitbm25 query text, {c}")), "{q}: {f:?}");
            }
            if let Some(d) = detail {
                assert!(f[2].contains(d), "{q}: {f:?}");
            }
        }
    }

    /// Task 10: AT LEAST counts repeats; AT LEAST 0 needs a term; the count path agrees.
    #[pg_test]
    fn at_least_rows() {
        Spi::run("CREATE TABLE al (id int, body text); INSERT INTO al VALUES (1, 'beer'), (2, 'beer wine'), (3, 'wine'), (4, ''), (5, NULL); CREATE INDEX al_idx ON al USING bitbm25 (body)").unwrap();
        assert_eq!(ids("SELECT id FROM al WHERE body ==> 'AT LEAST 2 OF [beer beer wine]'"), [1, 2]);
        assert_eq!(ids("SELECT id FROM al WHERE body ==> 'AT LEAST 0 OF [t1 t2]'"), [1, 2, 3]);
        assert_eq!(ids("SELECT id FROM al WHERE body ==> 'AT LEAST 2 OF [beer wine ale]'"), [2]);
        let c = "SELECT count(*) FROM al WHERE body ==> 'AT LEAST 2 OF [beer wine ale]'";
        assert!(explain(c).contains("bitbm25 count"), "{}", explain(c));
        assert_eq!(count(c), 1);
    }

    /// A wide AT LEAST (10,000 items, min 5,000) plans and runs in bounded time: its estimate
    /// switches to the normal approximation (security review of the selectivity estimate).
    #[pg_test]
    fn wide_at_least_plans_quickly() {
        Spi::run(
            "CREATE TABLE wq (id int, body text); INSERT INTO wq SELECT g, 'w' || g % 10000 || ' w' || (g * 7) % 10000 FROM generate_series(1, 2000) g;
             CREATE INDEX wq_idx ON wq USING bitbm25 (body); SET statement_timeout = '30s'",
        )
        .unwrap();
        let list = (0..10_000).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        let t0 = std::time::Instant::now();
        let plan = explain(&format!("SELECT id FROM wq WHERE body ==> 'AT LEAST 5000 OF [{list}]'"));
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "planned in {:?}", t0.elapsed());
        assert!(plan.contains("Custom Scan (bitbm25)"), "{plan}");
        // two terms a row: none holds 5,000 of them; two of them, every row
        assert_eq!(ids(&format!("SELECT id FROM wq WHERE body ==> 'AT LEAST 5000 OF [{list}]'")), Vec::<i32>::new());
        assert_eq!(count(&format!("SELECT count(*) FROM wq WHERE body ==> 'AT LEAST 2 OF [{list}]'")), 2000);
    }

    // ---- Task 14: ==> with query text from a relation (match_bound) ----

    /// authors (50, topics TINQL; the last NULL), posts (2,000; body, title, note) with bitbm25 on
    /// body and on title, tags (30, label) with bitbm25 on label; ANALYZEd.
    fn join_tables() {
        Spi::run(
            "CREATE TABLE authors (id int, topics text);
             INSERT INTO authors SELECT g, CASE WHEN g = 50 THEN NULL WHEN g % 3 = 0 THEN 'w' || g % 13 || ' OR w' || g % 7 ELSE 'w' || g % 13 END FROM generate_series(1, 50) g;
             CREATE TABLE posts (id int, author int, body text, title text, note text);
             INSERT INTO posts SELECT g, g % 60, CASE WHEN g % 97 = 0 THEN NULL ELSE 'w' || g % 17 || ' w' || (g * 7) % 23 || ' w' || (g * 13) % 31 END, 'w' || g % 11, 'w1' FROM generate_series(1, 2000) g;
             CREATE INDEX posts_body ON posts USING bitbm25 (body);
             CREATE INDEX posts_title ON posts USING bitbm25 (title);
             CREATE TABLE tags (id int, label text);
             INSERT INTO tags SELECT g, 'w' || g % 11 FROM generate_series(1, 30) g;
             CREATE INDEX tags_label ON tags USING bitbm25 (label);
             ANALYZE authors, posts, tags;
             CREATE TEMP TABLE pm AS SELECT 0 AS a, 0 AS p WHERE false;
             CREATE TEMP TABLE tm AS SELECT 0 AS t, 0 AS p WHERE false;",
        )
        .unwrap();
        // the reference: each author's text and each tag's label as a constant query
        let rows: Vec<(i32, Option<String>)> = Spi::connect(|c| c.select("SELECT id, topics FROM authors", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap())).collect());
        for (a, t) in rows {
            if let Some(t) = t {
                Spi::run(&format!("INSERT INTO pm SELECT {a}, id FROM posts WHERE body ==> {}", pgrx::spi::quote_literal(&t))).unwrap();
            }
        }
        let tags: Vec<(i32, String)> = Spi::connect(|c| c.select("SELECT id, label FROM tags", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap())).collect());
        for (t, l) in tags {
            Spi::run(&format!("INSERT INTO tm SELECT {t}, id FROM posts WHERE title ==> {}", pgrx::spi::quote_literal(&l))).unwrap();
        }
        // SQL's value of each ==> from the reference: NULL where either side is NULL
        Spi::run(
            "CREATE FUNCTION pg_temp.body_m(a int, p int) RETURNS bool LANGUAGE sql STABLE AS
               $$ SELECT CASE WHEN (SELECT topics FROM authors WHERE id = a) IS NULL OR (SELECT body FROM posts WHERE id = p) IS NULL THEN NULL
                              ELSE EXISTS (SELECT 1 FROM pm WHERE pm.a = $1 AND pm.p = $2) END $$;
             CREATE FUNCTION pg_temp.title_m(t int, p int) RETURNS bool LANGUAGE sql STABLE AS
               $$ SELECT EXISTS (SELECT 1 FROM tm WHERE tm.t = $1 AND tm.p = $2) $$;
             CREATE FUNCTION pg_temp.title_w1(p int) RETURNS bool LANGUAGE sql STABLE AS
               $$ SELECT (SELECT title FROM posts WHERE id = p) IN ('w1') $$;",
        )
        .unwrap();
    }

    /// A digest of a query's rows (any columns, NULLs included), order-independent.
    fn digest(sql: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT count(*) || ':' || coalesce(md5(string_agg(x::text, ',' ORDER BY x::text)), '') FROM ({sql}) x")).unwrap().unwrap()
    }

    fn verbose(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (VERBOSE, COSTS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    #[pg_test]
    fn join_clause_evaluates_anywhere() {
        join_tables();
        for (q, reference) in [
            ("SELECT a.id, p.id FROM authors a, posts p WHERE p.body ==> a.topics", "SELECT a, p FROM pm"),
            ("SELECT a.id, p.id FROM authors a JOIN posts p ON p.body ==> a.topics AND p.author = a.id", "SELECT pm.a, pm.p FROM pm JOIN posts ON posts.id = pm.p AND posts.author = pm.a"),
        ] {
            assert!(digest(q).starts_with(|c: char| c != '0'), "{q} matches rows");
            assert_eq!(digest(q), digest(reference), "{q}");
            assert!(!verbose(q).contains(" ==> "), "{q}: {}", verbose(q));
        }
    }

    #[pg_test]
    fn three_relation_join() {
        join_tables();
        let q = "SELECT a.id, p.id, t.id FROM authors a, posts p, tags t WHERE p.body ==> a.topics AND t.label ==> p.title";
        // t.label ==> p.title: the post's title as the query on the tag's label
        Spi::run("CREATE TEMP TABLE lm AS SELECT 0 AS t, 0 AS p WHERE false").unwrap();
        let titles: Vec<String> = Spi::connect(|c| c.select("SELECT DISTINCT title FROM posts", None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        for t in titles {
            let lit = pgrx::spi::quote_literal(&t);
            Spi::run(&format!("INSERT INTO lm SELECT tags.id, posts.id FROM tags, posts WHERE posts.title = {lit} AND tags.id IN (SELECT id FROM tags WHERE label ==> {lit})")).unwrap();
        }
        assert_eq!(digest(q), digest("SELECT pm.a, pm.p, lm.t FROM pm JOIN lm ON lm.p = pm.p"));
        assert!(!verbose(q).contains(" ==> "), "{}", verbose(q));
    }

    #[pg_test]
    fn same_row_query_text() {
        Spi::run(
            "CREATE TABLE sr (id int, body text, q text); INSERT INTO sr SELECT g, 'w' || g % 5 || ' w' || g % 7, 'w' || g % 3 FROM generate_series(1, 60) g;
             INSERT INTO sr VALUES (61, 'w1', NULL), (62, NULL, 'w1');
             CREATE INDEX sr_idx ON sr USING bitbm25 (body)",
        )
        .unwrap();
        let mut want = Vec::new();
        for (id, q) in Spi::connect(|c| c.select("SELECT id, q FROM sr WHERE q IS NOT NULL", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap())).collect::<Vec<_>>()) {
            want.extend(ids(&format!("SELECT id FROM sr WHERE id = {id} AND body ==> {}", pgrx::spi::quote_literal(&q))));
        }
        want.sort_unstable();
        assert!(!want.is_empty());
        assert_eq!(ids("SELECT id FROM sr WHERE body ==> q"), want);
        Spi::run("SET bitbm25.enable_matcher_scan = off").unwrap();
        assert_eq!(ids("SELECT id FROM sr WHERE body ==> q"), want);
        assert!(verbose("SELECT id FROM sr WHERE body ==> q").contains("match_bound"));
    }

    /// Review C1: a same-row query text beside another leaf, or a covered filter, is a per-row
    /// residual (its text read from the row), never a leaf read once at the scan's start.
    #[pg_test]
    fn same_row_query_text_beside_leaves() {
        Spi::run(
            "CREATE TABLE sr2 (id int, body text, q text, year int); INSERT INTO sr2 SELECT g, 'w' || g % 5 || ' w' || g % 7, 'w' || g % 3, 2018 + g % 4 FROM generate_series(1, 60) g;
             INSERT INTO sr2 VALUES (61, 'w1', NULL, 2020), (62, NULL, 'w1', 2020);
             CREATE INDEX sr2_idx ON sr2 USING bitbm25 (body, year)",
        )
        .unwrap();
        let mut own = Vec::new();
        for (id, q) in Spi::connect(|c| c.select("SELECT id, q FROM sr2 WHERE q IS NOT NULL", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap())).collect::<Vec<_>>()) {
            own.extend(ids(&format!("SELECT id FROM sr2 WHERE id = {id} AND body ==> {}", pgrx::spi::quote_literal(&q))));
        }
        let w1 = ids("SELECT id FROM sr2 WHERE body ==> 'w1'");
        let y = ids("SELECT id FROM sr2 WHERE year = 2020");
        let and = |a: &[i32], b: &[i32]| a.iter().copied().filter(|x| b.contains(x)).collect::<Vec<_>>();
        let mut or: Vec<i32> = own.iter().chain(&w1).copied().collect();
        or.sort_unstable();
        or.dedup();
        assert_eq!(ids("SELECT id FROM sr2 WHERE body ==> q AND body ==> 'w1'"), and(&own, &w1));
        assert_eq!(ids("SELECT id FROM sr2 WHERE body ==> q OR body ==> 'w1'"), or);
        assert_eq!(ids("SELECT id FROM sr2 WHERE body ==> q AND year = 2020"), and(&own, &y));
        Spi::run("SET enable_seqscan = off").unwrap();
        assert_eq!(ids("SELECT id FROM sr2 WHERE body ==> q AND year = 2020"), and(&own, &y));
        assert_eq!(ids("SELECT id FROM sr2 WHERE body ==> q AND body ==> 'w1'"), and(&own, &w1));
    }

    #[pg_test]
    fn no_rewrite_without_vars() {
        join_tables();
        Spi::run("PREPARE nb(text) AS SELECT id FROM posts WHERE body ==> $1").unwrap();
        for q in [
            "SELECT id FROM posts WHERE body ==> 'w1'",
            "EXECUTE nb('w1')",
            "SELECT a.id, s.id FROM authors a CROSS JOIN LATERAL (SELECT p.id FROM posts p WHERE p.body ==> a.topics ORDER BY p.id LIMIT 3) s",
        ] {
            assert!(!verbose(q).contains("match_bound"), "{q}: {}", verbose(q));
        }
    }

    #[pg_test]
    fn join_clauses_under_every_join_method() {
        join_tables();
        for (q, reference) in [
            ("SELECT p.id, a.id FROM posts p LEFT JOIN authors a ON (p.body ==> a.topics OR p.title ==> 'w1')", "SELECT p.id, a.id FROM posts p LEFT JOIN authors a ON (pg_temp.body_m(a.id, p.id) OR pg_temp.title_w1(p.id))"),
            ("SELECT p.id, a.id FROM posts p JOIN authors a ON (p.body ==> a.topics OR p.title ==> 'w1')", "SELECT p.id, a.id FROM posts p JOIN authors a ON (pg_temp.body_m(a.id, p.id) OR pg_temp.title_w1(p.id))"),
            ("SELECT p.id, a.id FROM posts p LEFT JOIN authors a ON a.id = p.author AND p.title ==> 'w1'", "SELECT p.id, a.id FROM posts p LEFT JOIN authors a ON a.id = p.author AND pg_temp.title_w1(p.id)"),
            ("SELECT p.id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM authors a WHERE a.id = p.author AND p.title ==> 'w1')", "SELECT p.id FROM posts p WHERE NOT EXISTS (SELECT 1 FROM authors a WHERE a.id = p.author AND pg_temp.title_w1(p.id))"),
            ("SELECT a.id, p.id FROM authors a LEFT JOIN posts p ON (p.body ==> a.topics) IS NOT FALSE", "SELECT a.id, p.id FROM authors a LEFT JOIN posts p ON pg_temp.body_m(a.id, p.id) IS NOT FALSE"),
            ("SELECT a.id, p.id FROM authors a LEFT JOIN posts p ON CASE WHEN a.id > 10 THEN p.body ==> a.topics END", "SELECT a.id, p.id FROM authors a LEFT JOIN posts p ON CASE WHEN a.id > 10 THEN pg_temp.body_m(a.id, p.id) END"),
            ("SELECT a.id, p.id, t.id FROM authors a LEFT JOIN posts p ON p.author = a.id LEFT JOIN tags t ON p.title ==> t.label", "SELECT a.id, p.id, t.id FROM authors a LEFT JOIN posts p ON p.author = a.id LEFT JOIN tags t ON pg_temp.title_m(t.id, p.id)"),
            ("SELECT a.id, p.id FROM authors a LEFT JOIN posts p ON p.author = a.id WHERE p.id IS NULL OR p.body ==> a.topics", "SELECT a.id, p.id FROM authors a LEFT JOIN posts p ON p.author = a.id WHERE p.id IS NULL OR pg_temp.body_m(a.id, p.id)"),
        ] {
            let want = digest(reference);
            for off in ["enable_nestloop", "enable_hashjoin", "enable_mergejoin"] {
                Spi::run(&format!("SET {off} = off")).unwrap();
                assert_eq!(digest(q), want, "{off} off: {q}");
                assert!(!verbose(q).contains(" ==> "), "{off} off: {q}: {}", verbose(q));
                Spi::run(&format!("RESET {off}")).unwrap();
            }
        }
    }

    #[pg_test]
    fn without_index_still_raises() {
        join_tables();
        let f = fields("SELECT a.id, p.id FROM authors a, posts p WHERE p.note ==> a.topics");
        assert!(f[3].ends_with("See bitbm25 error operator-without-index."), "{f:?}");
    }

    #[pg_test]
    fn cached_plan_replans() {
        join_tables();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE cj AS SELECT a.id, p.id FROM authors a, posts p WHERE p.body ==> a.topics").unwrap();
        Spi::run("EXECUTE cj").unwrap();
        Spi::run("ALTER INDEX posts_body SET (retired = true)").unwrap();
        let f = fields("EXECUTE cj");
        assert!(f[3].ends_with("See bitbm25 error operator-without-index."), "{f:?}");
    }

    #[pg_test]
    fn full_join_is_postgres_refusal() {
        join_tables();
        let f = fields("SELECT * FROM posts p FULL JOIN authors a ON p.body ==> a.topics");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("FULL JOIN is only supported with merge-joinable or hash-joinable join conditions"), "{f:?}");
    }

    #[pg_test]
    fn match_bound_estimates() {
        join_tables();
        let plan = Spi::get_one::<pgrx::Json>("EXPLAIN (FORMAT JSON) SELECT a.id, p.id FROM authors a, posts p WHERE p.body ==> a.topics").unwrap().unwrap().0;
        let rows = plan[0]["Plan"]["Plan Rows"].as_f64().unwrap();
        assert_eq!(rows, (50.0f64 * 2000.0 * 0.005).round(), "{plan}");
    }

    #[pg_test]
    fn match_bound_called_directly() {
        join_tables();
        Spi::run("CREATE INDEX posts_id ON posts (id)").unwrap();
        let call = |oid: &str, col: i32| fields(&format!("SELECT bitbm25.match_bound('a', 'a', {oid}, {col}::int2)"));
        let f = call("'posts_id'::regclass::oid", 1);
        assert!(f[3].ends_with("See bitbm25 error not-a-bitbm25-index."), "{f:?}");
        let f = call("0::oid", 1);
        assert_eq!(f[0], "42704", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error index-not-found."), "{f:?}");
        let f = call("'posts_body'::regclass::oid", 9);
        assert_eq!(f[0], "22023", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error invalid-input."), "{f:?}");
        assert!(Spi::get_one::<bool>("SELECT bitbm25.match_bound('a', 'a', 'posts_body'::regclass::oid, 1::int2)").unwrap().unwrap());
        assert!(!Spi::get_one::<bool>("SELECT bitbm25.match_bound('a', 'b', 'posts_body'::regclass::oid, 1::int2)").unwrap().unwrap());
    }

    /// QL ruling 34: a `==>` answered row by row (a volatile query text or array, a query text
    /// read from the row) refuses a phrase on a field without positions, as the engine's tree
    /// does, though a matcher could answer it.
    #[pg_test]
    fn row_by_row_phrase_needs_positions() {
        Spi::run(
            "CREATE TABLE np (id int, body text, q text); INSERT INTO np VALUES (1, 'y fruit', '\"y fruit\"');
             CREATE INDEX np_idx ON np USING bitbm25 (body);
             CREATE FUNCTION np_v(t text) RETURNS text VOLATILE LANGUAGE sql AS $$ SELECT t $$;
             CREATE FUNCTION np_a(t text) RETURNS text[] VOLATILE LANGUAGE sql AS $$ SELECT ARRAY[t] $$;
             CREATE FUNCTION np_w(i int, t text) RETURNS text VOLATILE LANGUAGE sql AS $$ SELECT t $$",
        )
        .unwrap();
        let tree = fields("SELECT id FROM np WHERE body ==> '\"y fruit\"'");
        assert_eq!(tree[1], "phrase queries need segments that store positions");
        for sql in [
            "SELECT id FROM np WHERE body ==> 'fruit' AND body ==> np_v('\"y fruit\"')",
            "SELECT id FROM np WHERE body ==> 'fruit' AND (body ==> np_w(id, '\"y fruit\"')) IS TRUE",
            "SELECT id FROM np WHERE body ==> 'fruit' AND body ==> ANY (np_a('\"y fruit\"'))",
            "SELECT id FROM np WHERE body ==> q",
            "SELECT bitbm25.match_bound('y fruit', '\"y fruit\"', 'np_idx'::regclass::oid, 1::int2)",
        ] {
            assert_eq!(fields(sql)[..2], tree[..2], "{sql}");
        }
    }

    // ---- Task 12: ==> ANY (..) ----

    /// a: text-only index on body; ak: body plus a keyword column (holds every row).
    fn any_tables() {
        Spi::run(
            "CREATE TABLE a (id int, body text, note int); INSERT INTO a VALUES (1, 'apple pie', NULL), (2, 'apple', NULL), (3, 'pie', NULL), (4, '', NULL), (5, NULL, NULL);
             CREATE INDEX a_idx ON a USING bitbm25 (body);
             CREATE TABLE ak (id int, body text, tag text, note int); INSERT INTO ak SELECT id, body, 't', NULL FROM a;
             CREATE INDEX ak_idx ON ak USING bitbm25 (body, tag bitbm25_keyword_ops)",
        )
        .unwrap();
    }

    #[pg_test]
    fn any_rows_and_scores() {
        any_tables();
        let q = "SELECT id, bitbm25.score(ctid) FROM a WHERE body ==> ANY(ARRAY['apple', 'apple pie'])";
        assert_eq!(id_scores(q).iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2]);
        let want = id_scores("SELECT id, bitbm25.score(ctid) FROM a WHERE body ==> 'apple OR (apple pie)'");
        assert_eq!(id_scores(q).iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), want.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        assert!(explain("SELECT id FROM a WHERE body ==> ANY(ARRAY['apple', 'apple pie'])").contains("Custom Scan (bitbm25)"));
    }

    #[pg_test]
    fn any_three_values() {
        any_tables();
        // SQL's own = ANY over the five rows, per array: TRUE / FALSE / UNKNOWN
        let cases: [(&str, [&[i32]; 3]); 4] = [
            ("ARRAY['apple']", [&[1, 2], &[3, 4], &[5]]),
            ("ARRAY['apple', NULL]", [&[1, 2], &[], &[3, 4, 5]]),
            ("'{}'::text[]", [&[], &[1, 2, 3, 4, 5], &[]]),
            ("NULL::text[]", [&[], &[], &[1, 2, 3, 4, 5]]),
        ];
        for t in ["a", "ak"] {
            for (arr, [tr, fa, un]) in cases {
                let leaf = format!("(body ==> ANY({arr}))");
                for (test, want) in [("IS TRUE", tr), ("IS FALSE", fa), ("IS UNKNOWN", un)] {
                    assert_eq!(ids(&format!("SELECT id FROM {t} WHERE {leaf} {test}")), want.to_vec(), "{t}: {leaf} {test}");
                    // the matcher
                    assert_eq!(ids(&format!("SELECT id FROM {t} WHERE {leaf} {test} OR note < 0")), want.to_vec(), "{t} matcher: {leaf} {test}");
                }
                assert_eq!(ids(&format!("SELECT id FROM {t} WHERE {leaf}")), tr.to_vec(), "{t}: {leaf}");
                assert_eq!(count(&format!("SELECT count(*) FROM {t} WHERE {leaf}")), tr.len() as i64, "{t} count: {leaf}");
                assert_eq!(ids(&format!("SELECT id FROM {t} WHERE NOT {leaf}")), fa.to_vec(), "{t}: NOT {leaf}");
                // review C2: a count answered in the index applies the same three values
                assert_eq!(count(&format!("SELECT count(*) FROM {t} WHERE NOT {leaf}")), fa.len() as i64, "{t} count: NOT {leaf}");
            }
            // a parameter, generic plan
            Spi::run(&format!("SET plan_cache_mode = force_generic_plan; PREPARE p{t}(text[]) AS SELECT id FROM {t} WHERE (body ==> ANY($1)) IS UNKNOWN")).unwrap();
            assert_eq!(ids(&format!("EXECUTE p{t}(ARRAY['apple', NULL])")), [3, 4, 5], "{t} generic");
            Spi::run(&format!("PREPARE c{t}(text[]) AS SELECT count(*) FROM {t} WHERE NOT (body ==> ANY($1))")).unwrap();
            assert_eq!(count(&format!("EXECUTE c{t}(ARRAY['apple', NULL])")), 0, "{t} generic count");
            assert_eq!(count(&format!("EXECUTE c{t}(ARRAY['apple'])")), 2, "{t} generic count");
            Spi::run("RESET plan_cache_mode").unwrap();
        }
    }

    #[pg_test]
    fn empty_parameter_array_plans() {
        any_tables();
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE ea(text[]) AS SELECT id FROM a WHERE NOT (body ==> ANY($1)); PREPARE eak(text[]) AS SELECT id FROM ak WHERE NOT (body ==> ANY($1))").unwrap();
        assert!(explain("EXECUTE ea('{}')").contains("Mode: matcher"), "{}", explain("EXECUTE ea('{}')"));
        assert_eq!(ids("EXECUTE ea('{}')"), [1, 2, 3, 4, 5]);
        assert!(!explain("EXECUTE eak('{}')").contains("Mode: matcher"), "{}", explain("EXECUTE eak('{}')"));
        assert_eq!(ids("EXECUTE eak('{}')"), [1, 2, 3, 4, 5]);
        assert_eq!(ids("EXECUTE eak(ARRAY['apple'])"), [3, 4]);
    }

    #[pg_test]
    fn any_const_folding() {
        any_tables();
        assert_eq!(ids("SELECT id FROM a WHERE body ==> ANY('{}'::text[])"), Vec::<i32>::new());
        assert!(explain("SELECT id FROM a WHERE body ==> ANY('{}'::text[])").contains("Predicate: false"), "{}", explain("SELECT id FROM a WHERE body ==> ANY('{}'::text[])"));
        assert_eq!(ids("SELECT id FROM a WHERE NOT (body ==> ANY('{}'::text[]))"), [1, 2, 3, 4, 5]);
    }

    #[pg_test]
    fn array_forms_refused() {
        any_tables();
        Spi::run("ALTER TABLE a ADD COLUMN arr text[]; CREATE TABLE qa (id int, arr text[])").unwrap();
        for q in [
            "SELECT id FROM a WHERE body ==> ALL(ARRAY['a'])",
            "SELECT id FROM a WHERE (body ==> ALL(ARRAY['a'])) IS FALSE",
            "SELECT a.id FROM a, qa WHERE a.body ==> ANY(qa.arr)",
            "SELECT id FROM a WHERE body ==> ANY(arr)",
        ] {
            let f = fields(&format!("EXPLAIN {q}"));
            assert_eq!(f[0], "0A000", "{q}: {f:?}");
            assert!(f[3].ends_with("See bitbm25 error query-array-form-unsupported."), "{q}: {f:?}");
        }
        let f = fields("SELECT id FROM a WHERE body ==> ANY(ARRAY['a^=1'])");
        assert_eq!(f[0], "42601", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error tinql-constant-not-whole-query."), "{f:?}");
    }

    #[pg_test]
    fn volatile_array_per_row() {
        any_tables();
        Spi::run("CREATE FUNCTION pick() RETURNS text[] LANGUAGE sql VOLATILE AS $$ SELECT ARRAY['apple', NULL] $$").unwrap();
        assert_eq!(ids("SELECT id FROM a WHERE (body ==> ANY(pick())) IS TRUE"), [1, 2]);
        assert_eq!(ids("SELECT id FROM a WHERE (body ==> ANY(pick())) IS UNKNOWN"), [3, 4, 5]);
    }

    // ---- Task 13: bitbm25.disjunction_max ----

    fn dismax_table() {
        Spi::run(
            "CREATE TABLE docs (id int, title text, body text, flags bool[]); INSERT INTO docs VALUES (1, 'shoes', 'shoes shoes', NULL), (2, 'shoes', 'boots', NULL), (3, 'boots', 'shoes', NULL), (4, NULL, 'shoes', NULL);
             CREATE INDEX docs_tb ON docs USING bitbm25 (title, body)",
        )
        .unwrap();
    }

    fn dm(t: &str) -> String {
        format!("SELECT id, bitbm25.score(ctid) FROM docs WHERE bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'shoes'], {t})")
    }

    /// Review C3: two nested dis-maxes whose tie-breakers are both parameters score as their
    /// constants do (each leaf carries both factors).
    #[pg_test]
    fn nested_dismax_parameter_tie_breakers() {
        dismax_table();
        let inner = |t1: &str, t2: &str| format!("SELECT id, bitbm25.score(ctid) FROM docs WHERE bitbm25.disjunction_max(ARRAY[bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'shoes'], {t1}), body ==> 'boots'], {t2})");
        let want = id_scores(&inner("0.3", "0.5"));
        Spi::run(&format!("SET plan_cache_mode = force_generic_plan; PREPARE nd(real, real) AS {}", inner("$1", "$2"))).unwrap();
        let bits = |v: Vec<(i32, f32)>| v.into_iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>();
        assert_eq!(bits(id_scores("EXECUTE nd(0.3, 0.5)")), bits(want.clone()));
        // one constant, one parameter, either way round
        Spi::run(&format!("PREPARE nd1(real) AS {}; PREPARE nd2(real) AS {}", inner("0.3", "$1"), inner("$1", "0.5"))).unwrap();
        assert_eq!(bits(id_scores("EXECUTE nd1(0.5)")), bits(want.clone()));
        assert_eq!(bits(id_scores("EXECUTE nd2(0.3)")), bits(want));
    }

    #[pg_test]
    fn dismax_scores() {
        dismax_table();
        let one = |c: &str| id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM docs WHERE {c} ==> 'shoes'")).into_iter().collect::<std::collections::HashMap<i32, f32>>();
        let (t, b) = (one("title"), one("body"));
        let got = id_scores(&dm("0"));
        assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2, 3, 4]);
        for (id, s) in &got {
            let want = t.get(id).copied().unwrap_or(f32::MIN).max(b.get(id).copied().unwrap_or(f32::MIN));
            assert_eq!(s.to_bits(), want.to_bits(), "row {id}");
        }
        let or = id_scores("SELECT id, bitbm25.score(ctid) FROM docs WHERE title ==> 'shoes' OR body ==> 'shoes'");
        assert_eq!(id_scores(&dm("1")).iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), or.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        for (id, s) in id_scores(&dm("0.1")) {
            let (x, y) = (t.get(&id).copied().unwrap_or(0.0) as f64, b.get(&id).copied().unwrap_or(0.0) as f64);
            let want = 0.9 * x.max(y) + 0.1 * (x + y);
            assert!((s as f64 - want).abs() <= 1e-6 * want, "row {id}: {s} vs {want}");
        }
    }

    #[pg_test]
    fn dismax_negated_and_residual() {
        dismax_table();
        assert_eq!(ids("SELECT id FROM docs WHERE NOT bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'shoes'])"), ids("SELECT id FROM docs WHERE NOT (title ==> 'shoes' OR body ==> 'shoes')"));
        let q = "SELECT id FROM docs WHERE title ==> 'shoes' AND bitbm25.disjunction_max(flags)";
        let e = explain(q);
        assert!(e.contains("Custom Scan (bitbm25)") && e.contains("Not Pushed Down"), "{e}");
        assert_eq!(ids(q), Vec::<i32>::new());
    }

    #[pg_test]
    fn dismax_tie_breaker_checked() {
        dismax_table();
        for t in ["1.5", "-0.1", "NULL"] {
            let f = fields(&format!("EXPLAIN {}", dm(t)));
            assert_eq!(f[0], "22023", "{t}: {f:?}");
            assert!(f[3].ends_with("See bitbm25 error dismax-tie-breaker-out-of-range."), "{t}: {f:?}");
        }
        explain(&dm("0"));
        explain(&dm("1"));
        let want = id_scores(&dm("0.1"));
        for mode in ["force_generic_plan", "force_custom_plan"] {
            Spi::run(&format!("SET plan_cache_mode = {mode}; PREPARE dmp(real) AS {}", dm("$1"))).unwrap();
            for _ in 0..6 {
                let got = id_scores("EXECUTE dmp(0.1)");
                assert_eq!(got.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), want.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), "{mode}");
            }
            let f = fields("EXECUTE dmp(2)");
            assert_eq!(f[0], "22023", "{mode}: {f:?}");
            Spi::run("DEALLOCATE dmp").unwrap();
        }
        Spi::run("RESET plan_cache_mode").unwrap();
        let f = fields(&format!("EXPLAIN {}", dm("id::real")));
        assert_eq!(f[0], "22023", "{f:?}");
    }

    #[pg_test]
    fn dismax_count_with_inexact_filter() {
        Spi::run("CREATE TABLE dn (id int, body text, price numeric(10,2)); INSERT INTO dn SELECT g, CASE WHEN g % 2 = 0 THEN 'x' ELSE 'y' END, g / 100.0 FROM generate_series(1, 300) g; CREATE INDEX dn_idx ON dn USING bitbm25 (body, price)").unwrap();
        let q = "SELECT count(*) FROM dn WHERE bitbm25.disjunction_max(ARRAY[body ==> 'x', price > 1.234])";
        let want = count("SELECT count(*) FROM (SELECT * FROM dn OFFSET 0) d WHERE body = 'x' OR price > 1.234");
        assert_eq!(count(q), want);
        assert!(!explain(q).contains("bitbm25 count"), "{}", explain(q));
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE dnp(numeric) AS SELECT count(*) FROM dn WHERE bitbm25.disjunction_max(ARRAY[body ==> 'x', price > $1])").unwrap();
        assert_eq!(count("EXECUTE dnp(1.234)"), want);
    }

    #[pg_test]
    fn dismax_over_residual_on_text_only() {
        Spi::run("CREATE TABLE dt (id int, title text, price int); INSERT INTO dt VALUES (1, NULL, 5), (2, 'y', 1); CREATE INDEX dt_idx ON dt USING bitbm25 (title)").unwrap();
        let q = "SELECT id FROM dt WHERE bitbm25.disjunction_max(ARRAY[title ==> 'x', price > 3])";
        assert_eq!(ids(q), [1]);
        assert!(explain(q).contains("Mode: matcher"), "{}", explain(q));
    }

    #[pg_test]
    fn dismax_leaf_values() {
        dismax_table();
        assert_eq!(ids("SELECT id FROM docs WHERE bitbm25.disjunction_max(ARRAY[title ==> 'shoes', body ==> 'x'], 0.5) IS NULL"), [4]);
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.disjunction_max(ARRAY[false, NULL])").unwrap(), None);
        assert_eq!(Spi::get_one::<bool>("SELECT bitbm25.disjunction_max(ARRAY[false, true, NULL])").unwrap(), Some(true));
    }

    /// Security review of the tie-breaker rewrite: nesting and size are bounded before any copy
    /// is made (query-too-many-leaves), never a wrapped leaf number or a blow-up.
    #[pg_test]
    fn dismax_rewrite_is_bounded() {
        dismax_table();
        let dm = |a: &str, b: &str| format!("bitbm25.disjunction_max(ARRAY[{a}, {b}], 0.5)");
        let deep = dm(&dm(&dm("title ==> 'a'", "body ==> 'b'"), "body ==> 'c'"), "title ==> 'd'");
        let f = fields(&format!("EXPLAIN SELECT id FROM docs WHERE {deep}"));
        assert_eq!(f[0], "54000", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error query-too-many-leaves."), "{f:?}");
        let wide = (0..2_100).map(|i| format!("body ==> 'w{i}'")).collect::<Vec<_>>().join(", ");
        let f = fields(&format!("EXPLAIN SELECT id FROM docs WHERE bitbm25.disjunction_max(ARRAY[{wide}], 0.5)"));
        assert_eq!(f[0], "54000", "{f:?}");
        assert!(f[3].ends_with("See bitbm25 error query-too-many-leaves."), "{f:?}");
        // two deep is allowed, and scores as the formula over the one-leaf scores
        let q = format!("SELECT id, bitbm25.score(ctid) FROM docs WHERE {}", dm(&dm("title ==> 'shoes'", "body ==> 'shoes'"), "body ==> 'boots'"));
        let one = |sql: &str| id_scores(sql).into_iter().map(|(i, s)| (i, s as f64)).collect::<std::collections::HashMap<i32, f64>>();
        let (t, b, c) = (one("SELECT id, bitbm25.score(ctid) FROM docs WHERE title ==> 'shoes'"), one("SELECT id, bitbm25.score(ctid) FROM docs WHERE body ==> 'shoes'"), one("SELECT id, bitbm25.score(ctid) FROM docs WHERE body ==> 'boots'"));
        let got = id_scores(&q);
        assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2, 3, 4]);
        for (id, s) in got {
            let inner: Vec<f64> = [t.get(&id), b.get(&id)].into_iter().flatten().copied().collect();
            let mut outer: Vec<f64> = Vec::new();
            if !inner.is_empty() {
                outer.push(0.5 * inner.iter().copied().fold(f64::MIN, f64::max) + 0.5 * inner.iter().sum::<f64>());
            }
            outer.extend(c.get(&id).copied());
            let want = 0.5 * outer.iter().copied().fold(f64::MIN, f64::max) + 0.5 * outer.iter().sum::<f64>();
            assert!((s as f64 - want).abs() <= 1e-5 * want.abs().max(1.0), "row {id}: {s} vs {want}");
        }
    }

    // ---- Task 15: parameterized paths and LATERAL ----

    /// (author, post, score) of a constant query per author, from its own scan.
    fn per_author_scores(limit: Option<usize>) -> Vec<(i32, i32, u32)> {
        let rows: Vec<(i32, Option<String>)> = Spi::connect(|c| c.select("SELECT id, topics FROM authors ORDER BY id", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap())).collect());
        let mut out = Vec::new();
        for (a, t) in rows {
            let Some(t) = t else { continue };
            let lim = limit.map_or(String::new(), |k| format!(" ORDER BY 2 DESC, 1 LIMIT {k}"));
            for (p, sc) in id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM posts WHERE body ==> {}{lim}", pgrx::spi::quote_literal(&t))) {
                out.push((a, p, sc.to_bits()));
            }
        }
        out.sort_unstable();
        out
    }

    fn triples(sql: &str) -> Vec<(i32, i32, u32)> {
        let mut v: Vec<(i32, i32, u32)> = Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<f32>(3).unwrap().unwrap().to_bits())).collect());
        v.sort_unstable();
        v
    }

    #[pg_test]
    fn lateral_top3_per_outer_row() {
        join_tables();
        let opens = || crate::scan::exec::VIEW_OPENS.load(std::sync::atomic::Ordering::Relaxed);
        let before = opens();
        let got = triples("SELECT a.id, s.id, s.score FROM authors a CROSS JOIN LATERAL (SELECT p.id, bitbm25.score(p.ctid) AS score FROM posts p WHERE p.body ==> a.topics ORDER BY 2 DESC, 1 LIMIT 3) s");
        assert_eq!(opens() - before, 1, "one view over the 50 rescans");
        assert_eq!(got, per_author_scores(Some(3)));
    }

    #[pg_test]
    fn two_and_three_relation_joins_score() {
        join_tables();
        Spi::run("SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        let expected = per_author_scores(None);
        for q in [
            "SELECT a.id, p.id, bitbm25.score(p.ctid) FROM authors a, posts p WHERE p.body ==> a.topics",
            "SELECT a.id, p.id, bitbm25.score(p.ctid) FROM posts p, authors a WHERE p.body ==> a.topics",
        ] {
            assert_eq!(triples(q), expected, "{q}");
        }
        // a third relation on a plain clause: each (author, post) once, its score unchanged
        let q = "SELECT a.id, p.id, bitbm25.score(p.ctid) FROM authors a, posts p, tags t WHERE p.body ==> a.topics AND t.id = p.author";
        assert_eq!(triples(q), expected.iter().copied().filter(|t| (1..=30).contains(&(t.1 % 60))).collect::<Vec<_>>());
        // a LATERAL placeholder over these tables (the subquery's output holds the outer column)
        let q = "SELECT a.id, l.id, l.aid FROM authors a LEFT JOIN LATERAL (SELECT p.id, a.id AS aid FROM posts p WHERE p.body ==> 'w1') l ON true";
        let n = Spi::get_one::<i64>(&format!("SELECT count(*) FROM ({q}) z(a, p, aid) WHERE aid = a")).unwrap().unwrap();
        let w1 = Spi::get_one::<i64>("SELECT count(*) FROM posts WHERE body ==> 'w1'").unwrap().unwrap();
        assert_eq!(n, 50 * w1);
    }

    /// Review I1: a table with its own ==> and a join-bound one: the score is the parameterized
    /// scan's (both leaves, one index); under a plan that leaves the join leaf to the join, or with
    /// the join leaf on another index, a score is score-unbound, never one that drops a leaf.
    #[pg_test]
    fn score_with_local_and_join_leaves() {
        join_tables();
        Spi::run("CREATE TABLE pj AS SELECT * FROM posts; CREATE INDEX pj_tb ON pj USING bitbm25 (title, body); ANALYZE pj").unwrap();
        let q = |t: &str| format!("SELECT p.id, a.id, bitbm25.score(p.ctid) FROM {t} p JOIN authors a ON p.author = a.id AND p.body ==> a.topics WHERE p.title ==> 'w1'");
        let unbound = |sql: &str| {
            let f = fields(sql);
            assert_eq!(f[0], "0A000", "{f:?}");
            assert!(f[3].ends_with("See bitbm25 error score-unbound."), "{f:?}");
        };
        Spi::run("SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        let got: Vec<(i32, i32, f32)> = Spi::connect(|c| c.select(&q("pj"), None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<f32>(3).unwrap().unwrap())).collect());
        assert!(!got.is_empty());
        for (p, a, s) in got {
            let topics = Spi::get_one::<String>(&format!("SELECT topics FROM authors WHERE id = {a}")).unwrap().unwrap();
            let want = Spi::get_one::<f32>(&format!("SELECT bitbm25.score(ctid) FROM pj WHERE title ==> 'w1' AND body ==> {} AND id = {p}", pgrx::spi::quote_literal(&topics))).unwrap().unwrap();
            assert_eq!(s.to_bits(), want.to_bits(), "post {p} author {a}");
        }
        // posts: the local leaf on posts_title, the join leaf on posts_body
        unbound(&q("posts"));
        assert_eq!(count(&format!("SELECT count(*) FROM ({}) z", q("posts").replace(", bitbm25.score(p.ctid)", ""))), count(&format!("SELECT count(*) FROM ({}) z", q("pj").replace(", bitbm25.score(p.ctid)", ""))));
        Spi::run("RESET enable_hashjoin; RESET enable_mergejoin; SET enable_nestloop = off").unwrap();
        unbound(&q("pj"));
    }

    #[pg_test]
    fn join_clause_parameterized_scores() {
        join_tables();
        let q = "SELECT a.id, p.id, bitbm25.score(p.ctid) FROM authors a JOIN posts p ON p.body ==> a.topics";
        Spi::run("SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        let e = explain(q);
        assert!(e.contains("Nested Loop") && e.contains("Custom Scan (bitbm25)") && e.contains("Predicate: Leaf 0"), "{e}");
        assert_eq!(triples(q), per_author_scores(None));
        let lq = "SELECT a.id, p.id, bitbm25.score(p.ctid) FROM authors a LEFT JOIN posts p ON p.body ==> a.topics";
        let e = explain(lq);
        assert!(e.contains("Nested Loop Left Join") && e.contains("Custom Scan (bitbm25)") && e.contains("Predicate: Leaf 0"), "{e}");
        let rows: Vec<(i32, Option<i32>, Option<f32>)> = Spi::connect(|c| c.select(lq, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap(), r.get::<f32>(3).unwrap())).collect());
        let mut matched: Vec<(i32, i32, u32)> = rows.iter().filter_map(|&(a, p, sc)| Some((a, p?, sc.unwrap().to_bits()))).collect();
        matched.sort_unstable();
        let expected = per_author_scores(None);
        assert_eq!(matched, expected);
        // the null-extended rows: the authors no post matches (and the one with no topics), score NULL
        let mut unmatched: Vec<i32> = rows.iter().filter(|r| r.1.is_none()).map(|r| { assert!(r.2.is_none()); r.0 }).collect();
        unmatched.sort_unstable();
        let hit: std::collections::BTreeSet<i32> = expected.iter().map(|t| t.0).collect();
        assert_eq!(unmatched, (1..=50).filter(|a| !hit.contains(a)).collect::<Vec<_>>());
    }

    #[pg_test]
    fn left_joins() {
        join_tables();
        assert_eq!(digest("SELECT p.id, a.id FROM posts p LEFT JOIN authors a ON p.body ==> a.topics"), digest("SELECT p.id, a.id FROM posts p LEFT JOIN authors a ON pg_temp.body_m(a.id, p.id)"));
        let f = fields("SELECT p.id, a.id, bitbm25.score(p.ctid) FROM posts p LEFT JOIN authors a ON p.body ==> a.topics");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[3].contains("LATERAL") && f[3].ends_with("See bitbm25 error score-unbound."), "{f:?}");
    }

    #[pg_test]
    fn score_per_side_of_a_join() {
        join_tables();
        Spi::run("CREATE INDEX authors_topics ON authors USING bitbm25 (topics); SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        let q = "SELECT p.id, a.id, bitbm25.score(p.ctid) + bitbm25.score(a.ctid) FROM posts p JOIN authors a ON p.author = a.id WHERE p.body ==> 'w1' AND a.topics ==> 'w1'";
        let ps: std::collections::HashMap<i32, f32> = id_scores("SELECT id, bitbm25.score(ctid) FROM posts WHERE body ==> 'w1'").into_iter().collect();
        let as_: std::collections::HashMap<i32, f32> = id_scores("SELECT id, bitbm25.score(ctid) FROM authors WHERE topics ==> 'w1'").into_iter().collect();
        let got = triples(q);
        assert!(!got.is_empty());
        for (p, a, s) in got {
            assert_eq!(s, (ps[&p] + as_[&a]).to_bits(), "post {p} author {a}");
        }
    }

    /// The deparse context is the query's whole range table: a parameterized scan's residual that
    /// references the outer relation prints its columns by name, the outer one at varno 1 or 2.
    #[pg_test]
    fn residual_with_outer_columns_deparses() {
        join_tables();
        Spi::run("SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
        for q in [
            "SELECT a.id, p.id FROM authors a JOIN posts p ON p.body ==> a.topics AND p.id + a.id > 3",
            "SELECT a.id, p.id FROM posts p JOIN authors a ON p.body ==> a.topics AND p.id + a.id > 3",
        ] {
            let e = verbose(q);
            assert!(!e.contains("bogus"), "{e}");
            // the join clause rides the parameterized inner scan as its residual
            assert!(e.contains("Custom Scan (bitbm25)") && e.contains("Not Pushed Down"), "{e}");
            assert!(e.contains("(p.id + a.id) > 3"), "the outer column by its name: {e}");
            assert_eq!(digest(q), digest(&q.replace("p.body ==> a.topics", "pg_temp.body_m(a.id, p.id)")), "{q}");
        }
    }

    // ---- Tasks 16-17: leaves on several indexes (the matcher over a cover of indexes)

    fn multi_tables() {
        Spi::run(
            "CREATE TABLE m (id int, title text, body text, note text);
             INSERT INTO m SELECT g,
               CASE WHEN g % 19 = 0 THEN NULL WHEN g % 23 = 0 THEN '' ELSE 'w' || g % 7 || ' w' || (g * 3) % 11 END,
               CASE WHEN g % 17 = 0 THEN NULL ELSE 'w' || g % 5 || ' w' || (g * 7) % 13 || ' w' || g % 3 END,
               CASE WHEN g % 29 = 0 THEN NULL ELSE 'w' || g % 4 END
             FROM generate_series(1, 2000) g;
             CREATE TABLE m1 AS SELECT * FROM m;
             CREATE INDEX m_t ON m USING bitbm25 (title);
             CREATE INDEX m_b ON m USING bitbm25 (body);
             CREATE INDEX m_n ON m USING bitbm25 (note);
             CREATE INDEX m1_all ON m1 USING bitbm25 (title, body, note);
             ANALYZE m, m1;",
        )
        .unwrap();
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    /// A `==>` atom on one of m's three text columns.
    fn match_atom(r: &mut Rng) -> String {
        let col = ["title", "body", "note"][r.below(3) as usize];
        let k = r.below(13);
        match r.below(7) {
            0 => format!("{col} ==> 'w{k} w{}'", r.below(13)),
            1 => format!("{col} ==> 'w{k}^2'"),
            2 => format!("{col} ==> 'w{k}^-1'"),
            3 => format!("{col} ==> 'w{k}^=1.5'"),
            4 => format!("{col} ==> ANY (ARRAY['w{k}', NULL])"),
            5 => format!("{col} ==> ANY (ARRAY['w{k}', 'w{}'])", r.below(13)),
            _ => format!("{col} ==> 'w{k}'"),
        }
    }

    fn random_where(r: &mut Rng, depth: u32) -> String {
        let leaf = depth == 0 || r.below(3) == 0;
        if leaf {
            return match r.below(9) {
                0 => format!("id % 7 = {}", r.below(7)),
                1 => format!("bitbm25.disjunction_max(ARRAY[{}, {}], {})", match_atom(r), match_atom(r), ["0", "0.3", "1"][r.below(3) as usize]),
                _ => match_atom(r),
            };
        }
        match r.below(5) {
            0 => format!("NOT ({})", random_where(r, depth - 1)),
            1 | 2 => format!("({} AND {})", random_where(r, depth - 1), random_where(r, depth - 1)),
            _ => format!("({} OR {})", random_where(r, depth - 1), random_where(r, depth - 1)),
        }
    }

    /// c(id, title, body, note): 100 rows, single-column bitbm25 indexes on title and body and one
    /// over (title, body).
    fn c_table() {
        Spi::run(
            "CREATE TABLE c (id int, title text, body text, note text);
             INSERT INTO c SELECT g, 'x' || g % 3, 'y' || g % 5, 'z' || g % 7 FROM generate_series(1, 100) g;
             CREATE INDEX ix_t ON c USING bitbm25 (title); CREATE INDEX ix_b ON c USING bitbm25 (body);
             CREATE INDEX ix_tb ON c USING bitbm25 (title, body); ANALYZE c",
        )
        .unwrap();
    }

    fn last_paths() -> Vec<String> {
        crate::scan::plan::LAST_PATHS.with(|p| p.borrow().clone())
    }

    /// Task 16: one index covering every leaf wins; else the cover is greedy (the index holding the
    /// most leaves first), each source named with its leaves.
    #[pg_test]
    fn cover_is_greedy() {
        c_table();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1'");
        assert!(e.contains("Custom Scan (bitbm25)") && e.contains("Index: ix_tb") && !e.contains("Source:"), "{e}");
        Spi::run("DROP INDEX ix_tb").unwrap();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1'");
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("Combine: union"), "{e}");
        assert!(e.contains("Source: ix_t (leaves 0)\n") && e.contains("Source: ix_b (leaves 1)"), "{e}");
        Spi::run("CREATE INDEX ix_bn ON c USING bitbm25 (body, note)").unwrap();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1' OR note ==> 'z1'");
        let (a, b) = (e.find("Source: ix_bn (leaves 1, 2)"), e.find("Source: ix_t (leaves 0)"));
        assert!(a.is_some() && b.is_some() && a < b, "{e}");
        assert_eq!(count("SELECT count(*) FROM c WHERE title ==> 'x1' OR body ==> 'y1' OR note ==> 'z1'"), count("SELECT count(*) FROM c WHERE title = 'x1' OR body = 'y1' OR note = 'z1'"));
    }

    /// Task 16: AND of leaves on two indexes intersects; OR with a column no index covers is the
    /// matcher (neither form: the column's restriction is a residual under OR).
    #[pg_test]
    fn forms_chosen() {
        c_table();
        Spi::run("DROP INDEX ix_tb").unwrap();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1'");
        assert!(e.contains("Combine: intersect"), "{e}");
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR note = 'z1'");
        assert!(e.contains("Mode: matcher"), "{e}");
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1' OR id % 5 = 0");
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("Mode: matcher") && !e.contains("Combine:"), "{e}");
    }

    /// Task 16: a text-only index can't drive a conjunct an empty array would make TRUE on rows it
    /// lacks; it is probed.
    #[pg_test]
    fn text_only_source_not_driving() {
        c_table();
        Spi::run(
            "DROP INDEX ix_tb; SET plan_cache_mode = force_generic_plan; SET bitbm25.debug_multi_index = 'intersect';
             PREPARE q(text[]) AS SELECT id FROM c WHERE title ==> 'x1' AND (NOT (body ==> ANY ($1)) OR body ==> 'y1')",
        )
        .unwrap();
        let e = explain("EXECUTE q('{}')");
        assert!(e.contains("Driving: ix_t\n") && e.contains("Probed: ix_b"), "{e}");
        assert_eq!(ids("EXECUTE q('{}')"), ids("SELECT id FROM c WHERE title = 'x1' ORDER BY id"));
        assert_eq!(ids("EXECUTE q('{y2}')"), ids("SELECT id FROM c WHERE title = 'x1' AND body <> 'y2' ORDER BY id"));
    }

    /// Task 16: implied leaves are the plan's: a probed source's leaf stays in the quals as
    /// `bitbm25.leaf`; with both sources driving, neither leaf is a qual.
    #[pg_test]
    fn implied_per_plan() {
        c_table();
        Spi::run("DROP INDEX ix_tb; SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = Some(vec!["ix_t".into()]));
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1'");
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = None);
        assert!(e.contains("Driving: ix_t\n") && e.contains("Probed: ix_b") && e.contains("bitbm25.leaf("), "{e}");
        assert!(e.contains("Filter: bitbm25.leaf(") && e.contains(", 1)") && !e.contains(", 0)"), "leaf 1 (body) is the qual: {e}");
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = Some(vec!["ix_t".into(), "ix_b".into()]));
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1'");
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = None);
        assert!(e.contains("Driving: ix_t, ix_b") && !e.contains("Filter:"), "{e}");
        // unforced, the planner lists both driving sets
        let _ = explain("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1'");
        assert!(last_paths().iter().any(|p| p.ends_with("intersect [0, 1]")), "{:?}", last_paths());
        assert_eq!(ids("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1' ORDER BY id"), ids("SELECT id FROM c WHERE title = 'x1' AND body = 'y1' ORDER BY id"));
    }

    /// Task 16: `bitbm25.debug_multi_index` forces a form where it applies; else auto.
    #[pg_test]
    fn debug_multi_index_forces() {
        c_table();
        Spi::run("DROP INDEX ix_tb; SET client_min_messages = warning; SET bitbm25.debug_multi_index = 'union'").unwrap();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1'");
        assert!(e.contains("Combine: union"), "{e}");
        assert_eq!(ids("SELECT id FROM c WHERE title ==> 'x1' AND body ==> 'y1' ORDER BY id"), ids("SELECT id FROM c WHERE title = 'x1' AND body = 'y1' ORDER BY id"));
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1'");
        assert!(e.contains("Combine: union"), "intersect doesn't apply to an OR: {e}");
        Spi::run("SET bitbm25.debug_multi_index = 'matcher'").unwrap();
        let e = explain("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1'");
        assert!(e.contains("Mode: matcher"), "{e}");
        assert_eq!(ids("SELECT id FROM c WHERE title ==> 'x1' OR body ==> 'y1' ORDER BY id"), ids("SELECT id FROM c WHERE title = 'x1' OR body = 'y1' ORDER BY id"));
    }

    /// f(id, body, price): a text index on body and a filter-only one on price.
    fn f_table() {
        Spi::run(
            "SELECT bitbm25.test_allow_any_shape(true);
             CREATE TABLE f (id int, body text, price int);
             INSERT INTO f SELECT g, 'x' || g % 4 || ' w' || g % 3, CASE WHEN g % 11 = 0 THEN NULL ELSE g % 9 END FROM generate_series(1, 1000) g;
             CREATE INDEX ix_body ON f USING bitbm25 (body); CREATE INDEX ix_price ON f USING bitbm25 (price);
             SELECT bitbm25.test_allow_any_shape(false); ANALYZE f",
        )
        .unwrap();
    }

    /// Task 16: another bitbm25 index covering a filter the leaf index doesn't is a filter source,
    /// offered beside the single-index plan.
    #[pg_test]
    fn filter_source_beside_single_index() {
        f_table();
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        let e = explain("SELECT id FROM f WHERE body ==> 'x1' AND price > 3");
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("Source: ix_price (filters)") && e.contains("Source: ix_body (leaves 0)"), "{e}");
        Spi::run("RESET bitbm25.debug_multi_index").unwrap();
        let _ = explain("SELECT id FROM f WHERE body ==> 'x1' AND price > 3");
        let p = last_paths();
        assert!(p.iter().any(|x| x.starts_with("bitbm25 Row")) && p.iter().any(|x| x.starts_with("bitbm25 multi Multi intersect")), "{p:?}");
    }

    /// Task 16: a tree with leaves on one index and no filter source plans as before: only 0b's
    /// paths, the same EXPLAIN.
    #[pg_test]
    fn single_index_plans_unchanged() {
        Spi::run("CREATE TABLE s (id int, body text, note text); CREATE INDEX s_b ON s USING bitbm25 (body)").unwrap();
        let mut bad = Vec::new();
        for (q, want) in [
            ("SELECT id FROM s WHERE body ==> 'x'", "Custom Scan (bitbm25) on s\n  Index: s_b\n  Predicate: Leaf 0"),
            ("SELECT id FROM s WHERE body ==> 'x' AND note = 'y'", "Custom Scan (bitbm25) on s\n  Filter: (note = 'y'::text)\n  Index: s_b\n  Predicate: Leaf 0 AND residual (note = 'y'::text)\n  Not Pushed Down: (note = 'y'::text) (column not covered by the index)"),
            ("SELECT id FROM s WHERE body ==> 'x' ORDER BY bitbm25.score(ctid) DESC LIMIT 10", "Limit\n  ->  Result\n        ->  Custom Scan (bitbm25) on s\n              Index: s_b\n              Predicate: Leaf 0\n              Sort Keys: score DESC\n              Limit Hint: 10"),
        ] {
            let e = explain(q);
            if e != want {
                bad.push(format!("{q}\n got: {e:?}\nwant: {want:?}"));
            }
            assert!(last_paths().iter().all(|p| p.starts_with("bitbm25 ") && !p.starts_with("bitbm25 multi")), "{q}: {:?}", last_paths());
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
        let e = explain("SELECT count(*) FROM s WHERE body ==> 'x'");
        assert!(e.contains("bitbm25 count") || e.contains("Custom Scan (bitbm25)"), "{e}");
        assert!(last_paths().iter().all(|p| !p.starts_with("bitbm25 multi")), "{:?}", last_paths());
    }

    /// Task 16: 0b's `leaves-on-several-indexes` case plans and answers.
    #[pg_test]
    fn leaves_on_several_indexes_retired() {
        multi_tables();
        let e = explain("SELECT id FROM m WHERE title ==> 'w1' AND body ==> 'w2'");
        assert!(e.contains("Custom Scan (bitbm25 multi)"), "{e}");
        assert_eq!(ids("SELECT id FROM m WHERE title ==> 'w1' AND body ==> 'w2' ORDER BY id"), ids("SELECT id FROM m1 WHERE title ==> 'w1' AND body ==> 'w2' ORDER BY id"));
    }

    /// Task 16: a count over several indexes is Postgres's Aggregate over the multi scan, never a
    /// count path.
    #[pg_test]
    fn multi_paths_not_count_paths() {
        c_table();
        Spi::run("DROP INDEX ix_tb").unwrap();
        let e = explain("SELECT count(*) FROM c WHERE title ==> 'x1' OR body ==> 'y1'");
        assert!(e.contains("Aggregate") && e.contains("Custom Scan (bitbm25 multi)") && !e.contains("bitbm25 count"), "{e}");
        assert_eq!(count("SELECT count(*) FROM c WHERE title ==> 'x1' OR body ==> 'y1'"), count("SELECT count(*) FROM c WHERE title = 'x1' OR body = 'y1'"));
    }

    /// Rows and scores of `w` on m under each form (forced where it applies) against m1's
    /// single-index plan: the same rows, each score bit for bit when `exact`, else within an ulp.
    /// Task 19: where `ORDER BY score DESC LIMIT 10` plans no Sort (top-k), its rows equal the
    /// collected form's, bit for bit, ties in id order. Returns the top-k plans checked.
    fn every_form_as_one_index(w: &str, exact: bool) -> usize {
        let want = id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM m1 WHERE {w}"));
        let mut top_k = 0;
        for form in ["auto", "intersect", "union", "matcher"] {
            Spi::run(&format!("SET bitbm25.debug_multi_index = '{form}'")).unwrap();
            let got = id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w}"));
            assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), want.iter().map(|x| x.0).collect::<Vec<_>>(), "{form}: {w}");
            for (a, b) in got.iter().zip(&want) {
                let d = a.1.to_bits().abs_diff(b.1.to_bits());
                assert!(d == 0 || (!exact && d <= 1), "{form}: {w}: row {} scores {} and {}", a.0, a.1, b.1);
            }
            let q = format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w} ORDER BY 2 DESC LIMIT 10");
            if !sorted_above(&explain(&q)) {
                assert_eq!(ordered(&q), ordered(&format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w} ORDER BY bitbm25.score(ctid) + 0::real DESC, id LIMIT 10")), "{form} top-k: {w}");
                top_k += 1;
            }
        }
        Spi::run("RESET bitbm25.debug_multi_index").unwrap();
        top_k
    }

    /// Tasks 16-17: every form, on the fixed shapes and 200 random trees (seed 31), equals the
    /// single-index plan over one index (the round's oracle).
    #[pg_test]
    fn several_indexes_equal_one_index() {
        multi_tables();
        Spi::run("SET client_min_messages = warning; SET enable_sort = off").unwrap();
        let mut top_k = 0;
        for (w, exact) in [
            ("title ==> 'w1' AND body ==> 'w2'", true),
            ("title ==> 'w1' OR body ==> 'w2' OR note ==> 'w3'", true),
            ("title ==> 'w1^-1' OR body ==> 'w1'", true),
            ("(title ==> 'w1' OR body ==> 'w2') AND NOT note ==> 'w1'", true),
            ("(title ==> 'w1' OR body ==> 'w2') AND (title ==> 'w1') IS UNKNOWN", true),
            ("(title ==> 'w1' OR body ==> 'w2') AND (title ==> 'w1') IS FALSE", true),
            ("(title ==> ANY (ARRAY['w1', NULL]) OR body ==> 'w2') AND (title ==> ANY (ARRAY['w1', NULL])) IS UNKNOWN", true),
            ("bitbm25.disjunction_max(ARRAY[title ==> 'w1', body ==> 'w1'], 0)", true),
            ("bitbm25.disjunction_max(ARRAY[title ==> 'w1', body ==> 'w1'], 0.1)", true),
            ("bitbm25.disjunction_max(ARRAY[title ==> 'w1', body ==> 'w1'], 1)", true),
            ("title ==> 'w1' OR id % 5 = 0", true),
            ("title ==> 'w1' AND (NOT (body ==> ANY ('{}'::text[])) OR body ==> 'w2')", true),
            ("title ==> 'w1' AND body ==> ANY (ARRAY['w2', NULL]) IS NOT FALSE", true),
        ] {
            top_k += every_form_as_one_index(w, exact);
        }
        let mut r = Rng(31);
        let mut n = 0;
        while n < 200 {
            let w = random_where(&mut r, 3);
            if w.contains("==>") {
                top_k += every_form_as_one_index(&w, false);
                n += 1;
            }
        }
        assert!(top_k >= 100, "top-k plans checked: {top_k}");
    }

    /// Task 17: a union's row that a source didn't return has that source's leaves FALSE or
    /// UNKNOWN by its own field.
    #[pg_test]
    fn union_not_true_values() {
        multi_tables();
        let unknown = "SELECT id FROM m WHERE (title ==> 'w1' OR body ==> 'w2') AND (title ==> 'w1') IS UNKNOWN ORDER BY id";
        assert!(explain(unknown).contains("Combine: union"), "{}", explain(unknown));
        assert_eq!(ids(unknown), ids("SELECT id FROM m WHERE title IS NULL AND body ~ '(^| )w2( |$)' ORDER BY id"));
        let falses = "SELECT id FROM m WHERE (title ==> 'w1' OR body ==> 'w2') AND (title ==> 'w1') IS FALSE ORDER BY id";
        assert_eq!(ids(falses), ids("SELECT id FROM m WHERE title IS NOT NULL AND title !~ '(^| )w1( |$)' AND body ~ '(^| )w2( |$)' ORDER BY id"));
        let nulls = "SELECT id FROM m WHERE (title ==> ANY (ARRAY['w1', NULL]) OR body ==> 'w2') AND (title ==> ANY (ARRAY['w1', NULL])) IS UNKNOWN ORDER BY id";
        assert_eq!(ids(nulls), ids("SELECT id FROM m WHERE (title IS NULL OR title !~ '(^| )w1( |$)') AND body ~ '(^| )w2( |$)' ORDER BY id"));
    }

    /// Task 17: a probed source's leaf is decided per candidate, in the quals.
    #[pg_test]
    fn intersect_probe_filters() {
        multi_tables();
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = Some(vec!["m_t".into()]));
        let q = "SELECT id, bitbm25.score(ctid) FROM m WHERE title ==> 'w1' AND body ==> 'w2'";
        let e = explain(q);
        let got = id_scores(q);
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = None);
        assert!(e.contains("Probed: m_b") && e.contains("bitbm25.leaf("), "{e}");
        let want = id_scores("SELECT id, bitbm25.score(ctid) FROM m1 WHERE title ==> 'w1' AND body ==> 'w2'");
        assert!(!want.is_empty());
        assert_eq!(got.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), want.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        // a row matching only w1 is rejected by the probed leaf
        let only = count("SELECT count(*) FROM m WHERE title ~ '(^| )w1( |$)' AND (body IS NULL OR body !~ '(^| )w2( |$)')");
        assert!(only > 0);
    }

    /// Task 17: a filter source's rows and the single-index plan's scores, bit for bit.
    #[pg_test]
    fn filter_source_rows() {
        f_table();
        let q = "SELECT id, bitbm25.score(ctid) FROM f WHERE body ==> 'x1' AND price > 3";
        let want = id_scores(q);
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        assert!(explain(q).contains("Source: ix_price (filters)"), "{}", explain(q));
        let got = id_scores(q);
        assert!(!got.is_empty());
        assert_eq!(got.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>(), want.iter().map(|x| (x.0, x.1.to_bits())).collect::<Vec<_>>());
        assert_eq!(got.len() as i64, count("SELECT count(*) FROM f WHERE body ~ '^x1 ' AND price > 3"));
    }

    #[pg_test]
    fn several_indexes_count_and_disabled() {
        multi_tables();
        let q = |t: &str| format!("SELECT count(*) FROM {t} WHERE title ==> 'w1' OR body ==> 'w2'");
        assert_eq!(count(&q("m")), count(&q("m1")));
        let e = explain(&q("m"));
        assert!(e.contains("Aggregate") && e.contains("Source: m_t") && !e.contains("bitbm25 count"), "{e}");
        Spi::run("SET bitbm25.enable_matcher_scan = off").unwrap();
        // the streamed forms need no matcher
        assert_eq!(count(&q("m")), count(&q("m1")));
        let f = fields("SELECT id FROM m WHERE title ==> 'w1' OR body ==> 'w2' OR id % 5 = 0");
        assert_eq!(f[0], "0A000", "{f:?}");
        assert!(f[1].contains("several bitbm25 indexes") && f[2].contains("m_t, m_b"), "{f:?}");
    }

    /// d(id, body, author_id, n, m, created_at, pad): 20,000 rows of about 1,000 bytes (about 7 a
    /// page, about 2,900 pages); author 42 on rows 10 and 15,001 (row 10 holds `x`); `n` spread over
    /// every page (half the rows below 10,000); btrees on author_id, id, n and created_at, a
    /// partial one on m; bitbm25 on body.
    fn d_table() {
        Spi::run(
            "CREATE TABLE d (id int, body text, author_id int, n int, m int, created_at timestamptz, pad text);
             INSERT INTO d SELECT g, CASE WHEN g % 10 = 0 THEN 'x y' ELSE 'y z' END,
               CASE WHEN g IN (10, 15001) THEN 42 WHEN g % 97 = 0 THEN NULL ELSE 100 + g % 1000 END,
               (g * 7919) % 20000, g % 9, now() - (g || ' hours')::interval, repeat('p', 1000)
             FROM generate_series(1, 20000) g;
             CREATE INDEX ON d (author_id); CREATE INDEX ON d (id); CREATE INDEX ON d (n); CREATE INDEX ON d (created_at);
             CREATE INDEX d_m_pos ON d (m) WHERE m > 0;
             CREATE INDEX d_b ON d USING bitbm25 (body);
             ANALYZE d; SET bitbm25.enable_index_probe = on",
        )
        .unwrap();
    }

    fn analyze(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    /// Task 18: another Postgres index answers a restriction no bitbm25 index covers, as a
    /// bitmap source an intersect drives with.
    #[pg_test]
    fn bitmap_source_intersect() {
        d_table();
        let q = "SELECT id FROM d WHERE body ==> 'x' AND author_id = 42";
        let e = explain(q);
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("Combine: intersect") && e.contains("Source: d_author_id_idx (bitmap: author_id = 42)"), "{e}");
        let driving = e.lines().find(|l| l.contains("Driving:")).unwrap_or_default();
        assert!(driving.contains("d_author_id_idx"), "{e}");
        assert_eq!(ids(q), vec![10]);
        assert_eq!(ids(q), ids("SELECT id FROM d WHERE body ~ '(^| )x( |$)' AND author_id = 42"));
        let a = analyze(q);
        assert!(a.contains("Rows Read: ") && a.contains("d_author_id_idx 2"), "{a}");
    }

    /// Task 18: a bitmap source in a union: its rows join the candidates, a row only it returns
    /// scoring 0.
    #[pg_test]
    fn bitmap_source_union() {
        d_table();
        let q = "SELECT id, bitbm25.score(ctid) FROM d WHERE body ==> 'x' OR id = 7";
        let e = explain(q);
        assert!(e.contains("Combine: union") && e.contains("(bitmap: id = 7)"), "{e}");
        let got = id_scores(q);
        assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), ids("SELECT id FROM d WHERE body ~ '(^| )x( |$)' OR id = 7"));
        assert_eq!(got.iter().find(|x| x.0 == 7).map(|x| x.1), Some(0.0));
        assert!(got.iter().any(|x| x.1 > 0.0));
    }

    /// Task 18: the clause shapes a bitmap source answers (commuted, `= ANY`, `IS NULL`, an OR of
    /// atoms as a BitmapOr, a partial index, a stable expression); an expression no index holds
    /// stays a filter, and the planner warning names it.
    #[pg_test]
    fn bitmap_shapes() {
        d_table();
        Spi::run("SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        for (c, plain) in [
            ("42 = author_id", "author_id = 42"),
            ("author_id = ANY ('{42, 43}')", "author_id IN (42, 43)"),
            ("author_id IS NULL", "author_id IS NULL"),
            ("(author_id = 42 OR n = 3)", "(author_id = 42 OR n = 3)"),
            ("m > 5", "m > 5"),
            ("created_at >= now() - interval '7 days'", "created_at >= now() - interval '7 days'"),
        ] {
            let q = format!("SELECT id, bitbm25.score(ctid) FROM d WHERE body ==> 'x' AND {c} ORDER BY 2 DESC, 1 LIMIT 10");
            let e = explain(&q);
            assert!(e.contains("(bitmap: "), "{c}: {e}");
            let want: Vec<i32> = Spi::connect(|cl| cl.select(&format!("SELECT id FROM d WHERE body ~ '(^| )x( |$)' AND {plain}"), None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect());
            let got = ids(&format!("SELECT id FROM d WHERE body ==> 'x' AND {c}"));
            let mut want = want;
            want.sort_unstable();
            assert_eq!(got, want, "{c}");
            assert!(!got.is_empty() || c.contains("NULL"), "{c}: no rows");
        }
        let e = explain("SELECT id FROM d WHERE body ==> 'x' AND m > 5");
        assert!(e.contains("Source: d_m_pos (bitmap: m > 5)"), "{e}");
        Spi::run("RESET bitbm25.debug_multi_index; SET bitbm25.planner_warnings = on").unwrap();
        crate::scan::plan::WARNINGS.with(|w| w.borrow_mut().clear());
        let e = explain("SELECT id FROM d WHERE body ==> 'x' AND lower(body) = 'x'");
        assert!(!e.contains("(bitmap: "), "{e}");
        let w = crate::scan::plan::WARNINGS.with(|w| w.borrow().clone());
        assert!(w.iter().any(|x| x == "(lower(body) = 'x'::text) has no index to probe: it stays a filter"), "{w:?}");
    }

    /// Task 18: a bitmap with lossy pages (work_mem too small for one bit per row) gives every line
    /// pointer of those pages as candidates; the quals recheck them.
    #[pg_test]
    fn bitmap_lossy_pages() {
        d_table();
        Spi::run("SET work_mem = '64kB'; SET bitbm25.debug_multi_index = 'intersect'").unwrap();
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = Some(vec!["d_n_idx".into(), "d_b".into()]));
        let q = "SELECT id FROM d WHERE body ==> 'x' AND n < 10000";
        let a = analyze(q);
        let got = ids(q);
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = None);
        let line = a.lines().find(|l| l.contains("Bitmap: exact ")).unwrap_or_else(|| panic!("{a}"));
        let lossy: u64 = line.split("lossy ").nth(1).and_then(|s| s.split(' ').next()).and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("{line}"));
        assert!(lossy > 0, "{a}");
        assert_eq!(got, ids("SELECT id FROM d WHERE body ~ '(^| )x( |$)' AND n < 10000"));
    }

    /// Task 18, ruling 23: `bitbm25.enable_index_probe` is on by default (a selective restriction
    /// reads its btree's bitmap); off, 0b's single-index row scan: the restriction a filter, no
    /// multi path.
    #[pg_test]
    fn enable_index_probe_on_by_default() {
        d_table();
        Spi::run("RESET bitbm25.enable_index_probe").unwrap();
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.enable_index_probe").unwrap().unwrap(), "on");
        let e = explain("SELECT id FROM d WHERE body ==> 'x' AND author_id = 42");
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("(bitmap: author_id = 42)"), "{e}");
        Spi::run("SET bitbm25.enable_index_probe = off").unwrap();
        let e = explain("SELECT id FROM d WHERE body ==> 'x' AND author_id = 42");
        assert!(e.contains("Custom Scan (bitbm25) on d") && e.contains("Filter: (author_id = 42)") && !e.contains("bitbm25 multi"), "{e}");
        assert!(last_paths().iter().all(|p| p.starts_with("bitbm25 ") && !p.starts_with("bitbm25 multi")), "{:?}", last_paths());
    }

    /// Ruling 23: a bitmap source is priced against the heap it saves. Half the table's rows
    /// (author_id < 600) as a bitmap cost more than fetching every 'x' row in heap order and
    /// filtering, so the count and the top 10 keep 0b's plan, and no multi path is even priced
    /// (the lower bound already loses). A top 10 that only starts in score order (`, id`) prices
    /// them and still keeps 0b's: no plan reading no bitmap stands in for it, winning a tie on its
    /// rows. A selective bitmap (author_id = 42) still drives.
    #[pg_test]
    fn bitmap_priced_against_the_heap_it_saves() {
        d_table();
        let count = "SELECT count(*) FROM d WHERE body ==> 'x' AND author_id < 600";
        let top = "SELECT id FROM d WHERE body ==> 'x' AND author_id < 600 ORDER BY bitbm25.score(ctid) DESC LIMIT 10";
        for q in [count, top] {
            let e = explain(q);
            assert!(e.contains("Custom Scan (bitbm25) on d") && !e.contains("bitbm25 multi"), "{q}: {e}");
            assert!(!last_paths().iter().any(|p| p.starts_with("bitbm25 multi")), "{q}: {:?}", last_paths());
        }
        let e = explain("SELECT id FROM d WHERE body ==> 'x' AND author_id < 600 ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10");
        assert!(e.contains("Custom Scan (bitbm25) on d") && !e.contains("bitbm25 multi"), "{e}");
        assert!(last_paths().iter().filter(|p| p.starts_with("bitbm25 multi")).all(|p| p.contains("[0, 1]") || p.contains("union")), "{:?}", last_paths());
        assert_eq!(Spi::get_one::<i64>(count).unwrap(), Spi::get_one::<i64>("SELECT count(*) FROM d WHERE body ~ '(^| )x( |$)' AND author_id < 600").unwrap());
        let e = explain("SELECT count(*) FROM d WHERE body ==> 'x' AND author_id = 42");
        assert!(e.contains("Custom Scan (bitbm25 multi)") && e.contains("(bitmap: author_id = 42)"), "{e}");
    }

    /// Review (RLS 1): a probed source's index values are computed from the candidate's heap row
    /// before any qual runs. Rows outside a partial index's predicate are skipped (else a
    /// spurious error: here a division by zero on n = 0); under a row-level security policy no
    /// plan probes an expression or partial index (its expressions would run on rows the policy
    /// hides): another plan answers, or the refusal is loud.
    #[pg_test]
    fn probe_never_computes_index_values_it_must_not() {
        Spi::run(
            "CREATE TABLE rq (id int, n int, body text); INSERT INTO rq SELECT i, i % 5, 'w' FROM generate_series(1, 50) i;
             CREATE INDEX rq_b ON rq USING bitbm25 (body); CREATE INDEX rq_x ON rq USING bitbm25 (((100 / n)::text)) WHERE n <> 0;
             ALTER TABLE rq ENABLE ROW LEVEL SECURITY; CREATE POLICY nz ON rq USING (n <> 0);
             CREATE ROLE bitbm25_rq; GRANT SELECT ON rq TO bitbm25_rq; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_rq; ANALYZE rq;
             SET bitbm25.debug_multi_index = 'intersect'",
        )
        .unwrap();
        let q = "SELECT id, bitbm25.score(ctid) FROM rq WHERE body ==> 'w' AND (100 / n)::text ==> '25' AND n <> 0";
        let want: Vec<i32> = (1..=50).filter(|i| i % 5 == 4).collect();
        // the owner (no policy): rq_x probed for rq_b's candidates, the n = 0 rows skipped
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = Some(vec!["rq_b".into()]));
        let e = explain(q);
        assert!(e.contains("Probed: rq_x"), "{e}");
        assert_eq!(id_scores(q).iter().map(|x| x.0).collect::<Vec<_>>(), want);
        // under the policy: never probed; forced to probe it, the scan is refused instead
        Spi::run("SET ROLE bitbm25_rq").unwrap();
        let f = fields(q);
        assert!(!f[1].contains("division by zero") && f[1].contains("row-level security"), "{f:?}");
        crate::scan::multi::FORCE_DRIVING.with(|f| *f.borrow_mut() = None);
        let e = explain(q);
        assert!(!e.contains("Probed: rq_x"), "{e}");
        assert_eq!(id_scores(q).iter().map(|x| x.0).collect::<Vec<_>>(), want);
    }

    /// Review (RLS 2): a bitmap source's index qual runs on index entries of every row, before the
    /// policy: a clause above the policy's security level becomes one only when it is leakproof
    /// (Postgres's `restriction_is_securely_promotable`). Here `===` is not (it raises on a hidden
    /// row's value): it stays a qual, run after the policy, and the rows are exact.
    #[pg_test]
    fn bitmap_source_never_promotes_a_leaky_qual() {
        Spi::run(
            "CREATE FUNCTION pg_temp.leaky_eq(int, int) RETURNS bool LANGUAGE plpgsql IMMUTABLE AS
               $f$ BEGIN IF $1 % 2 = 1 THEN RAISE EXCEPTION 'saw hidden %', $1; END IF; RETURN $1 = $2; END $f$;
             CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, FUNCTION = pg_temp.leaky_eq);
             CREATE OPERATOR CLASS leaky_ops FOR TYPE int USING btree AS OPERATOR 3 ===, FUNCTION 1 btint4cmp(int, int);
             CREATE TABLE rl (id int, k int, body text); INSERT INTO rl SELECT i, i, 'w' FROM generate_series(1, 40) i;
             CREATE INDEX rl_k ON rl (k leaky_ops); CREATE INDEX rl_k2 ON rl (k); CREATE INDEX rl_b ON rl USING bitbm25 (body);
             ALTER TABLE rl ENABLE ROW LEVEL SECURITY; CREATE POLICY even ON rl USING (k % 2 = 0);
             CREATE ROLE bitbm25_rl; GRANT SELECT ON rl TO bitbm25_rl; GRANT USAGE ON SCHEMA bitbm25 TO bitbm25_rl; ANALYZE rl;
             SET bitbm25.debug_multi_index = 'intersect'; SET bitbm25.enable_index_probe = on",
        )
        .unwrap();
        let q = "SELECT id FROM rl WHERE body ==> 'w' AND k === 4";
        // the owner (no policy): the operator is a bitmap source
        assert!(explain(q).contains("(bitmap: k === 4)"), "{}", explain(q));
        Spi::run("SET ROLE bitbm25_rl").unwrap();
        let e = explain(q);
        assert!(!e.contains("(bitmap:"), "{e}");
        assert_eq!(ids(q), [4]);
        // a leakproof operator above the policy is still promoted
        let e = explain("SELECT id FROM rl WHERE body ==> 'w' AND k = 4");
        assert!(e.contains("(bitmap: k = 4)"), "{e}");
        assert_eq!(ids("SELECT id FROM rl WHERE body ==> 'w' AND k = 4"), [4]);
    }

    /// A cover past 256 indexes is refused (54000), never wrapped onto source 0 (`source` is a u8):
    /// 256 indexes plan and answer; the 257th raises.
    #[pg_test]
    fn cover_past_256_indexes_is_refused() {
        let cols = (0..257).map(|i| format!("c{i} text")).collect::<Vec<_>>().join(", ");
        Spi::run(&format!("CREATE TABLE wide ({cols}); INSERT INTO wide (c0, c256) VALUES (NULL, 'x'), ('x', NULL)")).unwrap();
        for i in 0..257 {
            Spi::run(&format!("CREATE INDEX wide_{i} ON wide USING bitbm25 (c{i})")).unwrap();
        }
        let ors = |r: std::ops::Range<usize>| r.map(|i| format!("c{i} ==> 'x'")).collect::<Vec<_>>().join(" OR ");
        assert_eq!(count(&format!("SELECT count(*) FROM wide WHERE {}", ors(1..257))), 1);
        let f = fields(&format!("SELECT count(*) FROM wide WHERE {}", ors(0..257)));
        assert_eq!(f[0], "54000", "{f:?}");
        assert!(f[1].contains("256") && f[3].ends_with("See bitbm25 error query-too-many-leaves."), "{f:?}");
    }

    /// A rescan (a LATERAL subquery per outer row) of a several-index scan reads every source
    /// afresh: rows and scores equal the same statement's run per outer row with constants.
    #[pg_test]
    fn several_indexes_rescan_per_outer_row() {
        multi_tables();
        Spi::run("CREATE TABLE qo (id int, a text, b text); INSERT INTO qo VALUES (1, 'w1', 'w2'), (2, 'w3', 'w4'), (3, 'w5', NULL), (4, 'w0', 'w6'), (5, 'w1', 'w2')").unwrap();
        let rows: Vec<(i32, Option<String>, Option<String>)> = Spi::connect(|c| c.select("SELECT id, a, b FROM qo ORDER BY id", None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<String>(2).unwrap(), r.get::<String>(3).unwrap())).collect());
        let lit = |s: &Option<String>| s.as_deref().map_or("NULL".to_string(), pgrx::spi::quote_literal);
        // (OFFSET 0 keeps each a subquery run per outer row: pulled up, its ==> would be join clauses)
        for (op, lim) in [("OR", " OFFSET 0"), ("AND", " OFFSET 0"), ("OR", " ORDER BY 2 DESC, 1 LIMIT 4")] {
            let mut want = Vec::new();
            for (o, a, b) in &rows {
                for (id, sc) in id_scores(&format!("SELECT id, bitbm25.score(ctid) FROM m WHERE title ==> {}::text {op} body ==> {}::text{lim}", lit(a), lit(b))) {
                    want.push((*o, id, sc.to_bits()));
                }
            }
            let got: Vec<(i32, i32, u32)> = Spi::connect(|c| {
                c.select(&format!("SELECT o.id, s.id, s.sc FROM qo o CROSS JOIN LATERAL (SELECT id, bitbm25.score(ctid) sc FROM m WHERE title ==> o.a {op} body ==> o.b{lim}) s"), None, &[])
                    .unwrap()
                    .map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<i32>(2).unwrap().unwrap(), r.get::<f32>(3).unwrap().unwrap().to_bits()))
                    .collect()
            });
            let (mut got, mut want) = (got, want);
            got.sort();
            want.sort();
            assert_eq!(got, want, "{op}{lim}");
        }
    }

    // ---- Task 19: top-k across sources (NRA and TA)

    /// (id, score bits) of `sql`'s rows in the statement's order.
    fn ordered(sql: &str) -> Vec<(i32, u32)> {
        Spi::connect(|c| c.select(sql, None, &[]).unwrap().map(|r| (r.get::<i32>(1).unwrap().unwrap(), r.get::<f32>(2).unwrap().unwrap().to_bits())).collect())
    }

    /// Whether a Sort or Incremental Sort runs above the scan.
    fn sorted_above(e: &str) -> bool {
        e.lines().any(|l| matches!(l.trim_start().trim_start_matches("->  "), "Sort" | "Incremental Sort"))
    }

    /// m with 30 rows duplicated (ids + 10000, after the originals in the heap) so scores tie.
    fn tie_tables() {
        multi_tables();
        Spi::run("INSERT INTO m SELECT id + 10000, title, body, note FROM m WHERE id <= 30; ANALYZE m; SET client_min_messages = warning").unwrap();
    }

    fn top_text(r: &mut Rng) -> String {
        let k = r.below(13);
        match r.below(4) {
            0 => format!("w{k} w{}", r.below(13)),
            1 => format!("w{k}^2"),
            2 => format!("w{k}^=1.5"),
            _ => format!("w{k}"),
        }
    }

    /// `op` of a title and a body leaf, 300 queries (seed 37), k in 1, 10, 100: the top-k scan's
    /// rows and scores equal the collected form's (`ORDER BY score + 0 DESC, id`: no pathkeys, a Sort),
    /// bit for bit, ties in id order.
    fn top_k_equals_exhaustive(op: &str, form: &str) {
        tie_tables();
        Spi::run(&format!("SET enable_sort = off; SET bitbm25.debug_multi_index = '{form}'")).unwrap();
        let combine = format!("Combine: {form}");
        let mut r = Rng(37);
        for i in 0..300 {
            let w = format!("title ==> '{}' {op} body ==> '{}'", top_text(&mut r), top_text(&mut r));
            let k = [1, 10, 100][i % 3];
            let q = format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w} ORDER BY 2 DESC LIMIT {k}");
            let e = explain(&q);
            assert!(e.contains(&combine) && e.contains("Sort Keys: score DESC") && !sorted_above(&e), "{q}: {e}");
            let want = ordered(&format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w} ORDER BY bitbm25.score(ctid) + 0::real DESC, id LIMIT {k}"));
            assert_eq!(ordered(&q), want, "{q}");
        }
    }

    /// (startup, total) of the first plan line of `sql` holding `node`.
    fn node_costs(sql: &str, node: &str) -> (f64, f64) {
        let lines: Vec<String> = Spi::connect(|c| c.select(&format!("EXPLAIN {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect());
        let l = lines.iter().find(|l| l.contains(node)).unwrap_or_else(|| panic!("no {node}: {lines:?}"));
        let (a, b) = l[l.find("cost=").unwrap() + 5..].split(' ').next().unwrap().split_once("..").unwrap();
        (a.parse().unwrap(), b.parse().unwrap())
    }

    /// M-3: decision 25's option C leaves out a multi-index plan's unordered variants as it does one
    /// index's unordered scan. A generic top 10 over two indexes, its estimate the parameters', is
    /// offered the ordered multi plan alone with the switch on, both with it off; without a LIMIT,
    /// or with a rarer literal `==>` driving the estimate, both are offered either way.
    #[pg_test]
    fn generic_order_pushdown_takes_multi_unordered_plans() {
        multi_tables();
        let paths = |sql: &str, on: bool| -> Vec<String> {
            Spi::run(&format!(
                "SET LOCAL plan_cache_mode = force_generic_plan; SET LOCAL bitbm25.enable_generic_order_pushdown = {}; PREPARE g(text, text) AS {sql}",
                if on { "on" } else { "off" }
            ))
            .unwrap();
            crate::scan::plan::LAST_PATHS.with(|p| p.borrow_mut().clear());
            Spi::run("EXPLAIN EXECUTE g('w1', 'w2')").unwrap();
            Spi::run("DEALLOCATE g").unwrap();
            crate::scan::plan::LAST_PATHS.with(|p| p.borrow().iter().filter(|t| t.starts_with("bitbm25 multi Multi")).cloned().collect())
        };
        let mut bad = Vec::new();
        for (sql, takes) in [
            ("SELECT id FROM m WHERE title ==> $1 AND body ==> $2 ORDER BY bitbm25.score(ctid) DESC LIMIT 10", true),
            ("SELECT id FROM m WHERE title ==> $1 AND body ==> $2 ORDER BY bitbm25.score(ctid) DESC", false),
            ("SELECT id FROM m WHERE title ==> $1 AND body ==> $2 AND note ==> 'w9' ORDER BY bitbm25.score(ctid) DESC LIMIT 10", false),
        ] {
            let (off, on) = (paths(sql, false), paths(sql, true));
            let ok = off.iter().any(|t| t.contains(" ordered")) && off.iter().any(|t| !t.contains(" ordered"))
                && on.iter().any(|t| t.contains(" ordered")) && on.iter().any(|t| !t.contains(" ordered")) != takes;
            if !ok {
                bad.push(format!("{sql}: off {off:?}, on {on:?}"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// M-1: a multi-index ordered plan (NRA here) is priced as one index's top k is (D4's Y): under
    /// LIMIT k its run holds its k rows' heap and the passes they take, scaled by rows/k, so the
    /// Limit's share of it (the Limit's total less the scan's startup) is the same for a narrow and a
    /// broad intersection. Postgres's proration (k/rows of every candidate's heap) would shrink it as
    /// the candidates grow.
    #[pg_test]
    fn multi_top_k_heap_is_k_rows() {
        multi_tables();
        Spi::run("SET LOCAL enable_sort = off").unwrap();
        let share = |w: &str| {
            let q = format!("SELECT id FROM m WHERE {w} ORDER BY bitbm25.score(ctid) DESC LIMIT 10");
            let e = explain(&q);
            assert!(e.contains("Combine: intersect") && e.contains("Sort Keys: score DESC") && !sorted_above(&e), "{q}: {e}");
            node_costs(&q, "Limit").1 - node_costs(&q, "Custom Scan").0
        };
        let (narrow, broad) = (share("title ==> 'w1' AND body ==> 'w2'"), share("title ==> 'w1 OR w2 OR w3' AND body ==> 'w0 OR w1 OR w2'"));
        assert!(narrow > 1.0 && (narrow - broad).abs() <= 0.02, "the Limit's share: narrow {narrow}, broad {broad}");
    }

    #[pg_test]
    fn nra_equals_exhaustive() {
        top_k_equals_exhaustive("AND", "intersect");
    }

    #[pg_test]
    fn ta_equals_exhaustive() {
        top_k_equals_exhaustive("OR", "union");
    }

    /// A negative boost: a constant text plans the collected form with a Sort above; a parameter
    /// advertises the order, and the scan collects and sorts itself (ruling 19). Both equal the
    /// collected form, bit for bit.
    #[pg_test]
    fn negative_boost_falls_back() {
        tie_tables();
        let want = ordered("SELECT id, bitbm25.score(ctid) FROM m WHERE title ==> 'w1^-1' OR body ==> 'w2' ORDER BY bitbm25.score(ctid) + 0::real DESC, id LIMIT 10");
        assert!(want.len() == 10);
        // (`, 1`: a Sort's top-N heap keeps no order among ties)
        let q = "SELECT id, bitbm25.score(ctid) FROM m WHERE title ==> 'w1^-1' OR body ==> 'w2' ORDER BY 2 DESC, 1 LIMIT 10";
        let e = explain(q);
        assert!(sorted_above(&e) && e.contains("Custom Scan (bitbm25 multi)"), "{e}");
        assert_eq!(ordered(q), want);
        Spi::run("SET enable_sort = off; SET plan_cache_mode = force_generic_plan; PREPARE q(text) AS SELECT id, bitbm25.score(ctid) FROM m WHERE title ==> $1 OR body ==> 'w2' ORDER BY 2 DESC LIMIT 10").unwrap();
        let e = explain("EXECUTE q('w1^-1')");
        assert!(!sorted_above(&e) && e.contains("Sort Keys: score DESC"), "{e}");
        assert_eq!(ordered("EXECUTE q('w1^-1')"), want);
        assert_eq!(ordered("EXECUTE q('w1')"), ordered("SELECT id, bitbm25.score(ctid) FROM m WHERE title ==> 'w1' OR body ==> 'w2' ORDER BY bitbm25.score(ctid) + 0::real DESC, id LIMIT 10"));
    }

    /// 20 identical rows: a tie at the cut keeps the lowest ids.
    #[pg_test]
    fn ties_at_the_cut() {
        Spi::run(
            "CREATE TABLE tt (id int, title text, body text); INSERT INTO tt SELECT g, 'a', 'b' FROM generate_series(1, 20) g;
             CREATE INDEX tt_t ON tt USING bitbm25 (title); CREATE INDEX tt_b ON tt USING bitbm25 (body); ANALYZE tt; SET enable_sort = off",
        )
        .unwrap();
        for op in ["AND", "OR"] {
            let q = format!("SELECT id, bitbm25.score(ctid) FROM tt WHERE title ==> 'a' {op} body ==> 'b' ORDER BY 2 DESC LIMIT 5");
            assert!(!sorted_above(&explain(&q)), "{}", explain(&q));
            assert_eq!(ordered(&q).iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2, 3, 4, 5], "{op}");
        }
    }

    /// A dis-max across sources isn't bounded by the sources' sum: no top-k, a Sort above.
    #[pg_test]
    fn dismax_across_sources_no_nra() {
        tie_tables();
        let w = "bitbm25.disjunction_max(ARRAY[title ==> 'w1', body ==> 'w1'], 0.1)";
        let q = format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w} ORDER BY 2 DESC, 1 LIMIT 10");
        let e = explain(&q);
        assert!(sorted_above(&e) && e.contains("Custom Scan (bitbm25 multi)") && !e.contains("Sort Keys: score"), "{e}");
        let got = ordered(&q);
        assert_eq!(got.len(), 10);
        assert_eq!(got, ordered(&format!("SELECT id, bitbm25.score(ctid) FROM m WHERE {w} ORDER BY bitbm25.score(ctid) + 0::real DESC, id LIMIT 10")));
    }

    /// Column keys all in one driving source: that source streams in key order and the scan
    /// advertises the column keys alone (an Incremental Sort orders each group by score).
    #[pg_test]
    fn column_keys_in_one_source() {
        // (n filled at INSERT: an UPDATE before CREATE INDEX in this transaction would leave the
        // index unusable here, `indcheckxmin`)
        Spi::run(
            "CREATE TABLE c (id int, title text, body text, n int);
             INSERT INTO c SELECT g, 'x' || g % 3, 'y' || g % 5, (g * 7) % 6 FROM generate_series(1, 100) g;
             CREATE INDEX ix_t ON c USING bitbm25 (title); CREATE INDEX ix_bn ON c USING bitbm25 (body, n);
             ANALYZE c; SET enable_sort = off; SET client_min_messages = warning",
        )
        .unwrap();
        let q = "SELECT id, bitbm25.score(ctid) FROM c WHERE title ==> 'x1' AND body ==> 'y1' ORDER BY n, 2 DESC, id LIMIT 10";
        let e = explain(q);
        assert!(e.contains("Incremental Sort") && e.contains("Custom Scan (bitbm25 multi)") && e.contains("Sort Keys: n"), "{e}");
        let got = ordered(q);
        assert!(!got.is_empty());
        let want = Spi::connect(|c| c.select("SELECT id FROM c WHERE title = 'x1' AND body = 'y1' ORDER BY n, id LIMIT 10", None, &[]).unwrap().map(|r| r.get::<i32>(1).unwrap().unwrap()).collect::<Vec<_>>());
        // one score for every row (each field holds one term), so `2 DESC` orders nothing
        assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), want);
        assert_eq!(got, ordered("SELECT id, bitbm25.score(ctid) FROM c WHERE title ==> 'x1' AND body ==> 'y1' ORDER BY n + 0, 2 DESC, id LIMIT 10"));
    }
}

#[cfg(test)]
mod unit {
    use crate::scan::multi::bound_of;

    /// The bound is the least f32 at or above the f64 sum of each last score's rounding interval
    /// top, widened for reassociation.
    #[test]
    fn bound_of_cases() {
        let b = bound_of(&[1.0, 2.0], 2);
        let x = (f64::from(1.0f32.next_up()) + f64::from(2.0f32.next_up())) * (1.0 + 3.0 * f64::EPSILON);
        assert!(b >= 3.0 && f64::from(b) >= x && f64::from(b.next_down()) < x, "{b}");
        assert!(bound_of(&[0.0], 1) > 0.0);
        assert_eq!(bound_of(&[], 1), 0.0);
        assert_eq!(bound_of(&[f32::MAX], 1), f32::INFINITY);
    }
}
