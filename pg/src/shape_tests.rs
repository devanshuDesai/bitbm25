//! Index shapes refused until the code that reads them lands.
/// Until the tasks that read them land, every index shape but one text-like key column is refused
/// before any datum is read (security fix after Task 2: the opclasses accept these types). Builds
/// read every shape since Task 9; scans and counts are refused until Task 11.
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// Every shape the opclasses accept builds since Task 9, each row converted under the
    /// descriptor (scans of them stay refused until Task 11).
    #[pg_test]
    fn every_shape_builds() {
        for (ty, value, def) in [
            ("jsonb", "'{\"a\": 1}'", "(c)"),
            ("text[]", "'{a,b}'", "(c)"),
            ("int", "1", "(c)"),
            ("text", "'a'", "(c, d)"),
        ] {
            Spi::run(&format!("DROP TABLE IF EXISTS s; CREATE TABLE s (c {ty}, d text); INSERT INTO s VALUES ({value}, 'b'); CREATE INDEX s_idx ON s USING bitbm25 {def}")).unwrap();
            let rows: u64 = crate::testing::parts_of("s_idx").iter().map(|p| p.segment.info().rows).sum();
            assert_eq!(rows, 1, "{ty} {def}");
        }
    }

    #[pg_test]
    fn varchar_and_citext_like_text_accepted() {
        Spi::run("CREATE TABLE d (v varchar(20)); INSERT INTO d VALUES ('apple'); CREATE INDEX ON d USING bitbm25 (v)").unwrap();
        Spi::run("INSERT INTO d VALUES ('pear')").unwrap();
    }

    /// A two-column index takes inserts and answers scans of either field (since Task 11).
    #[pg_test]
    fn scan_of_two_columns() {
        Spi::run("CREATE TABLE d (title text, body text); CREATE INDEX ON d USING bitbm25 (title, body); INSERT INTO d VALUES ('apple', 'pie'), ('pear', 'apple')").unwrap();
        assert_eq!(Spi::get_one::<String>("SELECT body FROM d WHERE title ==> 'apple'").unwrap().as_deref(), Some("pie"));
        assert_eq!(Spi::get_one::<String>("SELECT title FROM d WHERE body ==> 'apple'").unwrap().as_deref(), Some("pear"));
    }

    // A `==>` is answered only from the index field it names (security review of Task 6): an
    // expression over an indexed column is not that column, and a two-column index is refused
    // at scan until the executor searches each leaf's own field (Task 11).
    #[pg_test(error = "==> on t.(expression) needs a bitbm25 index on that column")]
    fn expression_over_indexed_column_is_not_the_column() {
        Spi::run("CREATE TABLE t (body text); INSERT INTO t VALUES ('apple'), ('pear'); CREATE INDEX ON t USING bitbm25 (body)").unwrap();
        // body || 'x' analyzes to applex / pearx: never answered from body's postings
        Spi::run("SELECT count(*) FROM t WHERE (body || 'x') ==> 'apple'").unwrap();
    }

    /// A count on a two-column index counts the field its ==> names (since Task 14).
    #[pg_test]
    fn second_field_never_answered_from_the_first() {
        Spi::run("CREATE TABLE d (title text, body text); CREATE INDEX ON d USING bitbm25 (title, body); INSERT INTO d VALUES ('apple', 'pear')").unwrap();
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM d WHERE body ==> 'apple'").unwrap(), Some(0));
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM d WHERE title ==> 'apple'").unwrap(), Some(1));
    }

    /// count(*) over any restriction shape equals the Aggregate's count over the row scan.
    #[pg_test]
    fn count_mode_only_for_a_plain_match() {
        Spi::run("CREATE TABLE t (body text); INSERT INTO t VALUES ('apple'), ('pear'), (NULL); CREATE INDEX ON t USING bitbm25 (body)").unwrap();
        for w in ["(body ==> 'apple') IS NOT TRUE", "NOT (body ==> 'apple')", "body ==> 'apple' OR body ==> 'pear'"] {
            let direct = Spi::get_one::<i64>(&format!("SELECT count(*) FROM t WHERE {w}")).unwrap();
            let fenced = Spi::get_one::<i64>(&format!("SELECT count(*) FROM (SELECT 1 FROM t WHERE {w} OFFSET 0) s")).unwrap();
            assert_eq!(direct, fenced, "{w}");
        }
    }
}
