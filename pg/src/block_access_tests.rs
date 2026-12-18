//! Tests of checked block access (write-path plan Task 2, C11): every chain link, the pending
//! list's endpoints and the allocation runs; t/055 has the cases that need two sessions or VACUUM.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::diag_tests::tests::fields;
    use crate::test_helpers::{exclusion_swap, flush_all};
    use crate::testing::{manifest_of, meta_of, open_named};
    use crate::write_path_tests::tests::{bodies, corrupted, segment_sha, verify, BIG};

    fn size(index: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT pg_relation_size('{index}')")).unwrap().unwrap()
    }

    /// t(id, body) with a segment of several pages and a few pending rows.
    fn chained() {
        Spi::run(&format!(
            "CREATE TABLE c (id int, body text);
             INSERT INTO c SELECT g, 'w' || g % 300 || ' w' || g * 7 % 1000 || ' u' || g FROM generate_series(1, 5000) g;
             CREATE INDEX c_idx ON c USING bitbm25 (body) WITH ({BIG}, pending_analyzed = false);
             INSERT INTO c VALUES (-1, 'w1 pending one'), (-2, 'w2 pending two')"
        ))
        .unwrap();
    }

    fn read_chain(index: &str, r: &crate::page::chain::ChainRef, bytes: u64, pages: u32) -> (String, i64, i64, i64) {
        Spi::connect(|c| {
            let row = c.select(&format!("SELECT * FROM bitbm25.test_read_chain('{index}'::regclass, {}, {}, {bytes}, {pages})", r.first, r.chain_id), None, &[]).unwrap().first();
            (row.get(1).unwrap().unwrap(), row.get(2).unwrap().unwrap(), row.get(3).unwrap().unwrap(), row.get(4).unwrap().unwrap())
        })
    }

    fn corrupt_link(index: &str, chain_id: u64, ordinal: u32, next: u32) {
        Spi::run(&format!("SELECT bitbm25.test_corrupt_chain_link('{index}'::regclass, {chain_id}, {ordinal}, {next})")).unwrap();
    }

    fn set_endpoint(index: &str, which: &str, block: i64) {
        Spi::run(&format!("SELECT bitbm25.test_set_meta_endpoint('{index}'::regclass, '{which}', {block})")).unwrap();
    }

    #[pg_test]
    fn walk_refusals() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        chained();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let seg = manifest_of("c_idx").segments[0].chain;
        assert!(seg.pages >= 3, "{seg:?}");
        let pages = chain_pages(&rel, &seg, Kind::Segment, meta.blocks);
        let expect = |label: &str, (result, _, before, after): (String, i64, i64, i64), want: &str| {
            assert!(result.starts_with(want), "{label}: {result}");
            assert_eq!(before, after, "{label}: the relation didn't grow");
        };
        let whole = |label: &str, want: &str| expect(label, read_chain("c_idx", &seg, seg.bytes, seg.pages), want);
        whole("intact", "ok");
        for (label, next, want) in [("block 0", 0, "Link"), ("early terminator", pg_sys::InvalidBlockNumber, "Link"), ("past the bound", meta.blocks + 5, "Link"), ("another chain's page", meta.pending.tail.block, "Link")] {
            corrupt_link("c_idx", seg.chain_id, 0, next);
            whole(label, want);
            corrupt_link("c_idx", seg.chain_id, 0, pages[1]);
        }
        corrupt_link("c_idx", seg.chain_id, seg.pages - 1, pages[0]);
        whole("late terminator", "Link");
        corrupt_link("c_idx", seg.chain_id, seg.pages - 1, pg_sys::InvalidBlockNumber);
        whole("restored", "ok");
        expect("pages past the bound", read_chain("c_idx", &seg, seg.bytes, meta.blocks + 1), "Shape");
        let m = meta.manifest;
        expect("manifest with pages 0 and bytes", read_chain("c_idx", &m, 100, 0), "Shape");
        let bad = crate::page::meta::Meta { manifest: crate::page::chain::ChainRef { pages: 0, bytes: 100, ..m }, ..meta.clone() };
        let e = crate::diag::catching(|| crate::page::manifest::read_manifest(&rel, &bad)).unwrap_err();
        assert!(e.contains("corrupt"), "{e}");
        let (result, peak, ..) = read_chain("c_idx", &seg, 1 << 30, 3);
        assert!(result.starts_with("Shape") && peak < 2 << 20, "{result} {peak}");
        expect("more bytes declared", read_chain("c_idx", &seg, seg.bytes + 1, seg.pages), "Length");
        expect("fewer bytes declared", read_chain("c_idx", &seg, seg.bytes - 1, seg.pages), "Length");
    }

    #[pg_test]
    fn walk_refuses_bad_pending_endpoints() {
        // first block: 0, InvalidBlockNumber, a segment page
        for (k, head) in [(0, 0i64), (1, pg_sys::InvalidBlockNumber as i64), (2, -1)] {
            chained();
            let seg = manifest_of("c_idx").segments[0].chain;
            set_endpoint("c_idx", "pending_head", if head == -1 { seg.first as i64 } else { head });
            crate::view::forget(&open_named("c_idx"));
            let was = size("c_idx");
            corrupted("SELECT count(*) FROM c WHERE body ==> 'pending'");
            Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 20000)").unwrap();
            corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
            assert_eq!(size("c_idx"), was, "case {k}: the relation didn't grow");
            Spi::run("DROP TABLE c").unwrap();
        }
        // tail: a segment page
        chained();
        let seg = manifest_of("c_idx").segments[0].chain;
        let sha = segment_sha("c_idx", 0);
        set_endpoint("c_idx", "pending_tail", seg.first as i64);
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
        assert_eq!(segment_sha("c_idx", 0), sha, "the segment's bytes are unchanged");
        Spi::run("DROP TABLE c").unwrap();
        // tail offset moved back onto the second record of the tail page
        chained();
        let before = bodies("c_idx");
        let was = meta_of("c_idx").pending.tail.offset as i64;
        let first = crate::pending::heads(&open_named("c_idx"))[0].stored as i64;
        set_endpoint("c_idx", "pending_tail_offset", meta_of("c_idx").pending.head.offset as i64 + first);
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
        set_endpoint("c_idx", "pending_tail_offset", was);
        assert_eq!(bodies("c_idx"), before);
        Spi::run("INSERT INTO c VALUES (-4, 'w4 small')").unwrap();
    }

    #[pg_test]
    fn walk_refuses_interior_block() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::{write_stamp_for_test, Kind, Stamp};
        chained();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let seg = manifest_of("c_idx").segments[0].chain;
        let pages = chain_pages(&rel, &seg, Kind::Segment, meta.blocks);
        write_stamp_for_test(&rel, pages[1], Stamp::new(Kind::Pending, 0, 1, pages[2]));
        crate::view::forget(&rel);
        let dir = Spi::get_one::<String>("SELECT current_setting('data_directory') || '/' || bitbm25.test_cache_dir('c_idx'::regclass)").unwrap().unwrap();
        for f in std::fs::read_dir(&dir).unwrap() {
            std::fs::remove_file(f.unwrap().path()).unwrap();
        }
        corrupted("SELECT count(*) FROM c WHERE body ==> 'w1'");
    }

    /// Publishes a manifest like the current one but for `free` and `retired` (no checks: the
    /// corruption the tests need), and points the metapage at it.
    fn force_manifest(index: &str, edit: impl FnOnce(&mut crate::page::manifest::Manifest)) {
        use std::io::Write;
        let rel = open_named(index);
        let meta = meta_of(index);
        let mut m = manifest_of(index);
        edit(&mut m);
        let bytes = crate::page::manifest::encode(&m);
        let id = crate::page::meta::new_chain_id(&rel);
        let mut w = crate::page::chain::ChainWriter::new(&rel, crate::page::stamp::Kind::Manifest, id, crate::page::chain::WriteMode::Shared);
        w.write_all(&bytes).unwrap();
        let (chain, _, _) = w.finish().unwrap();
        let _ = meta;
        // SAFETY: a plain read of this transaction's id.
        let me = unsafe { pg_sys::GetCurrentTransactionIdIfAny() };
        crate::page::meta::update_meta(&rel, |m| {
            m.manifest = chain;
            m.in_flight.retain(|c| c.owner != me && c.owner != crate::page::alloc::PENDING_OWNER);
        });
    }

    #[pg_test]
    fn walk_refuses_bad_runs() {
        use crate::page::alloc::Runs;
        chained();
        fill_tail();
        let tail = meta_of("c_idx").pending.tail.block;
        force_manifest("c_idx", |m| m.free = m.free.union(&Runs::from_pages([tail])));
        let f = corrupted(&format!("INSERT INTO c VALUES (-3, '{}')", "y".repeat(7800)));
        assert!(!f[2].is_empty(), "{f:?}");
        Spi::run("DROP TABLE c").unwrap();
        chained();
        fill_tail();
        Spi::run("SELECT bitbm25.test_retire_chain('c_idx'::regclass)").unwrap();
        force_manifest("c_idx", |m| {
            let r = m.retired[0].pages.clone();
            m.free = m.free.union(&r.first(1));
        });
        corrupted(&format!("INSERT INTO c VALUES (-3, '{}')", "y".repeat(7800)));
    }

    /// Fills `c`'s pending tail page, so the next 7,800-byte row needs a page (from the manifest's
    /// free runs).
    fn fill_tail() {
        Spi::run(&format!("INSERT INTO c VALUES (-9, '{}')", "y".repeat(7800))).unwrap();
    }

    /// A manifest of at least `pages` pages: a free list in pieces (every other page of new ones,
    /// freed as dead writers' claims).
    fn fragment(index: &str, pages: u32) {
        use crate::page::manifest::{structure_lock, swap, Delta};
        let idx = open_named(index);
        let lock = structure_lock(&idx, true);
        let dead = pg_sys::TransactionId::from(3u32);
        while meta_of(index).manifest.pages < pages {
            crate::page::meta::update_meta(&idx, |m| {
                let p: Vec<u32> = crate::page::alloc::extend(&idx, m, 800).into_iter().step_by(2).collect();
                m.in_flight.push(crate::page::alloc::Claim { owner: dead, pages: crate::page::alloc::Runs::from_pages(p), unused: Default::default() })
            });
            swap(&idx, Delta::ReclaimInFlight);
        }
        drop(lock);
    }

    #[pg_test]
    fn malformed_chain_keeps_size() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        chained();
        // page 1 links to page 2: each corrupt link below is followed
        fragment("c_idx", 3);
        fill_tail();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let pages = chain_pages(&rel, &meta.manifest, Kind::Manifest, meta.blocks);
        let restore = pages[2];
        for (n, next) in [0, pg_sys::InvalidBlockNumber, meta.pending.tail.block].into_iter().enumerate() {
            corrupt_link("c_idx", meta.manifest.chain_id, 1, next);
            let was = size("c_idx");
            let started = std::time::Instant::now();
            let f = fields(&format!("INSERT INTO c VALUES ({}, '{}')", -10 - n as i32, "y".repeat(7800)));
            assert!(f[3].ends_with("See bitbm25 error index-corrupted."), "link to {next}: {f:?}");
            assert!(started.elapsed() < std::time::Duration::from_secs(30), "link to {next}: {:?}", started.elapsed());
            assert_eq!(size("c_idx"), was, "link to {next}");
        }
        corrupt_link("c_idx", meta.manifest.chain_id, 1, restore);
        Spi::run(&format!("INSERT INTO c VALUES (-20, '{}')", "y".repeat(7800))).unwrap();
    }

    #[pg_test]
    fn claim_through_large_manifest() {
        chained();
        fragment("c_idx", 3);
        assert!(meta_of("c_idx").manifest.pages >= 3);
        let before = manifest_of("c_idx").segments.len();
        flush_all("c_idx");
        assert_eq!(manifest_of("c_idx").segments.len(), before + 1);
        Spi::run(&verify("c_idx")).unwrap();
    }

    #[pg_test]
    fn scan_allocation_bounded() {
        chained();
        Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 1099511627776, 1099511627776)").unwrap();
        crate::view::forget(&open_named("c_idx"));
        crate::pending::SCAN_PEAK.store(0, std::sync::atomic::Ordering::Relaxed);
        let ok = crate::diag::catching(|| Spi::get_one::<i64>("SELECT count(*) FROM c WHERE body ==> 'pending'").unwrap().unwrap());
        match ok {
            Ok(n) => assert_eq!(n, 2),
            Err(e) => assert!(e.contains("corrupt"), "{e}"),
        }
        let peak = crate::pending::SCAN_PEAK.load(std::sync::atomic::Ordering::Relaxed);
        assert!(peak < 2 << 20, "the scan's peak allocation: {peak}");
    }

    /// The pending list's row count against its endpoints (task 2 review): rows counted on a list
    /// whose head is its tail, none on one that holds records, or text bytes on a list of no row,
    /// is corruption an insert refuses (before, each insert's flush found nothing to move and the
    /// count stayed).
    #[pg_test]
    fn walk_refuses_counts_against_endpoints() {
        chained();
        flush_all("c_idx");
        let p = meta_of("c_idx").pending;
        assert!(p.head == p.tail && p.rows == 0, "{p:?}");
        Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 20000)").unwrap();
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
        Spi::run("DROP TABLE c").unwrap();
        chained();
        Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 0)").unwrap();
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
        // no row, but text bytes, on a used empty list
        Spi::run("DROP TABLE c").unwrap();
        chained();
        flush_all("c_idx");
        Spi::run("SELECT bitbm25.test_set_pending_rows('c_idx'::regclass, 0, 5)").unwrap();
        let p = meta_of("c_idx").pending;
        assert!(p.head == p.tail && p.tail.block != 0 && (p.rows, p.bytes) == (0, 5), "{p:?}");
        corrupted("INSERT INTO c VALUES (-3, 'w3 small')");
    }

    /// A segment or exclusion page that isn't what its chain says, read under a capture that began
    /// in recovery, is replay's reuse (40001) as on the pending list; under one made on a primary
    /// it is corruption (R16, C4: a standby query that spans a promotion is told to retry, not to
    /// REINDEX). Read with nothing cached: no mapping, no cache file.
    #[pg_test]
    fn segment_reads_use_the_capture() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        chained();
        exclusion_swap("c_idx", "c");
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let entries = manifest_of("c_idx").segments;
        let (seg, ex) = (entries[0].chain, entries[0].exclusion.expect("an exclusion chain"));
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let read = |began_in_recovery: bool| {
            crate::view::forget(&rel);
            let _ = std::fs::remove_file(crate::cache::segment_path(&rel, meta.incarnation, &entries[0]));
            let capture = crate::pending::Capture { incarnation: meta.incarnation, generation: meta.generation, blocks: meta.blocks, began_in_recovery };
            crate::diag::catching(|| drop(crate::view::open_entries(&rel, capture, desc.clone(), entries.clone(), crate::view::PendingSource::None)))
        };
        let refused = |began: bool, want: &str, what: &str| {
            let e = read(began).expect_err(what);
            assert!(e.contains(want), "{what}, began in recovery {began}: {e}");
        };
        assert_eq!(read(true), Ok(()), "intact");
        let pages = chain_pages(&rel, &seg, Kind::Segment, meta.blocks);
        corrupt_link("c_idx", seg.chain_id, 0, 0);
        refused(true, "retry", "segment");
        refused(false, "corrupt", "segment");
        corrupt_link("c_idx", seg.chain_id, 0, pages[1]);
        corrupt_link("c_idx", ex.chain_id, ex.pages - 1, pages[0]);
        refused(true, "retry", "exclusion");
        refused(false, "corrupt", "exclusion");
        corrupt_link("c_idx", ex.chain_id, ex.pages - 1, pg_sys::InvalidBlockNumber);
        assert_eq!(read(false), Ok(()), "restored");
    }

    /// I1 (fixes-fr1): the manifest read and the descriptor's read on a cache miss passed `false`
    /// for a reading that began in recovery, so after a promotion mid-read, a chain replay reused
    /// raised index-corrupted (REINDEX) on a sound index: verify's manifest, a scan's descriptor.
    /// Each takes its reading's capture, as the segment, schema and exclusion reads do. A
    /// reference no chain answers stands for the reused pages; the capture is a promoted
    /// standby's (began in recovery, recovery over).
    #[pg_test]
    fn manifest_and_descriptor_reads_use_the_capture() {
        use crate::page::chain::ChainRef;
        use crate::page::meta::Meta;
        chained();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let capture = |began_in_recovery| crate::pending::Capture { incarnation: meta.incarnation, generation: meta.generation, blocks: meta.blocks, began_in_recovery };
        let elsewhere = |c: ChainRef| ChainRef { chain_id: c.chain_id ^ (1 << 40), ..c };
        let manifest = Meta { manifest: elsewhere(meta.manifest), ..meta.clone() };
        let schema = Meta { schema: elsewhere(meta.schema), ..meta.clone() };
        assert!(meta.manifest.pages > 0, "{:?}", meta.manifest);
        let verify = |began: bool| crate::diag::catching(|| crate::verify::verify_captured(&rel, manifest.clone(), capture(began), false)).expect_err("verify");
        let scan = |began: bool| crate::diag::catching(|| drop(crate::view::open_captured(&rel, schema.clone(), capture(began), false, None))).expect_err("scan");
        let got = [verify(true), scan(true), verify(false), scan(false)];
        let want = ["retry", "retry", "corrupt", "corrupt"];
        assert!(got.iter().zip(want).all(|(g, w)| g.contains(w)), "verify's manifest and a scan's descriptor, began in recovery, then not: {got:?}");
    }

    /// Finding 3 (fixes-fr2): planning, index_info and prewarm read the metapage without the
    /// recovery state of that read, and passed `false` to their manifest and segment reads, so
    /// on a standby promoted between the metapage read and a chain replay had reused they raised
    /// index-corrupted (REINDEX) on a sound index. Each read under a metapage read during
    /// recovery reports such a chain as replay's (40001, retry); read after it, as corruption.
    /// A broken link stands for the reused chain, `bitbm25.test_metapage_in_recovery` for a
    /// metapage read before the promotion (recovery is over by the chain read).
    #[pg_test]
    fn planning_and_inspection_read_as_their_metapage_did() {
        use crate::page::manifest::chain_pages;
        use crate::page::stamp::Kind;
        chained();
        let rel = open_named("c_idx");
        let meta = meta_of("c_idx");
        let entries = manifest_of("c_idx").segments;
        // a generic plan's `==>` has no text to estimate from, so its costing reads the manifest
        // itself, never through a captured view
        Spi::run("SET plan_cache_mode = force_generic_plan; PREPARE c_generic(text) AS SELECT count(*) FROM c WHERE body ==> $1").unwrap();
        let statements = [
            ("planning", "EXPLAIN SELECT count(*) FROM c WHERE body ==> 'w1'"),
            ("generic planning", "EXPLAIN EXECUTE c_generic('w1')"),
            ("index_info", "SELECT bitbm25.index_info('c_idx')::text"),
            ("prewarm", "SELECT bitbm25.prewarm('c_idx')::text"),
        ];
        let outcomes = |chain: &str, in_recovery: bool| -> Vec<(String, String)> {
            statements
                .iter()
                .map(|(what, sql)| {
                    crate::view::forget(&rel);
                    for e in &entries {
                        let _ = std::fs::remove_file(crate::cache::segment_path(&rel, meta.incarnation, e));
                    }
                    Spi::run(&format!("SET bitbm25.test_metapage_in_recovery = {in_recovery}")).unwrap();
                    let f = fields(sql);
                    Spi::run("RESET bitbm25.test_metapage_in_recovery").unwrap();
                    (format!("{what}, {chain} reused, metapage read in recovery {in_recovery}"), format!("{} {}", f[0], f[1]))
                })
                .collect()
        };
        let mut got = Vec::new();
        let manifest = chain_pages(&rel, &meta.manifest, Kind::Manifest, meta.blocks);
        corrupt_link("c_idx", meta.manifest.chain_id, 0, 0);
        got.extend(outcomes("manifest", true).into_iter().map(|o| (o, "40001")));
        got.extend(outcomes("manifest", false).into_iter().map(|o| (o, "XX001")));
        corrupt_link("c_idx", meta.manifest.chain_id, 0, manifest.get(1).copied().unwrap_or(pg_sys::InvalidBlockNumber));
        let seg = entries[0].chain;
        let pages = chain_pages(&rel, &seg, Kind::Segment, meta.blocks);
        corrupt_link("c_idx", seg.chain_id, 0, 0);
        got.extend(outcomes("segment", true).into_iter().map(|o| (o, "40001")));
        got.extend(outcomes("segment", false).into_iter().map(|o| (o, "XX001")));
        corrupt_link("c_idx", seg.chain_id, 0, pages[1]);
        let wrong: Vec<String> = got.iter().filter(|((_, out), want)| !out.starts_with(want)).map(|((what, out), want)| format!("{what}: {out} (want {want})")).collect();
        assert!(wrong.is_empty(), "{} of {}:\n{}", wrong.len(), got.len(), wrong.join("\n"));
    }

    /// Two in-flight claims holding the same pages (task 2 review): the runs check refuses them,
    /// as it refuses overlapping retired runs.
    #[pg_test]
    fn walk_refuses_overlapping_claims() {
        use crate::page::alloc::{extend, Claim, Runs};
        chained();
        let idx = open_named("c_idx");
        crate::page::meta::update_meta(&idx, |m| {
            let pages = Runs::from_pages(extend(&idx, m, 2));
            for owner in [3u32, 4] {
                m.in_flight.push(Claim { owner: pg_sys::TransactionId::from(owner), pages: pages.clone(), unused: Runs::default() });
            }
        });
        crate::view::forget(&idx);
        corrupted("SELECT count(*) FROM c WHERE body ==> 'w1'");
    }
}
