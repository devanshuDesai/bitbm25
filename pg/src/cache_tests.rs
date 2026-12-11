//! Tests of how cache files are written (lead decision 24, D3): synced through Postgres's own
//! primitives, so `fsync = off` issues no flush; and written by the publisher (a flush, a VACUUM
//! merge, a build) before the segment is visible, so no first query builds one. The races between
//! backends (one builder per file, its waiters, a cancelled builder) are in t/047_cache_files.pl.

#[pgrx::pg_schema]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use pgrx::prelude::*;

    use crate::testing::{manifest_of, meta_of, open_named};

    /// VACUUM's index cleanup of `index` (flush, merges, recycling), as VACUUM calls it: a pg_test
    /// runs in one transaction, where VACUUM can't.
    fn cleanup(index: &str) {
        let rel = open_named(index);
        let mut info = pg_sys::IndexVacuumInfo { index: rel.as_ptr(), ..Default::default() };
        // SAFETY: the arguments VACUUM passes: the open index, no earlier result.
        unsafe { crate::vacuum::cleanup(&mut info, std::ptr::null_mut()) };
    }

    const TOP: &str = "SELECT id FROM t WHERE body ==> 'w1 OR flushed' ORDER BY bitbm25.score(ctid) DESC LIMIT 10";

    /// t(id, body): 2,000 rows, an index that flushes at 128 kB of pending text.
    fn t_table() {
        Spi::run(
            "CREATE TABLE t (id int, body text);
             INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 2000) g;
             CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072); ANALYZE t",
        )
        .unwrap();
    }

    /// One INSERT whose 140 kB text passes the flush threshold: the insert flushes.
    fn flushing_insert(id: i32) {
        Spi::run(&format!("INSERT INTO t VALUES ({id}, 'flushed w1 ' || repeat('pad ', 35000))")).unwrap();
    }

    fn analyze(sql: &str) -> String {
        Spi::connect(|c| c.select(&format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {sql}"), None, &[]).unwrap().map(|r| r.get::<String>(1).unwrap().unwrap()).collect::<Vec<_>>().join("\n"))
    }

    fn property(text: &str, label: &str) -> Option<i64> {
        text.lines().find_map(|l| l.trim().strip_prefix(&format!("{label}: "))?.parse().ok())
    }

    /// The cache file of the index's segment `i` (manifest order).
    fn file_of(i: usize) -> std::path::PathBuf {
        let m = manifest_of("t_idx");
        crate::cache::segment_path(&open_named("t_idx"), meta_of("t_idx").incarnation, &m.segments[i])
    }

    /// This backend's cache files mapped and built while `f` runs (planning included, which maps
    /// segments for its statistics), and `f`'s EXPLAIN text.
    fn counted(f: impl FnOnce() -> String) -> (u64, u64, String) {
        let (m0, b0) = crate::cache::files();
        let text = f();
        let (m1, b1) = crate::cache::files();
        (m1 - m0, b1 - b0, text)
    }

    /// Restores this backend's `fsync` (a PGC_SIGHUP setting the test changes in this backend only).
    struct Fsync(bool);
    impl Fsync {
        fn set(on: bool) -> Fsync {
            // SAFETY: this backend's copy of the setting, read by `pg_fsync`.
            unsafe {
                let was = pg_sys::enableFsync;
                pg_sys::enableFsync = on;
                Fsync(was)
            }
        }
    }
    impl Drop for Fsync {
        fn drop(&mut self) {
            // SAFETY: as in `set`.
            unsafe { pg_sys::enableFsync = self.0 };
        }
    }

    /// With `fsync = off` no cache file write asks the device for a flush, as Postgres's own files
    /// don't (`pg_fsync` returns at once, fd.c): neither a build of a missing file nor a flush's
    /// file. With `fsync = on` both do.
    #[pg_test]
    fn cache_file_syncs_follow_fsync() {
        t_table();
        let rel = open_named("t_idx");
        let rebuild = || {
            crate::view::forget(&rel);
            std::fs::remove_file(file_of(0)).unwrap();
            counted(|| analyze(TOP))
        };
        let syncs = || crate::cache::SYNCS.load(Relaxed);
        for on in [false, true] {
            let _fsync = Fsync::set(on);
            let before = syncs();
            let (_, built, text) = rebuild();
            assert_eq!(built, 1, "a missing file was built: {text}");
            flushing_insert(if on { 90_002 } else { 90_001 });
            if on {
                assert!(syncs() > before, "fsync = on: the cache files were synced");
            } else {
                assert_eq!(syncs(), before, "fsync = off: no flush was asked for");
            }
        }
    }

    /// A flush writes its segment's cache file before publishing it: a backend that never read the
    /// index (`forget`) maps it, and builds nothing.
    #[pg_test]
    fn flush_writes_its_cache_file() {
        t_table();
        analyze(TOP);
        let before = manifest_of("t_idx").segments.len();
        flushing_insert(90_001);
        let m = manifest_of("t_idx");
        assert_eq!(m.segments.len(), before + 1, "the insert flushed");
        assert!(file_of(before).exists(), "the flush wrote the new segment's cache file");
        crate::view::forget(&open_named("t_idx"));
        let (mapped, built, text) = counted(|| analyze(TOP));
        assert_eq!(built, 0, "no cache file was built: {text}");
        assert_eq!(property(&text, "Cache Files Built"), Some(0), "{text}");
        assert!(mapped >= m.segments.len() as u64, "every segment's file was mapped ({mapped}): {text}");
    }

    /// A VACUUM merge writes its output's cache file before publishing it (a merge streams its
    /// output into pages; the file is written beside them), as its flush writes the flushed
    /// segment's: the VACUUM's own views, which map every segment between merges, build nothing.
    #[pg_test]
    fn merge_writes_its_cache_file() {
        t_table();
        analyze(TOP);
        // small segments after the build's until a cleanup merges some
        let mut merged = false;
        for k in 0..6 {
            Spi::run(&format!("INSERT INTO t SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            let before = manifest_of("t_idx").segments.len();
            let (_, built, _) = counted(|| {
                cleanup("t_idx");
                String::new()
            });
            assert_eq!(built, 0, "round {k}: the VACUUM built a cache file (its flush's or its merge's was not written by them)");
            if manifest_of("t_idx").segments.len() < before + 1 {
                merged = true;
                break;
            }
        }
        assert!(merged, "no cleanup merged");
        let m = manifest_of("t_idx");
        for i in 0..m.segments.len() {
            assert!(file_of(i).exists(), "segment {i}'s cache file was written by its publisher");
        }
        crate::view::forget(&open_named("t_idx"));
        let (mapped, built, text) = counted(|| analyze(TOP));
        assert_eq!(built, 0, "no cache file was built: {text}");
        assert_eq!(property(&text, "Cache Files Built"), Some(0), "{text}");
        assert!(mapped >= m.segments.len() as u64, "every segment's file was mapped ({mapped}): {text}");
    }
}
