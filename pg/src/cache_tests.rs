//! Tests of how cache files are written (lead decision 24, D3): synced through Postgres's own
//! primitives, so `fsync = off` issues no flush; and written by the publisher (a flush, a VACUUM
//! merge, a build) before the segment is visible, so no first query builds one. The races between
//! backends (one builder per file, its waiters, a cancelled builder) are in t/047_cache_files.pl.

#[pgrx::pg_schema]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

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
        swept("t_idx");
    }

    /// Runs this backend's sweep now, so that none runs by itself for a minute: it would remove the
    /// directories other tests rolled back, and sync the one that held them, while a test counts.
    fn swept(index: &str) {
        Spi::run(&format!("SELECT bitbm25.test_sweep('{index}'::regclass)")).unwrap();
    }

    /// One INSERT whose 140 kB text passes the flush threshold: the insert flushes, as the first of
    /// its transaction.
    fn flushing_insert(id: i32) {
        crate::pending::as_a_new_transaction();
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

    /// The cache's sync requests while `f` runs: [syncs asked of `pg_fsync`, those while this backend
    /// held a structure lock]. Counted whatever `fsync` says, at the one place a cache file or
    /// directory is synced; a sync anywhere else is caught by `cache::tests::one_sync_primitive`.
    fn requests(f: impl FnOnce()) -> [u64; 2] {
        use crate::cache::{SYNC_REQUESTS, SYNC_REQUESTS_LOCKED};
        let read = || [SYNC_REQUESTS.load(Relaxed), SYNC_REQUESTS_LOCKED.load(Relaxed)];
        let a = read();
        f();
        let b = read();
        [b[0] - a[0], b[1] - a[1]]
    }

    fn flushing_insert_into(table: &str, id: i32) {
        crate::pending::as_a_new_transaction();
        Spi::run(&format!("INSERT INTO {table} VALUES ({id}, 'flushed w1 ' || repeat('pad ', 35000))")).unwrap();
    }

    /// Flushes `index`'s pending list as a VACUUM does.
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
    fn merge_requests(table: &str, index: &str) -> [u64; 2] {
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

    /// Where each publisher syncs its cache file (review I2, I3, M7; F6): before the structure lock
    /// wherever its bytes exist before it (a build's, a merge's). A flush's bytes exist only under the
    /// lock (its pending list is claimed there), so its file is synced there. The directory is synced
    /// by CREATE INDEX alone, once, after the lock: elsewhere a lost entry costs one segment's rebuild.
    /// A file a query builds: the file.
    #[pg_test]
    fn cache_file_sync_requests() {
        t_table();
        crate::view::forget(&open_named("t_idx"));
        std::fs::remove_file(file_of(0)).unwrap();
        assert_eq!(requests(|| drop(analyze(TOP))), [1, 0], "a query's build: the file");
        assert_eq!(requests(|| flushing_insert(90_001)), [1, 1], "a flush: its file, synced under the lock");
        assert_eq!(merge_requests("t", "t_idx"), [1, 0], "a merge: its file, synced before the lock");
        let r = requests(|| Spi::run("CREATE INDEX t_idx2 ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', target_segment_count = 3)").unwrap());
        let segs = manifest_of("t_idx2").segments.len() as u64;
        assert!(segs >= 2, "the build published {segs} segments");
        assert_eq!(r, [segs + 1, 0], "a build of {segs} segments: each file before the lock, one directory after it");

        // a partition_by flush over three ranges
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
        assert_eq!(r, [3, 3], "a flush of three ranges: three files");
    }

    /// A VACUUM syncs one file for each segment it writes, and nothing where it writes none: its bulk
    /// delete's flush of the pending rows is one; dropping a segment with no row left is none (F6).
    #[pg_test]
    fn vacuum_syncs_one_file_for_each_segment_it_writes() {
        use crate::test_helpers::bulk_delete;
        t_table();
        flushing_insert(90_001);
        Spi::run("INSERT INTO t SELECT g, 'w1 pending' FROM generate_series(1, 50) g").unwrap();
        let ids: Vec<i64> = Spi::connect(|c| c.select("SELECT ((ctid::text::point)[0]::bigint << 16) | (ctid::text::point)[1]::bigint FROM t WHERE id = 90001", None, &[]).unwrap().map(|r| r.get::<i64>(1).unwrap().unwrap()).collect());
        let before = manifest_of("t_idx").segments.len();
        let r = requests(|| drop(bulk_delete("t_idx", &ids.iter().map(|&i| i as u64).collect())));
        let m = manifest_of("t_idx");
        assert_eq!(m.segments.len(), before + 1, "the bulk delete flushed the pending rows");
        assert_eq!(r, [1, 1], "one segment written, one file");
        assert_eq!(m.segments.iter().filter(|e| e.excluded == e.rows).count(), 1, "the segment of row 90001 has no row left");
        let r = requests(|| cleanup("t_idx"));
        let after = manifest_of("t_idx");
        let written = after.segments.iter().filter(|e| m.segments.iter().all(|b| b.chain.chain_id != e.chain.chain_id)).count() as u64;
        assert!(after.segments.iter().all(|e| e.excluded < e.rows), "the cleanup dropped the dead segment");
        assert_eq!(r, [written, 0], "{written} segments written by the cleanup's merges");
        // a VACUUM that flushes pending rows and merges: two segments written, two files
        for k in 0..8 {
            Spi::run(&format!("INSERT INTO t SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            let before = manifest_of("t_idx").segments.len();
            let r = requests(|| cleanup("t_idx"));
            if manifest_of("t_idx").segments.len() < before + 1 {
                assert_eq!(r, [2, 1], "a flush's file, under the lock, and a merge's, before it");
                return;
            }
        }
        panic!("no cleanup merged");
    }

    /// A transaction's first flush writes its segment's cache file; its later ones write and sync
    /// none, and the first search that needs those builds them, as it builds any missing file (F6).
    #[pg_test]
    fn a_statement_that_flushes_often_writes_one_flushs_file() {
        t_table();
        analyze(TOP);
        let before = manifest_of("t_idx").segments.len();
        let flushes = || crate::pending::FLUSHES.load(Relaxed);
        crate::pending::as_a_new_transaction();
        let n = flushes();
        let r = requests(|| Spi::run("INSERT INTO t SELECT g, 'flushed w1 ' || repeat('pad ', 35000) FROM generate_series(90001, 90005) g").unwrap());
        assert_eq!(flushes() - n, 5, "each row flushed");
        assert_eq!(r, [1, 1], "five flushes, one file");
        let there: Vec<bool> = (before..before + 5).map(|i| file_of(i).exists()).collect();
        assert_eq!(there, [true, false, false, false, false], "the first flush's");
        crate::view::forget(&open_named("t_idx"));
        let (_, built, text) = counted(|| analyze(TOP));
        assert_eq!(built, 4, "the first search built the others: {text}");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM t WHERE body ==> 'flushed'").unwrap(), Some(5));
        // the next transaction's first flush writes its own again
        assert_eq!(requests(|| flushing_insert(90_006)), [1, 1]);
        // with merge_on_insert every flush does: the merge at the statement's end maps them, and builds none
        Spi::run("ALTER INDEX t_idx SET (merge_on_insert = true)").unwrap();
        let merges = || Spi::get_one::<i64>("SELECT merges FROM bitbm25.backend_merges()").unwrap().unwrap();
        let (n, m) = (flushes(), merges());
        let r = requests(|| Spi::run("INSERT INTO t SELECT g, 'flushed w1 ' || repeat('pad ', 35000) FROM generate_series(90011, 90015) g").unwrap());
        assert_eq!((flushes() - n, merges() - m), (5, 1), "five flushes, and the merge at the end");
        assert_eq!(r, [6, 5], "a file for each flush, under the lock, and the merge's, before it");
    }

    /// A VACUUM's own flushes write their files, whatever flushed before them in its transaction: the
    /// callbacks of all of a table's indexes run in one. So its bulk deletes, which read each segment
    /// under the structure lock, and its merges build none (F6).
    #[pg_test]
    fn a_vacuum_writes_the_files_of_all_its_flushes() {
        t_table();
        Spi::run("CREATE INDEX t_idx2 ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072)").unwrap();
        flushing_insert(90_001); // (this transaction has flushed)
        Spi::run("INSERT INTO t SELECT g, 'w1 pending' FROM generate_series(1, 50) g").unwrap();
        let all_there = |index: &str| {
            let (rel, incarnation) = (open_named(index), meta_of(index).incarnation);
            manifest_of(index).segments.iter().all(|e| crate::cache::segment_path(&rel, incarnation, e).exists())
        };
        for index in ["t_idx", "t_idx2"] {
            for e in &manifest_of(index).segments {
                drop(crate::cache::ensure(&open_named(index), meta_of(index).incarnation, meta_of(index).blocks, e, crate::cache::Build::Alone).unwrap());
            }
        }
        let (_, built, _) = counted(|| {
            for index in ["t_idx", "t_idx2"] {
                let before = manifest_of(index).segments.len();
                crate::test_helpers::bulk_delete(index, &Default::default());
                assert_eq!(manifest_of(index).segments.len(), before + 1, "{index}: the bulk delete flushed");
                assert!(all_there(index), "{index}: and wrote its file");
            }
            // rows that arrive between the bulk deletes and the cleanups
            Spi::run("INSERT INTO t SELECT g, 'w1 later' FROM generate_series(51, 100) g").unwrap();
            for index in ["t_idx", "t_idx2"] {
                cleanup(index);
                assert_eq!(meta_of(index).pending.rows, 0, "{index}: the cleanup flushed");
                assert!(all_there(index), "{index}: every file is there");
            }
            String::new()
        });
        assert_eq!(built, 0, "the VACUUM built no file from the pages");
    }

    /// Puts another file at the path a publisher is about to clear: `t_idx`'s first segment's, whole
    /// and with a good header, so a reader that met it there would take it.
    fn leave_a_stray(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(file_of(0), path).unwrap();
    }

    /// What a crash that lost a chain id's allocation can leave: a file under the very name the next
    /// segment gets (F6; the module's "Strays"). It is gone before the segment is visible, whether its
    /// publisher then puts a file of its own there or not, and the directory is synced so that it
    /// can't come back, only then.
    #[pg_test]
    fn a_stray_under_a_new_segments_name_is_never_read() {
        t_table();
        analyze(TOP);
        let bytes_of = |i: usize| {
            let m = manifest_of("t_idx");
            (std::fs::read(file_of(i)).ok(), m.segments[i].header_crc)
        };
        let whole = |i: usize| {
            let (bytes, crc) = bytes_of(i);
            crc32fast::hash(&bytes.expect("a cache file")) == crc
        };
        let count = |w: &str| Spi::get_one::<i64>(&format!("SELECT count(*) FROM t WHERE body ==> '{w}'")).unwrap();
        let w1 = count("w1").unwrap();
        // a flush with its file, one whose draft failed, and one that writes none
        for (k, (what, syncs, there)) in [("a flush's own file", 2, true), ("a failed draft", 2, false), ("a second flush", 1, false)].into_iter().enumerate() {
            let i = manifest_of("t_idx").segments.len();
            crate::cache::BEFORE_CLEAR.set(Some(leave_a_stray));
            let _mangle = (k == 1).then(Mangle::on);
            let r = requests(|| match k {
                2 => Spi::run("INSERT INTO t VALUES (90003, 'flushed w1 ' || repeat('pad ', 35000))").unwrap(),
                _ => flushing_insert(90_001 + k as i32),
            });
            drop(_mangle);
            assert_eq!(manifest_of("t_idx").segments.len(), i + 1, "{what}: flushed");
            assert_eq!(r, [syncs, syncs], "{what}: the directory synced after the stray went");
            assert_eq!(file_of(i).exists(), there, "{what}: the stray is gone");
            if there {
                assert!(whole(i), "{what}: the file is the segment's");
            }
            crate::view::forget(&open_named("t_idx"));
            assert_eq!((count("w1"), count("flushed")), (Some(w1 + 1 + k as i64), Some(1 + k as i64)), "{what}");
            assert!(whole(i), "{what}: and so is what a search built");
        }
        // a merge's
        for k in 0..8 {
            Spi::run(&format!("INSERT INTO t SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            flush("t_idx");
            crate::cache::BEFORE_CLEAR.set(Some(leave_a_stray));
            let mut merged = false;
            let r = requests(|| merged = cleanup_merged("t_idx"));
            crate::cache::BEFORE_CLEAR.set(None);
            if merged {
                assert_eq!(r, [2, 1], "a merge: its file before the lock, the directory under it");
                assert!((0..manifest_of("t_idx").segments.len()).all(whole), "every file is its segment's");
                Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
                return;
            }
        }
        panic!("no cleanup merged");
    }

    /// A publisher that can't clear its segment's path publishes nothing: `io-error`, naming the path,
    /// and the index stays as it was. A directory that isn't there is clear.
    #[pg_test]
    fn a_path_that_cant_be_cleared_stops_the_publication() {
        t_table();
        let before = manifest_of("t_idx");
        // (a directory, which no unlink removes)
        crate::cache::BEFORE_CLEAR.set(Some(|p| std::fs::create_dir_all(p).unwrap()));
        crate::pending::as_a_new_transaction();
        let e = crate::diag_tests::tests::fields("INSERT INTO t VALUES (90001, 'flushed w1 ' || repeat('pad ', 35000))");
        assert!(e.iter().any(|f| f.contains("could not clear the cache path of a segment being published in index t_idx")), "{e:?}");
        assert!(e.iter().any(|f| f.contains("remove bitbm25_cache/")), "the detail names the path: {e:?}");
        assert!(e.iter().any(|f| f.contains("permissions")), "{e:?}");
        assert!(e.iter().any(|f| f.contains("error io-error")), "{e:?}");
        assert_eq!(manifest_of("t_idx"), before, "nothing was published");
        let dir = crate::cache::index_dir(&open_named("t_idx"), meta_of("t_idx").incarnation);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(requests(|| flushing_insert(90_002)), [1, 1], "no directory: nothing to clear");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM t WHERE body ==> 'flushed'").unwrap(), Some(1));
    }

    /// An unlink can fail before the system looks the name up, as Linux's does on a read-only mount.
    /// Where nothing is at the path the publication goes on, and where something is it fails (F6).
    #[pg_test]
    fn a_failed_unlink_matters_only_where_something_is() {
        const EROFS: i32 = 30;
        t_table();
        crate::cache::FAIL_UNLINK.set(Some(EROFS));
        flushing_insert(90_001);
        assert_eq!(crate::cache::FAIL_UNLINK.get(), None, "the unlink failed");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM t WHERE body ==> 'flushed'").unwrap(), Some(1), "nothing was there: published");
        let before = manifest_of("t_idx");
        crate::cache::BEFORE_CLEAR.set(Some(leave_a_stray));
        crate::cache::FAIL_UNLINK.set(Some(EROFS));
        crate::pending::as_a_new_transaction();
        let e = crate::diag_tests::tests::fields("INSERT INTO t VALUES (90002, 'flushed w1 ' || repeat('pad ', 35000))");
        assert!(e.iter().any(|f| f.contains("Read-only file system")), "{e:?}");
        assert_eq!(manifest_of("t_idx"), before, "a stray that can't be removed: nothing published");
    }

    /// A file at a listed segment's path that opens but isn't the segment's (another length, or other
    /// rows) is damage: rebuilt from the pages, as one with a bad header is.
    #[pg_test]
    fn a_file_of_another_shape_is_rebuilt() {
        t_table();
        flushing_insert(90_001);
        let good = std::fs::read(file_of(1)).unwrap();
        std::fs::remove_file(file_of(1)).unwrap();
        std::fs::copy(file_of(0), file_of(1)).unwrap();
        crate::view::forget(&open_named("t_idx"));
        let mut n = None;
        let mut r = [0; 2];
        let (_, built, _) = counted(|| {
            r = requests(|| n = Spi::get_one::<i64>("SELECT count(*) FROM t WHERE body ==> 'flushed'").unwrap());
            String::new()
        });
        assert_eq!((n, built), (Some(1), 1), "the other segment's file was not used");
        assert_eq!(r, [2, 0], "the new file synced, then the directory: a crash can't bring the old one back");
        assert!(std::fs::read(file_of(1)).unwrap() == good, "and the segment's own is there again");
    }

    thread_local! {
        /// The directories synced while `synced` runs, each with whether a structure lock was held.
        static SYNCED: std::cell::RefCell<Vec<(std::path::PathBuf, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn synced(f: impl FnOnce()) -> Vec<(std::path::PathBuf, bool)> {
        SYNCED.take();
        crate::cache::BEFORE_DIR_SYNC.set(Some(|d| SYNCED.with(|s| s.borrow_mut().push((d.to_path_buf(), crate::page::manifest::HELD.load(Relaxed) > 0)))));
        f();
        crate::cache::BEFORE_DIR_SYNC.set(None);
        SYNCED.take()
    }

    fn sweep() {
        swept("t_idx");
    }

    /// `t_idx`'s cache directory, and the file of chain `id` there.
    fn dir_and(id: u64) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = crate::cache::index_dir(&open_named("t_idx"), meta_of("t_idx").incarnation);
        let file = dir.join(format!("{id}-00000000.seg"));
        (dir, file)
    }

    /// A sweep removes the unlisted files whose chain id was handed out, and syncs the directory while
    /// it still holds the structure lock, only if something went (F6). It leaves a file whose id is
    /// still to be handed out: the publisher that takes the id removes that one.
    #[pg_test]
    fn a_sweeps_removals_are_durable_under_the_lock() {
        t_table();
        analyze(TOP);
        let next = meta_of("t_idx").next_chain_id;
        let (dir, _) = dir_and(0);
        let at = |id: u64| dir_and(id).1;
        assert!(!synced(sweep).contains(&(dir.clone(), true)), "nothing to remove, nothing synced");
        for id in [0, next - 1, next, next + 7] {
            std::fs::write(at(id), b"x").unwrap();
        }
        let s = synced(sweep);
        assert_eq!([0, next - 1, next, next + 7].map(|id| at(id).exists()), [false, false, true, true]);
        assert_eq!(s.iter().filter(|(d, _)| *d == dir).collect::<Vec<_>>(), [&(dir.clone(), true)], "once, under the lock");
        flushing_insert(90_001);
        sweep();
        assert!(!at(next).exists(), "once the index is past the id, a sweep removes it");
        std::fs::remove_file(at(next + 7)).unwrap();
    }

    /// The files of the segments a VACUUM retired, which the first search after it sweeps away, need no
    /// sync: their chain ids are spent. With a stray among them the directory is synced, once (F6).
    #[pg_test]
    fn a_sweep_after_a_vacuum_syncs_nothing() {
        t_table();
        analyze(TOP);
        let (dir, _) = dir_and(0);
        let retired_files = || {
            let m = manifest_of("t_idx");
            let named: Vec<_> = m.retired.iter().filter_map(|r| r.cache).map(|(id, crc)| dir.join(format!("{id}-{crc:08x}.seg"))).collect();
            named.into_iter().filter(|p| p.exists()).collect::<Vec<_>>()
        };
        let mut rounds = 0;
        for k in 0..16 {
            Spi::run(&format!("INSERT INTO t SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            flush("t_idx");
            let inputs: Vec<_> = (0..manifest_of("t_idx").segments.len()).map(file_of).collect();
            if !cleanup_merged("t_idx") {
                continue;
            }
            let left = retired_files();
            assert!(!left.is_empty() && left.iter().all(|p| inputs.contains(p)), "the merge's inputs' files, retired: {left:?}");
            // the second time with a stray, whose id was handed out and is no segment's
            let stray = dir_and(0).1;
            if rounds == 1 {
                std::fs::write(&stray, b"x").unwrap();
            }
            let s = synced(sweep);
            assert!(retired_files().is_empty() && !stray.exists(), "swept");
            assert_eq!(s.iter().filter(|(d, _)| *d == dir).count(), rounds, "syncs of the directory");
            rounds += 1;
            if rounds == 2 {
                return;
            }
        }
        panic!("{rounds} cleanups merged");
    }

    /// A merge takes its chain id long before it publishes, so the id is past while its segment is
    /// unlisted. A stray of that id that a sweep removes meanwhile is gone from the disk before the
    /// merge can take the structure lock: the merge, which finds nothing at its path, syncs nothing
    /// (F6).
    #[pg_test]
    fn a_sweep_during_a_merge_removes_its_ids_stray_for_good() {
        static SWEPT: AtomicU64 = AtomicU64::new(0);
        t_table();
        for k in 0..8 {
            Spi::run(&format!("INSERT INTO t SELECT g, 'w1 small{k} ' || g FROM generate_series({}, {}) g", 10_000 + k * 100, 10_000 + k * 100 + 49)).unwrap();
            flush("t_idx");
            crate::vacuum::BEFORE_LOCK.set(Some(|| {
                let id = meta_of("t_idx").next_chain_id - 1;
                assert!(manifest_of("t_idx").segments.iter().all(|e| e.chain.chain_id != id), "the merge's id, taken and unlisted");
                let (dir, stray) = dir_and(id);
                std::fs::write(&stray, b"x").unwrap();
                let s = synced(sweep);
                assert!(!stray.exists(), "the sweep removed the stray");
                assert!(s.contains(&(dir, true)), "and synced that before it let the lock go: {s:?}");
                SWEPT.store(id, Relaxed);
            }));
            let mut merged = false;
            let r = requests(|| merged = cleanup_merged("t_idx"));
            crate::vacuum::BEFORE_LOCK.set(None);
            if merged {
                let id = SWEPT.load(Relaxed);
                assert!(manifest_of("t_idx").segments.iter().any(|e| e.chain.chain_id == id), "the merge published chain {id}");
                assert_eq!(r[1], 1, "under the lock: the sweep's directory, and nothing of the merge's: {r:?}");
                Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
                return;
            }
        }
        panic!("no cleanup merged");
    }

    /// A sweep that removes whole directories (other incarnations of the index's, here) syncs the one
    /// that held them, once for them all.
    #[pg_test]
    fn a_swept_directory_is_gone_for_good() {
        t_table();
        analyze(TOP);
        let (dir, _) = dir_and(0);
        let name = dir.file_name().unwrap().to_str().unwrap();
        swept("t_idx"); // (what other tests left)
        let old = [7, 8, 9].map(|k| dir.with_file_name(format!("{}-{k:016x}", name.split_once('-').unwrap().0)));
        for d in &old {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("3-00000000.seg"), b"x").unwrap();
        }
        let s = synced(sweep);
        assert!(old.iter().all(|d| !d.exists()) && dir.exists());
        assert_eq!(s.iter().filter(|(d, _)| d == dir.parent().unwrap()).count(), 1, "{s:?}");
    }

    /// A file damaged past its header, which queries can't see and a VACUUM finds, is removed for good
    /// before a whole one takes its place: were the removal undone by a crash, queries would read the
    /// damage again (F6).
    #[pg_test]
    fn a_damaged_file_cant_come_back() {
        use std::io::{Seek, SeekFrom, Write};
        t_table();
        analyze(TOP);
        crate::view::forget(&open_named("t_idx"));
        let (path, len) = (file_of(0), std::fs::metadata(file_of(0)).unwrap().len());
        // (in place, so that the name keeps its inode: the last bytes are a section's)
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(len - 8)).unwrap();
        f.write_all(b"XXXXXXXX").unwrap();
        drop(f);
        let rel = open_named("t_idx");
        let (incarnation, e) = (meta_of("t_idx").incarnation, manifest_of("t_idx").segments[0].clone());
        let s = synced(|| {
            let v = crate::view::open_verified(&rel, incarnation, &e, crate::cache::Build::Alone, crate::cache::Scope::File, &|| false);
            assert!(matches!(v, crate::cache::Opened::Verified(_)), "rebuilt and verified");
        });
        assert_eq!(s.iter().filter(|(d, _)| *d == path.parent().unwrap()).count(), 1, "the removal was synced: {s:?}");
        assert_eq!(crc32fast::hash(&std::fs::read(&path).unwrap()), e.header_crc, "and the file is whole again");
    }

    /// A cache of another history is wiped and stamped anew in that order on the disk too: the
    /// directory that held it is synced after the removal and before the new cache and its stamp
    /// exist. A cache with the right stamp, or none, asks for no sync.
    #[pg_test]
    fn a_wipe_is_durable_before_the_new_stamp() {
        use std::sync::atomic::AtomicU32;
        static SEEN: AtomicU32 = AtomicU32::new(0);
        let dir = std::path::PathBuf::from(format!("bitbm25_restamp_test_{}", std::process::id()));
        let root = dir.join("cache");
        std::fs::create_dir_all(root.join("1/2")).unwrap();
        std::fs::write(root.join("1/2/3-0.seg"), b"old").unwrap();
        std::fs::write(root.join("STAMP"), "another history\n").unwrap();
        crate::cache::BEFORE_DIR_SYNC.set(Some(|d| {
            assert!(d.exists() && !d.join("cache").exists(), "synced once the old cache is gone, before the new one is made");
            SEEN.fetch_add(1, Relaxed);
        }));
        assert_eq!(requests(|| crate::cache::restamp(&root, "this one\n")), [1, 0]);
        assert_eq!(SEEN.load(Relaxed), 1);
        assert_eq!(std::fs::read_to_string(root.join("STAMP")).unwrap(), "this one\n");
        assert!(!root.join("1").exists(), "the old files are gone");
        assert_eq!(requests(|| crate::cache::restamp(&root, "this one\n")), [0, 0], "the right stamp");
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(requests(|| crate::cache::restamp(&root, "this one\n")), [0, 0], "no cache");
        crate::cache::BEFORE_DIR_SYNC.set(None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Unlogged and temporary indexes are not crash-safe, so their cache files are never synced
    /// (review M6): not by a build, a flush, a merge or a query's build.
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
            assert_eq!(r, [0, 0], "{kind}: a build and a flush");
            assert_eq!(manifest_of(&format!("{table}_idx")).segments.len(), 2, "{kind}: the insert flushed");
            swept(&format!("{table}_idx"));
            assert_eq!(merge_requests(table, &format!("{table}_idx")), [0, 0], "{kind}: a merge");
            let rel = open_named(&format!("{table}_idx"));
            let m = manifest_of(&format!("{table}_idx"));
            let file = crate::cache::segment_path(&rel, meta_of(&format!("{table}_idx")).incarnation, &m.segments[0]);
            crate::view::forget(&rel);
            let _ = std::fs::remove_file(&file);
            let r = requests(|| {
                Spi::get_one::<i64>(&format!("SELECT count(*) FROM {table} WHERE body ==> 'w1'")).unwrap();
            });
            assert_eq!(r, [0, 0], "{kind}: a query's build");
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

    /// A table of a thousand rows, indexed, with twenty more rows pending.
    fn gone_table(t: &str) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int, body text);
             INSERT INTO {t} SELECT g, 'w' || g % 50 FROM generate_series(1, 1000) g;
             CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (tokenizer = 'whitespace');
             INSERT INTO {t} SELECT g, 'late' FROM generate_series(1001, 1020) g"
        ))
        .unwrap();
    }

    /// Searches `gone_table`'s `t` for twenty rows of the build's and the twenty added after.
    fn gone_search(t: &str) {
        let ids = Spi::connect(|c| {
            c.select(&format!("SELECT id FROM {t} WHERE body ==> 'late OR w1' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 100"), None, &[])
                .unwrap()
                .map(|r| r.get::<i32>(1).unwrap().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(ids.len(), 40, "{t}: twenty rows of the build's and twenty added after: {ids:?}");
    }

    /// Where `gone_table`'s index of `t` is stored.
    fn gone_at(t: &str) -> crate::view::Locator {
        crate::view::locator(&open_named(&format!("{t}_idx")))
    }

    /// A backend that only inserts lets go of a dropped index it had inserted into when it first
    /// inserts into another: no index is built, planned for or searched between the two.
    #[pg_test]
    fn inserts_let_go_of_a_gone_index() {
        gone_table("g_from");
        gone_table("g_into");
        // as a backend that has used neither
        ["g_from_idx", "g_into_idx"].into_iter().for_each(|i| crate::view::forget(&open_named(i)));
        crate::descriptor::forget_cached(true);
        let from = gone_at("g_from");
        assert!(!crate::view::storage_held().contains(&from), "nothing is held of it yet");
        Spi::run("INSERT INTO g_from VALUES (2000, 'more')").unwrap();
        assert!(crate::view::storage_held().contains(&from), "an insert holds the index's descriptor");
        Spi::run("DROP TABLE g_from").unwrap();
        assert!(crate::view::storage_held().contains(&from), "the DROP itself lets nothing go");
        Spi::run("INSERT INTO g_into VALUES (2000, 'more')").unwrap();
        assert!(!crate::view::storage_held().contains(&from), "the insert into another index let it go");
        gone_search("g_into");
    }

    /// A backend that keeps to indexes it knows lets go of a dropped one when it searches another
    /// whose segments changed, its engine schema included, and not when none changed.
    #[pg_test]
    fn searches_let_go_of_a_gone_index() {
        ["g_past", "g_known"].into_iter().for_each(|t| {
            gone_table(t);
            gone_search(t);
        });
        let past = gone_at("g_past");
        Spi::run("DROP TABLE g_past").unwrap();
        gone_search("g_known");
        assert!(crate::view::storage_held().contains(&past), "a search that reads nothing afresh lets nothing go");
        cleanup("g_known_idx"); // flushes the pending rows: another manifest
        assert!(crate::view::storage_held().contains(&past), "a VACUUM lets nothing go");
        gone_search("g_known");
        assert!(!crate::view::storage_held().contains(&past), "the search of the changed index let it go");
        assert_eq!(crate::descriptor::unused_schemas(), 0, "with its engine schema and row analyzer");
    }

    /// A backend lets go of what it holds of an index that was dropped, or that a REINDEX gave new
    /// storage, when it first uses another index: its mapped segments, pending rows, descriptor and
    /// statistics. What it holds of the others stays. A DROP and a REINDEX rolled back leave every
    /// answer as it was, though the backend let go of what it held.
    #[pg_test]
    fn gone_indexes_leave_the_caches() {
        let make = |t: &str| {
            gone_table(t);
            gone_search(t);
        };
        ["g_drop", "g_reindex", "g_stay"].into_iter().for_each(make);
        let [dropped, reindexed, stays] = ["g_drop", "g_reindex", "g_stay"].map(gone_at);
        let held = crate::view::storage_held();
        assert!([dropped, reindexed, stays].iter().all(|l| held.contains(l)), "each searched index is held: {held:?}");

        Spi::run("DROP TABLE g_drop; REINDEX INDEX g_reindex_idx").unwrap();
        assert_ne!(gone_at("g_reindex"), reindexed, "REINDEX gave new storage");
        make("g_new");
        let held = crate::view::storage_held();
        assert!(!held.contains(&dropped), "the dropped index's is let go: {held:?}");
        assert!(!held.contains(&reindexed), "the storage before the REINDEX is let go: {held:?}");
        assert!(held.contains(&stays) && held.contains(&gone_at("g_new")), "the others' stays: {held:?}");
        ["g_reindex", "g_stay", "g_new"].into_iter().for_each(gone_search);

        let stays = gone_at("g_stay");
        Spi::run(
            "DO $$ BEGIN
                 DROP TABLE g_stay; REINDEX INDEX g_new_idx;
                 PERFORM id FROM g_new WHERE body ==> 'late' ORDER BY bitbm25.score(ctid) DESC LIMIT 5;
                 RAISE EXCEPTION 'undone';
             EXCEPTION WHEN raise_exception THEN NULL; END $$",
        )
        .unwrap();
        assert_eq!(gone_at("g_stay"), stays, "the DROP was rolled back");
        assert!(!crate::view::storage_held().contains(&stays), "and what was held of it had been let go");
        ["g_stay", "g_new"].into_iter().for_each(gone_search);
    }
}
