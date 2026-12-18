//! Tests of write-path Task 10: the inserter's merge (`merge_on_insert`), one attempt per index
//! per statement that flushed, and its public counters (`backend_merges`, `segment_count`).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    use crate::test_helpers::twin_bits;
    use crate::testing::manifest_of;

    /// Flushes at 128 KiB (the option's least value), so a statement of a few hundred kilobytes
    /// flushes more than once.
    const SMALL: &str = "max_mutable_segment_size = 131072";

    /// This backend's `backend_merges()` row, by column name.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    struct Merges {
        attempts: i64,
        merges: i64,
        no_run: i64,
        deferred_planning: i64,
        skipped_busy: i64,
        output_over_cap: i64,
        interrupted: i64,
        publish_busy: i64,
        refused: i64,
        errored: i64,
    }

    fn merges() -> Merges {
        Spi::connect(|c| {
            let r = c.select("SELECT attempts, merges, no_run, deferred_planning, skipped_busy, output_over_cap, interrupted, publish_busy, refused, errored FROM bitbm25.backend_merges()", None, &[]).unwrap().first();
            let g = |i: usize| r.get::<i64>(i).unwrap().unwrap();
            Merges { attempts: g(1), merges: g(2), no_run: g(3), deferred_planning: g(4), skipped_busy: g(5), output_over_cap: g(6), interrupted: g(7), publish_busy: g(8), refused: g(9), errored: g(10) }
        })
    }

    fn flushes() -> i64 {
        Spi::get_one::<i64>("SELECT bitbm25.backend_flushes()").unwrap().unwrap()
    }

    /// `rows` rows of `bytes` bytes of words that hardly repeat, from seed `from`.
    fn insert(table: &str, from: i64, rows: i64, bytes: i64) {
        Spi::run(&format!("INSERT INTO {table} (body) SELECT bitbm25.test_entropy_text(i, {bytes}) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
    }

    fn table(t: &str, with: &str) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH ({with})")).unwrap();
    }

    /// The option is off unless set, also for an index with no reloptions at all (rd_options NULL),
    /// and it changes with no rebuild.
    #[pg_test]
    fn merge_option_default_without_reloptions() {
        Spi::run("CREATE TABLE mo (id serial, body text); CREATE INDEX mo_idx ON mo USING bitbm25 (body)").unwrap();
        let on = || crate::options::merge_on_insert(&crate::testing::open_named("mo_idx"));
        assert!(!on(), "off with no reloptions");
        Spi::run("ALTER INDEX mo_idx SET (merge_on_insert = true)").unwrap();
        assert!(on(), "set with no rebuild");
        Spi::run("ALTER INDEX mo_idx RESET (merge_on_insert)").unwrap();
        assert!(!on());
    }

    /// `segment_count` is the manifest's count.
    #[pg_test]
    fn segment_count_reads_manifest() {
        table("sc", "max_mutable_segment_size = 67108864");
        for s in 0..3 {
            insert("sc", s * 100, 100, 64);
            crate::test_helpers::flush_all("sc_idx");
            let n = Spi::get_one::<i64>("SELECT bitbm25.segment_count('sc_idx'::regclass)").unwrap().unwrap();
            assert_eq!(n as usize, manifest_of("sc_idx").segments.len());
            assert_eq!(n, s + 1);
        }
    }

    /// With the option off, a flushing statement makes no attempt; on, it makes one.
    #[pg_test]
    fn insert_merge_off() {
        table("mf", SMALL);
        let (before, f) = (merges(), flushes());
        insert("mf", 0, 2000, 200);
        assert!(flushes() > f, "the statement flushed");
        assert_eq!(merges().attempts, before.attempts, "off: no attempt");
        Spi::run("ALTER INDEX mf_idx SET (merge_on_insert = true)").unwrap();
        let (before, f) = (merges(), flushes());
        insert("mf", 2000, 2000, 200);
        assert!(flushes() > f);
        assert_eq!(merges().attempts, before.attempts + 1, "on: one attempt");
    }

    /// A statement that doesn't flush makes no attempt; one that does makes one.
    #[pg_test]
    fn no_flush_no_merge() {
        table("nf", &format!("{SMALL}, merge_on_insert = true"));
        let (before, f) = (merges(), flushes());
        insert("nf", 0, 10, 50);
        assert_eq!(flushes(), f, "no flush");
        assert_eq!(merges(), before, "no attempt");
        insert("nf", 10, 2000, 200);
        assert!(flushes() > f);
        assert_eq!(merges().attempts, before.attempts + 1);
    }

    /// One statement that flushes several times merges once, and answers as a merge-off index
    /// on the same table does, bit for bit.
    #[pg_test]
    fn insert_merge_once_per_statement() {
        Spi::run(&format!("CREATE TABLE os (id serial, body text); CREATE INDEX os_on ON os USING bitbm25 (body) WITH ({SMALL}, merge_on_insert = true); CREATE INDEX os_off ON os USING bitbm25 (body) WITH ({SMALL})")).unwrap();
        let (before, f) = (merges(), flushes());
        insert("os", 0, 4000, 200);
        assert!(flushes() - f >= 4, "both indexes flushed at least twice: {}", flushes() - f);
        let after = merges();
        assert_eq!((after.attempts - before.attempts, after.merges - before.merges), (1, 1), "{after:?}");
        assert!(manifest_of("os_on").segments.len() < manifest_of("os_off").segments.len());
        let qs: Vec<String> = (0..20).map(|i| crate::testing::entropy_text(i * 37, 24)).collect();
        let qs: Vec<&str> = qs.iter().map(String::as_str).collect();
        assert_eq!(twin_bits("os_on", "os_off", &qs), "ok");
    }

    /// The counters' identity: `attempts` is the sum of the nine outcomes.
    #[pg_test]
    fn counters_invariant() {
        table("ci", &format!("{SMALL}, merge_on_insert = true"));
        for s in 0..4 {
            insert("ci", s * 2000, 2000, 200);
        }
        let m = merges();
        assert!(m.attempts >= 4, "{m:?}");
        assert_eq!(m.attempts, m.merges + m.no_run + m.deferred_planning + m.skipped_busy + m.output_over_cap + m.interrupted + m.publish_busy + m.refused + m.errored, "{m:?}");
    }
}
