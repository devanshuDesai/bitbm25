//! Tests of the attempt's pruned credit (write-path Task 10, RC-I11, I9): planning prunes the
//! backend's slots of segments no manifest holds any more, then tells the attempt's heap scope what
//! that freed of what was live before the attempt, so the scope's base drops by it and the attempt
//! isn't credited for caches it merely found and freed. A backend with obsolete slots reports the
//! same peak as one without; with `bitbm25.test_skip_pruned_credit` it reports a lower one, the
//! control that shows a missing credit is seen. (t/052 runs the case across two sessions: a second
//! session merges the segments away.)

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::test_helpers::flush_all;
    use crate::testing::open_named;

    /// Segments per fixture, and the jsonb paths the index is widened by first: a segment's header
    /// carries a field and columns for each path, so the slots a few segments leave retain enough
    /// (a few megabytes) for a difference of that size to show above the attempt's noise.
    const SEGMENTS: i64 = 12;
    const PATHS: i32 = 120;

    /// Table `t` on a widened index: `n` flushed segments of 40 rows of 512 bytes of words that
    /// hardly repeat.
    fn staged(t: &str, n: i64) -> pgrx::PgRelation {
        let index = format!("{t}_idx");
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, doc jsonb); CREATE INDEX {index} ON {t} USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        Spi::run(&format!("SELECT bitbm25.test_widen_paths('{index}'::regclass, {PATHS})")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body, doc) SELECT bitbm25.test_entropy_text(i, 512), '{{}}' FROM generate_series({}, {}) i", s * 40, s * 40 + 39)).unwrap();
            flush_all(&index);
        }
        open_named(&index)
    }

    /// The metadata bytes this backend's slots of `index` retain (`measure_mappings`).
    fn metadata_bytes(index: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT metadata_bytes FROM bitbm25.measure_mappings('{index}'::regclass)")).unwrap().unwrap()
    }

    /// `staged`, every segment mapped in this backend by a query, then obsolete (their slots under
    /// chain ids the manifest doesn't hold). The index, and the bytes the slots retain.
    fn obsolete(t: &str, n: i64) -> (pgrx::PgRelation, i64) {
        let rel = staged(t, n);
        let index = format!("{t}_idx");
        Spi::run(&format!("SELECT bitbm25.test_search('{index}'::regclass, 'x', 1)")).unwrap();
        let m = metadata_bytes(&index);
        let moved = Spi::get_one::<i64>(&format!("SELECT bitbm25.test_obsolete_slots('{index}'::regclass)")).unwrap().unwrap();
        assert_eq!(moved, n, "every segment this backend mapped is now obsolete");
        assert_eq!(metadata_bytes(&index), m, "the slots are the same, under other keys");
        (rel, m)
    }

    /// Planning's pruning tells the attempt once what it freed: about what the obsolete slots
    /// retain; and nothing in a backend that holds none.
    #[pg_test]
    fn pruned_reports_what_pruning_freed() {
        let (rel, m) = obsolete("pr1", SEGMENTS);
        assert!(m > 0, "the fixture's slots retain something");
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        assert_eq!(r.pruned_calls, 1, "once");
        assert!(r.pruned >= m * 9 / 10 && r.pruned <= m * 11 / 10 + 1024, "pruning freed {} bytes of the slots' {m}", r.pruned);
        assert_eq!(metadata_bytes("pr1_idx"), 0, "and the slots are gone");
        // a backend that holds none: nothing freed
        crate::insert_merge::attempt(&staged("pr2", SEGMENTS));
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.pruned_calls), ("merged", 1), "{r:?}");
        assert!(r.pruned < 1024, "no obsolete slot: pruning freed {}", r.pruned);
    }

    /// The same attempt over two identical indexes, the second holding obsolete slots of `m` bytes
    /// only when asked: the peak is the same (within 1%), and with the credit skipped it is lower by
    /// about `m`, so the comparison can see a missing credit.
    #[pg_test]
    fn pruned_credit_keeps_the_peak() {
        let peak = |rel: &pgrx::PgRelation| {
            crate::insert_merge::attempt(rel);
            let r = crate::insert_merge::last();
            assert_eq!(r.outcome, "merged", "{r:?}");
            r.heap_peak
        };
        // a first attempt warms what a backend keeps for good (its caches, its hash tables)
        peak(&staged("pkw", SEGMENTS));
        let baseline = peak(&staged("pk0", SEGMENTS));
        let (with, m) = obsolete("pk1", SEGMENTS);
        let credited = peak(&with);
        Spi::run("SET bitbm25.test_skip_pruned_credit = on").unwrap();
        let (without, m2) = obsolete("pk2", SEGMENTS);
        let skipped = peak(&without);
        Spi::run("RESET bitbm25.test_skip_pruned_credit").unwrap();
        let numbers = format!("fresh {baseline}, credited {credited}, skipped {skipped}; the slots retain {m} and {m2}");
        assert!(m >= 1 << 20 && m2 >= 1 << 20, "the slots retain enough to see: {numbers}");
        assert!((credited - baseline).abs() <= baseline / 100, "credited: peak within 1% of a fresh backend's: {numbers}");
        assert!(baseline - skipped >= m2 * 9 / 10, "skipped: peak lower than a fresh backend's by at least 0.9 x the slots: {numbers}");
    }
}
