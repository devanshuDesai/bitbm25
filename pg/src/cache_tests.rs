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

    /// The cache's stamp names `fsync` (decision 24, review I1): with it on, a cache file is as
    /// durable as Postgres's own files and the cache outlives a restart; with it off, nothing was
    /// synced, so the stamp names the server's start too and every start of the server (the only
    /// way past an OS crash) wipes the cache; turning `fsync` either way wipes it. Only the stamp
    /// is computed here: a check of the stamp file under a changed `fsync` would wipe the cache of
    /// every test running beside this one.
    #[pg_test]
    fn stamp_names_the_fsync_setting() {
        let on = {
            let _fsync = Fsync::set(true);
            crate::cache::current_stamp()
        };
        let off = {
            let _fsync = Fsync::set(false);
            crate::cache::current_stamp()
        };
        // SAFETY: a plain read of the postmaster's start time.
        let start = unsafe { pg_sys::PgStartTime };
        assert!(on.starts_with("system ") && on.contains(" timeline "), "{on:?}");
        assert!(on.ends_with(" fsync on\n"), "fsync = on: {on:?}");
        assert!(off.ends_with(&format!(" fsync off start {start}\n")), "fsync = off: {off:?}");
    }

    /// The cache's sync and WAL-flush requests while `f` runs: [syncs asked of `pg_fsync`, those
    /// while this backend held a structure lock, WAL flushes, those under a structure lock].
    /// Counted whatever `fsync` says, at the one place a cache file or directory is synced; a sync
    /// anywhere else is caught by `cache::tests::one_sync_primitive`.
    fn requests(f: impl FnOnce()) -> [u64; 4] {
        use crate::cache::{SYNC_REQUESTS, SYNC_REQUESTS_LOCKED, WAL_FLUSHES, WAL_FLUSHES_LOCKED};
        let read = || [SYNC_REQUESTS.load(Relaxed), SYNC_REQUESTS_LOCKED.load(Relaxed), WAL_FLUSHES.load(Relaxed), WAL_FLUSHES_LOCKED.load(Relaxed)];
        let a = read();
        f();
        let b = read();
        [b[0] - a[0], b[1] - a[1], b[2] - a[2], b[3] - a[3]]
    }

    fn flushing_insert_into(table: &str, id: i32) {
        Spi::run(&format!("INSERT INTO {table} VALUES ({id}, 'flushed w1 ' || repeat('pad ', 35000))")).unwrap();
    }

    /// Flushes `index`'s pending list as an insert does.
    fn flush(index: &str) {
        let rel = open_named(index);
        let guard = crate::page::manifest::structure_lock(&rel, true).expect("waited for");
        crate::pending::flush_all(&rel, &guard);
    }

    /// Whether a cleanup of `index` merged (its segment count fell).
    fn cleanup_merged(index: &str) -> bool {
        let before = manifest_of(index).segments.len();
        cleanup(index);
        manifest_of(index).segments.len() < before
    }

    /// Small segments added to `table` (`index`), each flushed, until a cleanup merges; the
    /// requests of that cleanup (merges only: nothing is pending).
    fn merge_requests(table: &str, index: &str) -> [u64; 4] {
        for k in 0..8 {
            Spi::run(&format!("INSERT INTO {table} SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            flush(index);
            let mut merged = false;
            let r = requests(|| merged = cleanup_merged(index));
            if merged {
                return r;
            }
        }
        panic!("no cleanup of {index} merged");
    }

    /// Where each publisher syncs its cache file and flushes WAL (review I2, I3, M7; F6): a file is
    /// synced before the structure lock wherever its bytes exist before it (a build's, a merge's),
    /// and the WAL that made its chain id durable is flushed once per publication before it is
    /// renamed into place. A flush's bytes exist only under the lock (its pending list is claimed
    /// there), so its file is synced there; one WAL flush serves all of a `partition_by` flush's
    /// ranges, and all of a build's segments. The directory is synced by CREATE INDEX alone, once,
    /// after the lock: elsewhere a lost entry costs one segment's rebuild. A file a query builds: the
    /// file, no WAL flush.
    #[pg_test]
    fn cache_file_sync_requests() {
        t_table();
        crate::view::forget(&open_named("t_idx"));
        std::fs::remove_file(file_of(0)).unwrap();
        assert_eq!(requests(|| drop(analyze(TOP))), [1, 0, 0, 0], "a query's build: the file");
        assert_eq!(requests(|| flushing_insert(90_001)), [1, 1, 1, 1], "a flush: its file synced under the lock, one WAL flush");
        let r = merge_requests("t", "t_idx");
        assert_eq!((r[1], r[3]), (0, 0), "a merge syncs and flushes WAL before the structure lock: {r:?}");
        assert!(r[2] >= 1 && r[0] == r[2], "each merge: its file, one WAL flush: {r:?}");
        let r = requests(|| Spi::run("CREATE INDEX t_idx2 ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', target_segment_count = 3)").unwrap());
        let segs = manifest_of("t_idx2").segments.len() as u64;
        assert!(segs >= 2, "the build published {segs} segments");
        assert_eq!(r, [segs + 1, 0, 1, 0], "a build of {segs} segments: each file synced and one WAL flush before the lock, one directory sync after");

        // a partition_by flush over three ranges: one WAL flush
        Spi::run(
            "CREATE TABLE fr (id int, tenant int, body text);
             INSERT INTO fr SELECT i, i % 64, 'w' || i % 300 || ' w' || i * 7 % 300 FROM generate_series(1, 6400) i;
             CREATE INDEX fr_idx ON fr USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4);
             INSERT INTO fr SELECT i, i % 48, 'w' || i % 300 FROM generate_series(10001, 11000) i",
        )
        .unwrap();
        let before = manifest_of("fr_idx").segments.len();
        let r = requests(|| flush("fr_idx"));
        assert_eq!(manifest_of("fr_idx").segments.len(), before + 3, "the flush wrote one segment per range");
        assert_eq!(r, [3, 3, 1, 1], "a flush of three ranges: three files, one WAL flush");
    }

    /// A VACUUM asks for one WAL flush for each segment it writes, and none where it writes none:
    /// its bulk delete's flush of the pending rows is one; dropping a segment with no row left takes
    /// no chain id a file could bear, so it asks for nothing (F6).
    #[pg_test]
    fn vacuum_flushes_wal_once_for_each_segment_it_writes() {
        use crate::test_helpers::bulk_delete;
        t_table();
        flushing_insert(90_001);
        Spi::run("INSERT INTO t SELECT g, 'w1 pending' FROM generate_series(1, 50) g").unwrap();
        let ids: Vec<i64> = Spi::connect(|c| c.select("SELECT ((ctid::text::point)[0]::bigint << 16) | (ctid::text::point)[1]::bigint FROM t WHERE id = 90001", None, &[]).unwrap().map(|r| r.get::<i64>(1).unwrap().unwrap()).collect());
        let before = manifest_of("t_idx").segments.len();
        let r = requests(|| drop(bulk_delete("t_idx", &ids.iter().map(|&i| i as u64).collect())));
        let m = manifest_of("t_idx");
        assert_eq!(m.segments.len(), before + 1, "the bulk delete flushed the pending rows");
        assert_eq!(r, [1, 1, 1, 1], "one segment written: one file, one WAL flush");
        let dead = m.segments.iter().filter(|e| e.excluded == e.rows).count();
        assert_eq!(dead, 1, "the segment of row 90001 has no row left");
        // the cleanup drops it, and may merge the others
        let ids_before: Vec<u64> = m.segments.iter().map(|e| e.chain.chain_id).collect();
        let r = requests(|| cleanup("t_idx"));
        let after = manifest_of("t_idx");
        let written = after.segments.iter().filter(|e| !ids_before.contains(&e.chain.chain_id)).count() as u64;
        assert!(after.segments.iter().all(|e| e.excluded < e.rows), "the dead segment is gone");
        assert_eq!((r[0], r[2]), (written, written), "{written} segments written by the cleanup's merges: {r:?}");
        // a VACUUM that flushes pending rows and merges: two segments written, two files, two flushes
        for k in 0..8 {
            Spi::run(&format!("INSERT INTO t SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            let before = manifest_of("t_idx").segments.len();
            let r = requests(|| cleanup("t_idx"));
            if manifest_of("t_idx").segments.len() < before + 1 {
                assert_eq!(r, [2, 1, 2, 1], "a flush, under the lock, and a merge, before it");
                return;
            }
        }
        panic!("no cleanup merged");
    }

    /// The WAL flush before a file's rename waits for the chain ids' allocation and nothing after
    /// it (F6): once that is durable, whoever flushed it, a flush asked for returns at once and
    /// leaves the WAL written since to the WAL writer or a commit.
    #[pg_test]
    fn wal_flush_covers_the_chain_ids_alone() {
        // SAFETY: plain reads of the WAL flush position and of this backend's last record's end.
        let flushed = || unsafe { pg_sys::GetFlushRecPtr(std::ptr::null_mut()) };
        let written = || unsafe { pg_sys::XactLastRecEnd };
        t_table();
        let rel = open_named("t_idx");
        let next = meta_of("t_idx").next_chain_id;
        let (ids, taken) = crate::page::meta::new_chain_ids(&rel, 3);
        assert_eq!((ids, meta_of("t_idx").next_chain_id), (next..next + 3, next + 3), "three ids in one update");
        let allocated = written();
        crate::cache::flush_wal(&rel, taken);
        assert!(flushed() >= allocated, "the allocation is durable");
        // the WAL writer may pass what is written here before it is looked at, so a few tries
        let alone = (0..20).any(|i| {
            Spi::run(&format!("INSERT INTO t VALUES ({i}, 'later')")).unwrap();
            let end = written();
            crate::cache::flush_wal(&rel, taken);
            flushed() < end
        });
        assert!(alone, "a flush of ids already durable waited for WAL written after them");
    }

    /// Unlogged and temporary indexes are not crash-safe, so their cache files are never synced and
    /// no WAL is flushed for them (review M6): not by a build, a flush, a merge or a query's build.
    #[pg_test]
    fn unlogged_and_temp_cache_files_are_not_synced() {
        for (kind, table) in [("UNLOGGED", "ut"), ("TEMP", "tt")] {
            let r = requests(|| {
                Spi::run(&format!(
                    "CREATE {kind} TABLE {table} (id int, body text);
                     INSERT INTO {table} SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 2000) g;
                     CREATE INDEX {table}_idx ON {table} USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072)"
                ))
                .unwrap();
                flushing_insert_into(table, 90_001);
            });
            assert_eq!(r, [0, 0, 0, 0], "{kind}: a build and a flush");
            assert_eq!(manifest_of(&format!("{table}_idx")).segments.len(), 2, "{kind}: the insert flushed");
            assert_eq!(merge_requests(table, &format!("{table}_idx")), [0, 0, 0, 0], "{kind}: a merge");
            let rel = open_named(&format!("{table}_idx"));
            let m = manifest_of(&format!("{table}_idx"));
            let file = crate::cache::segment_path(&rel, meta_of(&format!("{table}_idx")).incarnation, &m.segments[0]);
            crate::view::forget(&rel);
            let _ = std::fs::remove_file(&file);
            let r = requests(|| {
                Spi::get_one::<i64>(&format!("SELECT count(*) FROM {table} WHERE body ==> 'w1'")).unwrap();
            });
            assert_eq!(r, [0, 0, 0, 0], "{kind}: a query's build");
            assert!(file.exists(), "{kind}: the query built the file");
        }
    }

    /// Makes this backend's publishers write one byte wrong into their cache files while alive.
    struct Mangle;
    impl Mangle {
        fn on() -> Mangle {
            crate::cache::MANGLE.store(true, Relaxed);
            Mangle
        }
    }
    impl Drop for Mangle {
        fn drop(&mut self) {
            crate::cache::MANGLE.store(false, Relaxed);
        }
    }

    /// A publisher's file whose bytes differ from its chain's is never installed (review M8): a
    /// flush's (written from memory) and a build's (copied from a file) are CRC-checked against
    /// the chain before they are renamed into place; the first query builds the file instead.
    #[pg_test]
    fn seeds_are_crc_checked() {
        t_table();
        analyze(TOP);
        let before = manifest_of("t_idx").segments.len();
        {
            let _mangle = Mangle::on();
            flushing_insert(90_001);
        }
        assert_eq!(manifest_of("t_idx").segments.len(), before + 1, "the insert flushed");
        assert!(!file_of(before).exists(), "a flush's damaged file was not installed");
        crate::view::forget(&open_named("t_idx"));
        let (_, built, text) = counted(|| analyze(TOP));
        assert_eq!(built, 1, "the first query built it: {text}");

        {
            let _mangle = Mangle::on();
            Spi::run("CREATE INDEX t_idx2 ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')").unwrap();
        }
        let rel = open_named("t_idx2");
        let m = manifest_of("t_idx2");
        let file = crate::cache::segment_path(&rel, meta_of("t_idx2").incarnation, &m.segments[0]);
        assert!(!file.exists(), "a build's damaged file was not installed: {}", file.display());
    }

    /// A sweep removes temporary files left by processes started before the server (review M9): a
    /// crash-restart or a server restart reuses process ids, so a running pid alone doesn't say the
    /// file is someone's. One of this backend, named with its own start, is kept.
    #[pg_test]
    fn sweep_removes_temporaries_from_before_the_server_started() {
        t_table();
        analyze(TOP);
        let rel = open_named("t_idx");
        let dir = crate::cache::index_dir(&rel, meta_of("t_idx").incarnation);
        // SAFETY: plain reads of this backend's start.
        let start = unsafe { pg_sys::MyStartTimestamp };
        let pid = std::process::id();
        let stale = dir.join(format!("7.seg.tmp.{pid}.0.00000000"));
        let live = dir.join(format!("8.seg.tmp.{pid}.{start}.00000000"));
        std::fs::write(&stale, b"x").unwrap();
        std::fs::write(&live, b"x").unwrap();
        Spi::run("SELECT bitbm25.test_sweep('t_idx'::regclass)").unwrap();
        assert!(!stale.exists(), "a temporary file from before the server started was swept");
        assert!(live.exists(), "this backend's own temporary file was kept");
        std::fs::remove_file(&live).unwrap();
    }

    /// `bitbm25.backend_flushes()` counts this backend's flushes (review M11): read in the
    /// transaction of an INSERT, it says exactly whether that INSERT flushed.
    #[pg_test]
    fn backend_flushes_counts_this_backends_flushes() {
        t_table();
        let n = || Spi::get_one::<i64>("SELECT bitbm25.backend_flushes()").unwrap().unwrap();
        let a = n();
        flushing_insert(90_001);
        assert_eq!(n(), a + 1, "a flushing insert flushed once");
        Spi::run("INSERT INTO t VALUES (1, 'small')").unwrap();
        assert_eq!(n(), a + 1, "a small insert didn't flush");
        flush("t_idx");
        assert_eq!(n(), a + 2, "and an explicit flush of the small row counts too");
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
