//! Tests of write-path Task 10's scope: an attempt belongs to one `IndexInfo` (R5), made at the
//! end of the statement that opened it. A caught error leaves nothing behind, a nested statement
//! neither takes nor leaves an outer statement's mark, every index a statement flushed merges
//! (two indexes, two routed partitions), and a merge published stays published whatever fails
//! after it. Each is a real statement through the executor, in a `DO` block where it must fail.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::insert_merge_tests::tests::{all_in_flight, flushes, insert, merges, table, SMALL};
    use crate::test_helpers::twin_bits;
    use crate::testing::manifest_of;

    /// `rows` rows from seed `from` of `bytes` bytes after the words `common` and `w<k>`.
    fn common(t: &str, from: i64, rows: i64, bytes: i64) {
        Spi::run(&format!("INSERT INTO {t} (body) SELECT 'common w' || (i % 7) || ' ' || bitbm25.test_entropy_text(i, {bytes}) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
    }

    const Q: [&str; 3] = ["common", "common AND w3", "w1 OR w5"];

    fn segment_count(index: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT bitbm25.segment_count('{index}'::regclass)")).unwrap().unwrap()
    }

    /// `test_twin_rows` with scores: 'ok' or the first difference.
    fn twin_rows(a: &str, b: &str, queries: &[&str]) -> String {
        let list = queries.iter().map(|q| pgrx::spi::quote_literal(q)).collect::<Vec<_>>().join(",");
        Spi::get_one::<String>(&format!("SELECT bitbm25.test_twin_rows('{a}'::regclass, '{b}'::regclass, ARRAY[{list}]::text[], true)")).unwrap().unwrap()
    }

    // ---- caught errors, nested statements ----

    /// R5: an error before an `IndexInfo`'s cleanup means no merge for it, and leaves no mark for
    /// any later statement. A block's INSERT flushes (several times) and fails on its last row,
    /// the error caught: no attempt at all, though the flushes' segments are in the index. The
    /// next statement, a single small row, makes no attempt either (nothing was left to steal), and
    /// the one after it, which flushes, makes one and merges, the failed statement's segments with
    /// its own.
    #[pg_test]
    fn caught_error_no_merge() {
        table("ce", &format!("{SMALL}, merge_on_insert = true"));
        let (m0, f0) = (merges(), flushes());
        Spi::run("DO $$ BEGIN INSERT INTO ce (body) SELECT CASE WHEN i = 2000 THEN (1 / (i - 2000))::text ELSE bitbm25.test_entropy_text(i, 200) END FROM generate_series(1, 2000) i; EXCEPTION WHEN division_by_zero THEN NULL; END $$").unwrap();
        assert!(flushes() - f0 >= 2, "the failed statement flushed before it failed: {}", flushes() - f0);
        assert_eq!(merges(), m0, "no attempt for a statement that errored");
        assert!(segment_count("ce_idx") >= 2, "its flushes' segments are in the index, unmerged: {}", segment_count("ce_idx"));
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM ce").unwrap().unwrap(), 0, "its rows are rolled back");
        // a statement of its own that doesn't flush: no mark from the dead one
        let f1 = flushes();
        insert("ce", 5_000, 1, 20);
        assert_eq!(flushes(), f1, "no flush");
        assert_eq!(merges(), m0, "nothing left over to merge for");
        // one that flushes merges as it should
        let (segments, f2) = (segment_count("ce_idx"), flushes());
        insert("ce", 6_000, 2_000, 200);
        let (m, r) = (merges(), crate::insert_merge::last());
        assert_eq!((m.attempts - m0.attempts, m.merges - m0.merges), (1, 1), "{m:?} {r:?}");
        assert!(segment_count("ce_idx") < segments + (flushes() - f2), "the merge took segments out: {} after {segments} and {} flushes", segment_count("ce_idx"), flushes() - f2);
    }

    /// R5: the mark is the `IndexInfo`'s, so a statement nested in another (a trigger's) cleans up
    /// its own and nothing else's. An AFTER STATEMENT trigger runs a nested INSERT while the outer
    /// statement's cleanup is still to come, and reads `attempts` around it:
    /// - the outer flushed, the nested statement did not: the nested statement makes no attempt (it
    ///   takes nothing of the outer's), the outer makes its own at its end;
    /// - the nested statement flushed, the outer did not: the nested one makes its attempt as it
    ///   ends, the outer none;
    /// - both flushed: one each (each `IndexInfo`, not the statement, is the scope), two in all.
    /// The control: no nested statement, one attempt.
    #[pg_test]
    fn nested_statement_scope() {
        table("ns", &format!("{SMALL}, merge_on_insert = true"));
        Spi::run(
            "SELECT set_config('t10.nested', '', false), set_config('t10.seen', '', false);
             CREATE FUNCTION ns_after() RETURNS trigger LANGUAGE plpgsql AS $f$
             DECLARE what text := current_setting('t10.nested'); a0 bigint; a1 bigint;
             BEGIN
               IF pg_trigger_depth() > 1 OR what = '' THEN RETURN NULL; END IF;
               SELECT attempts INTO a0 FROM bitbm25.backend_merges();
               IF what = 'small' THEN
                 INSERT INTO ns (body) VALUES ('a small row');
               ELSE
                 INSERT INTO ns (body) SELECT bitbm25.test_entropy_text(i + 1000000, 50000) FROM generate_series(1, 3) i;
               END IF;
               SELECT attempts INTO a1 FROM bitbm25.backend_merges();
               PERFORM set_config('t10.seen', (a1 - a0)::text, false);
               RETURN NULL;
             END $f$;
             CREATE TRIGGER ns_t AFTER INSERT ON ns FOR EACH STATEMENT EXECUTE FUNCTION ns_after()",
        )
        .unwrap();
        // (nested statement, outer statement's rows of 50,000 bytes or one small row, attempts the
        // nested statement made, attempts the whole statement made)
        let cases: [(&str, i64, &str, i64, i64); 4] = [
            ("control: no nested statement", 3, "", 0, 1),
            ("outer flushed, nested did not", 3, "small", 0, 1),
            ("nested flushed, outer did not", 1, "big", 1, 1),
            ("both flushed", 3, "big", 1, 2),
        ];
        let (m0, mut seed) = (merges(), 0);
        for (what, rows, nested, seen, total) in cases {
            Spi::run(&format!("SELECT set_config('t10.nested', '{nested}', false), set_config('t10.seen', '', false)")).unwrap();
            let (was, f) = (merges(), flushes());
            seed += 10_000;
            if rows == 1 {
                insert("ns", seed, 1, 20);
            } else {
                common("ns", seed, rows, 50_000);
            }
            let (now, r) = (merges(), crate::insert_merge::last());
            let got = Spi::get_one::<String>("SELECT current_setting('t10.seen')").unwrap().unwrap();
            assert_eq!(got, if nested.is_empty() { String::new() } else { seen.to_string() }, "{what}: attempts the nested statement made: {r:?}");
            assert_eq!(now.attempts - was.attempts, total, "{what}: attempts in all: {r:?}");
            assert!(flushes() > f, "{what}: something flushed");
        }
        assert!(merges().merges > m0.merges, "and merges happened along the way");
    }

    /// M11: a FOR EACH ROW trigger whose nested statement flushes. Each firing runs its statement
    /// with an `IndexInfo` of its own, so each makes its own attempt as it ends: three rows, three
    /// attempts. The outer statement writes no row of the index and makes none.
    #[pg_test]
    fn row_trigger_nested_flushes() {
        table("rt", &format!("{SMALL}, merge_on_insert = true"));
        Spi::run(
            "CREATE TABLE rt_src (n int);
             CREATE FUNCTION rt_each() RETURNS trigger LANGUAGE plpgsql AS $f$
             BEGIN
               INSERT INTO rt (body) SELECT bitbm25.test_entropy_text(NEW.n * 10 + i, 50000) FROM generate_series(1, 3) i;
               RETURN NULL;
             END $f$;
             CREATE TRIGGER rt_t AFTER INSERT ON rt_src FOR EACH ROW EXECUTE FUNCTION rt_each()",
        )
        .unwrap();
        let (was, f) = (merges(), flushes());
        Spi::run("INSERT INTO rt_src SELECT g FROM generate_series(1, 3) g").unwrap();
        let (now, r) = (merges(), crate::insert_merge::last());
        assert!(flushes() - f >= 3, "each firing's statement flushed: {} flushes", flushes() - f);
        assert_eq!(now.attempts - was.attempts, 3, "one attempt for each firing's statement: {r:?}");
    }

    /// M11: a non-HOT UPDATE that flushes (the indexed text changes, so every new row version goes
    /// through aminsert) makes one attempt as it ends, as an INSERT does.
    #[pg_test]
    fn update_flushes_one_attempt() {
        table("up", &format!("{SMALL}, merge_on_insert = true"));
        insert("up", 0, 40, 200);
        let (was, f) = (merges(), flushes());
        Spi::run("UPDATE up SET body = bitbm25.test_entropy_text(id + 100000, 5000)").unwrap();
        let (now, r) = (merges(), crate::insert_merge::last());
        assert!(flushes() > f, "the UPDATE flushed");
        assert_eq!(now.attempts - was.attempts, 1, "one attempt at its end: {r:?}");
        let hot = Spi::get_one::<i64>("SELECT n_tup_hot_upd FROM pg_stat_xact_user_tables WHERE relname = 'up'").unwrap().unwrap();
        assert_eq!(hot, 0, "no row was updated HOT");
    }

    // ---- every index a statement flushed ----

    /// R5: one statement that flushes two merging indexes makes two attempts and two merges (the
    /// third index of the table, merge off, none), and each index answers as the third does.
    #[pg_test]
    fn two_indexes_one_statement() {
        Spi::run(&format!(
            "CREATE TABLE ti (id serial, body text);
             CREATE INDEX ti_a ON ti USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true);
             CREATE INDEX ti_b ON ti USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true);
             CREATE INDEX ti_c ON ti USING bitbm25 (body) WITH ({SMALL})"
        ))
        .unwrap();
        let (before, f) = (merges(), flushes());
        common("ti", 0, 4_000, 200);
        assert!(flushes() - f >= 6, "all three indexes flushed at least twice: {}", flushes() - f);
        let (after, r) = (merges(), crate::insert_merge::last());
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (2, 2), "one attempt and one merge a merging index: {after:?} {r:?}");
        let counts = ["ti_a", "ti_b", "ti_c"].map(segment_count);
        assert!(counts[0] < counts[2] && counts[1] < counts[2], "both merged, the third did not: {counts:?}");
        for index in ["ti_a", "ti_b"] {
            assert_eq!(twin_bits(index, "ti_c", &Q), "ok", "{index}");
            assert_eq!(twin_rows(index, "ti_c", &Q), "ok", "{index}");
        }
    }

    /// The leaf's index with `merge_on_insert` set (`merging`) or not.
    fn leaf_index(leaf: &str, merging: bool) -> String {
        Spi::get_one::<String>(&format!(
            "SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
             WHERE i.indrelid = '{leaf}'::regclass AND (coalesce(c.reloptions::text, '') LIKE '%merge_on_insert=true%') = {merging}"
        ))
        .unwrap()
        .unwrap_or_else(|| panic!("{leaf} has no index with merge_on_insert {merging}"))
    }

    /// R5: one INSERT into a partitioned table, its rows routed to two partitions that each hold
    /// a merging index (and a merge-off one): the executor opens each partition's indexes once, so
    /// two attempts and two merges, and each partition's merging index holds fewer segments than
    /// its twin and answers as it does.
    #[pg_test]
    fn routed_partitions() {
        Spi::run(&format!(
            "CREATE TABLE rp (id int, k int, body text) PARTITION BY LIST (k);
             CREATE TABLE rp1 PARTITION OF rp FOR VALUES IN (1);
             CREATE TABLE rp2 PARTITION OF rp FOR VALUES IN (2);
             CREATE INDEX rp_on ON rp USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true);
             CREATE INDEX rp_off ON rp USING bitbm25 (body) WITH ({SMALL})"
        ))
        .unwrap();
        let (before, f) = (merges(), flushes());
        Spi::run("INSERT INTO rp (id, k, body) SELECT i, 1 + i % 2, 'common w' || (i % 7) || ' ' || bitbm25.test_entropy_text(i, 200) FROM generate_series(1, 6000) i").unwrap();
        assert!(flushes() - f >= 8, "four indexes flushed at least twice: {}", flushes() - f);
        let (after, r) = (merges(), crate::insert_merge::last());
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (2, 2), "one attempt and one merge a partition: {after:?} {r:?}");
        for leaf in ["rp1", "rp2"] {
            let (on, off) = (leaf_index(leaf, true), leaf_index(leaf, false));
            assert!(manifest_of(&on).segments.len() < manifest_of(&off).segments.len(), "{leaf}: {on} merged, {off} did not");
            assert_eq!(twin_bits(&on, &off, &Q), "ok", "{leaf}");
        }
    }

    // ---- a merge published stays published ----

    /// M5, R5: two merging indexes and a merge-off one on a table; `test_error_in_cleanup` names the
    /// second. A flushing statement, in a block that catches it, merges the first index and fails
    /// in the second's cleanup: the first's merge stays published (fewer segments than the
    /// merge-off index, nothing of it in flight), `merges` 1 and `errored` 1, and both indexes
    /// answer as the merge-off one does. The aborted statement's subtransaction leaves nothing the
    /// merge owns for a reclaim to free: after `test_reclaim_in_flight` every index verifies and
    /// answers as before, and a statement after it merges both again.
    #[pg_test]
    fn later_failure_keeps_merge() {
        Spi::run(&format!(
            "CREATE TABLE lf (id serial, body text);
             CREATE INDEX lf_a ON lf USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true);
             CREATE INDEX lf_b ON lf USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true);
             CREATE INDEX lf_c ON lf USING bitbm25 (body) WITH ({SMALL});
             SELECT set_config('t10.err', '', false)"
        ))
        .unwrap();
        let (before, c0) = (merges(), crate::insert_merge::counters());
        Spi::run("SET bitbm25.test_error_in_cleanup = 'lf_b'").unwrap();
        Spi::run("DO $$ BEGIN INSERT INTO lf (body) SELECT 'common w' || (i % 7) || ' ' || bitbm25.test_entropy_text(i, 200) FROM generate_series(1, 4000) i; EXCEPTION WHEN OTHERS THEN PERFORM set_config('t10.err', SQLERRM, false); END $$").unwrap();
        Spi::run("RESET bitbm25.test_error_in_cleanup").unwrap();
        let err = Spi::get_one::<String>("SELECT current_setting('t10.err')").unwrap().unwrap();
        assert!(err.contains("lf_b"), "the statement failed in the second index's cleanup: {err:?}");
        let (after, c1) = (merges(), crate::insert_merge::counters());
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges, after.errored - before.errored), (2, 1, 1), "{after:?}");
        assert_eq!(c1.release_deferred, c0.release_deferred, "nothing outstanding");
        let counts = ["lf_a", "lf_b", "lf_c"].map(segment_count);
        assert!(counts[0] < counts[1] && counts[1] == counts[2], "the first merged and stays merged, the second did not: {counts:?}");
        assert_eq!(all_in_flight("lf_a"), vec![], "nothing of the merge is left in flight");
        for index in ["lf_a", "lf_b"] {
            assert_eq!(twin_rows(index, "lf_c", &Q), "ok", "{index} after the failure");
            assert_eq!(twin_bits(index, "lf_c", &Q), "ok", "{index} after the failure");
        }
        // what a dead owner left in flight is freed by the next reclaim: none of it is the merge's
        Spi::run("SELECT bitbm25.test_reclaim_in_flight('lf_a'::regclass)").unwrap();
        for index in ["lf_a", "lf_b", "lf_c"] {
            Spi::run(&format!("SELECT bitbm25.verify('{index}'::regclass)")).unwrap();
        }
        let was = merges();
        common("lf", 100_000, 4_000, 200);
        let now = merges();
        assert_eq!((now.attempts - was.attempts, now.errored - was.errored), (2, 0), "{now:?}");
        for index in ["lf_a", "lf_b"] {
            assert_eq!(twin_rows(index, "lf_c", &Q), "ok", "{index} after another statement");
            assert_eq!(twin_bits(index, "lf_c", &Q), "ok", "{index} after another statement");
        }
    }
}
