//! Index shapes refused until the code that reads them lands.
/// Until the tasks that read them land, every index shape but one text-like key column is refused
/// before any datum is read (security fix after Task 2: the opclasses accept these types).
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    #[pg_test(error = "bitbm25 indexes don't cover column \"meta\" of type jsonb yet")]
    fn jsonb_refused() {
        Spi::run("CREATE TABLE d (meta jsonb); INSERT INTO d VALUES ('{\"a\": 1}'); CREATE INDEX ON d USING bitbm25 (meta)").unwrap();
    }

    #[pg_test(error = "bitbm25 indexes don't cover column \"tags\" of type text[] yet")]
    fn text_array_refused() {
        Spi::run("CREATE TABLE d (tags text[]); INSERT INTO d VALUES ('{a,b}'); CREATE INDEX ON d USING bitbm25 (tags)").unwrap();
    }

    #[pg_test(error = "bitbm25 indexes don't cover column \"n\" of type integer yet")]
    fn int_refused() {
        Spi::run("CREATE TABLE d (n int); INSERT INTO d VALUES (1); CREATE INDEX ON d USING bitbm25 (n)").unwrap();
    }

    #[pg_test(error = "bitbm25 indexes on more than one column are not supported yet")]
    fn two_columns_refused() {
        Spi::run("CREATE TABLE d (title text, body text); INSERT INTO d VALUES ('a', 'b'); CREATE INDEX ON d USING bitbm25 (title, body)").unwrap();
    }

    #[pg_test]
    fn varchar_and_citext_like_text_accepted() {
        Spi::run("CREATE TABLE d (v varchar(20)); INSERT INTO d VALUES ('apple'); CREATE INDEX ON d USING bitbm25 (v)").unwrap();
        Spi::run("INSERT INTO d VALUES ('pear')").unwrap();
    }

    /// An index of a refused shape that exists anyway (made by a build that allowed it) takes
    /// inserts (they convert every shape since Task 5) but refuses scans before reading a datum.
    #[pg_test(error = "bitbm25 indexes on more than one column are not supported yet")]
    fn scan_of_refused_shape() {
        Spi::run("CREATE TABLE d (title text, body text)").unwrap();
        Spi::run("SELECT bitbm25.test_allow_any_shape(true)").unwrap();
        Spi::run("CREATE INDEX ON d USING bitbm25 (title, body)").unwrap();
        Spi::run("SELECT bitbm25.test_allow_any_shape(false)").unwrap();
        Spi::run("INSERT INTO d VALUES ('apple', 'pie')").unwrap();
        Spi::run("SELECT * FROM d WHERE title ==> 'apple'").unwrap();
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

    #[pg_test(error = "bitbm25 indexes on more than one column are not supported yet")]
    fn second_field_never_answered_from_the_first() {
        Spi::run("CREATE TABLE d (title text, body text); SELECT bitbm25.test_allow_any_shape(true); CREATE INDEX ON d USING bitbm25 (title, body); SELECT bitbm25.test_allow_any_shape(false)").unwrap();
        Spi::run("INSERT INTO d VALUES ('apple', 'pear')").unwrap();
        Spi::run("SELECT count(*) FROM d WHERE body ==> 'apple'").unwrap();
    }

    /// count(*) is answered by the index only for exactly one top-level ==>; any other shape of
    /// its one restriction is never read as one (it plans the ordinary Aggregate).
    #[pg_test]
    fn count_mode_only_for_a_plain_match() {
        Spi::run("CREATE TABLE t (body text); INSERT INTO t VALUES ('apple'), ('pear'); CREATE INDEX ON t USING bitbm25 (body)").unwrap();
        let plan = Spi::get_one::<pgrx::Json>("EXPLAIN (FORMAT JSON) SELECT count(*) FROM t WHERE (body ==> 'apple') IS NOT TRUE").unwrap().unwrap().0.to_string();
        assert!(!plan.contains("bitbm25 count"), "{plan}");
    }
}
