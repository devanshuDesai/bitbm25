//! Tests of write-path Task 9's pg half: R14's admission and its split between planning and
//! candidates (I37, I39), the candidates both mergers share, the prepared path's `merge_run` and
//! its refusals (R8), the merge lock's order, verified mappings (R31), an analyzed row's
//! expansion refused by kind (I11, I20, I34), and the measurements Task 10 reads (I38).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::HashSet;

    use pgrx::prelude::*;

    use crate::cache::{Build, Opened};
    use crate::diag_tests::tests::fields;
    use crate::merge::*;
    use crate::page::manifest::{MergeInput, SegmentEntry};
    use crate::test_helpers::{bulk_delete, flush_all, row_ids};
    use crate::testing::{manifest_of, meta_of, open_named};

    /// A table `m` whose index `m_idx` holds `n` flushed segments of `rows` rows each (their cache
    /// files installed by the flushes).
    fn segments(n: usize, rows: usize) {
        segments_in("m", n, rows);
    }

    fn segments_in(t: &str, n: usize, rows: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
        assert_eq!(manifest_of(&format!("{t}_idx")).segments.len(), n);
    }

    fn count(q: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT count(*) FROM m WHERE body ==> '{q}'")).unwrap().unwrap()
    }

    /// The manifest's encoded bytes now.
    fn manifest_bytes() -> u64 {
        manifest_bytes_of("m_idx")
    }

    fn manifest_bytes_of(index: &str) -> u64 {
        meta_of(index).manifest.bytes
    }

    fn plan_now(budget: u64) -> (Planned, Option<Prepared>) {
        plan_of("m_idx", budget)
    }

    fn plan_of(index: &str, budget: u64) -> (Planned, Option<Prepared>) {
        let (p, prepared, _) = plan_stats_of(index, budget);
        (p, prepared)
    }

    /// `plan_of`, with planning's counts.
    fn plan_stats_of(index: &str, budget: u64) -> (Planned, Option<Prepared>, PlanStats) {
        let rel = open_named(index);
        let meta = meta_of(index);
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let mut stats = PlanStats::default();
        let (p, prepared) = plan(&rel, &desc, &meta, budget, never, &mut stats, &mut |_| {});
        (p, prepared, stats)
    }

    fn never() -> bool {
        false
    }

    fn entry(rows: u64, excluded: u64, bytes: u64, exclusion: bool) -> SegmentEntry {
        let mut e = SegmentEntry { chain: Default::default(), rows, format_version: 6, exclusion: None, excluded, exclusion_crc: 0, header_crc: 0, pages: Default::default() };
        e.chain.bytes = bytes;
        e.chain.chain_id = rows * 1000 + bytes;
        if exclusion {
            e.exclusion = Some(Default::default());
        }
        e
    }

    /// The inserter keeps every rejected run with its reason, newest first; VACUUM's runs are its
    /// W0 loop's, untrimmed (I4, I12).
    #[pg_test]
    fn candidates_structured() {
        // oldest first: one big, then equal ones the plan merges
        let entries = vec![entry(1000, 0, 900_000, false), entry(10, 0, 1_000, false), entry(10, 0, 1_000, false), entry(10, 0, 1_000, false)];
        let all = Groups::all(entries.len());
        let ins = candidates(&entries, &all, None, 0.5, 0, Who::Inserter, never).unwrap();
        assert!(ins.windows(2).all(|w| w[0].newest >= w[1].newest), "newest first: {ins:?}");
        assert!(ins.iter().any(|r| r.rejected.is_none() && r.members == vec![1, 2, 3]), "{ins:?}");
        // a cap that fits two small ones: a run of two and a singleton
        let capped = candidates(&entries, &all, Some(2_000), 0.5, 0, Who::Inserter, never).unwrap();
        assert!(capped.iter().any(|r| r.rejected == Some(Reason::Singleton)), "{capped:?}");
        // a target of 3 of 4 segments: the newest two only
        let t = candidates(&entries, &all, None, 0.5, 3, Who::Inserter, never).unwrap();
        assert!(t.iter().any(|r| r.rejected.is_none() && r.members == vec![2, 3]), "{t:?}");
        // a target of 4: under it
        let u = candidates(&entries, &all, None, 0.5, 4, Who::Inserter, never).unwrap();
        assert!(u.iter().any(|r| r.rejected == Some(Reason::UnderTarget)), "{u:?}");
        // an exclusion: the inserter reads none
        let mut ex = entries.clone();
        ex[2] = entry(10, 1, 1_000, true);
        assert!(candidates(&ex, &all, None, 0.5, 0, Who::Inserter, never).unwrap().iter().any(|r| r.rejected == Some(Reason::Excluded)));
        // a barrier splits the run
        let b = candidates(&entries, &Groups { members: vec![vec![0, 1, 2, 3]], barriers: vec![2] }, None, 0.5, 0, Who::Inserter, never).unwrap();
        assert!(b.iter().any(|r| r.rejected == Some(Reason::Barrier) && r.members == vec![2]), "{b:?}");
        assert!(b.iter().all(|r| !(r.members.contains(&1) && r.members.contains(&3))), "no run crosses the barrier: {b:?}");
        // two partition groups whose newest members interleave in the manifest: the inserter's
        // runs are ordered by their newest member across groups, not group by group (I4, F3)
        let six: Vec<SegmentEntry> = (0..6).map(|i| entry(10, 0, 1_000 + i, false)).collect();
        let g = Groups { members: vec![vec![0, 2, 4], vec![1, 3, 5]], barriers: Vec::new() };
        let both: Vec<Run> = candidates(&six, &g, None, 0.5, 0, Who::Inserter, never).unwrap().into_iter().filter(|r| r.rejected.is_none()).collect();
        assert!(both.len() >= 2, "a run per group: {both:?}");
        assert_eq!((both[0].group, both[0].newest, both[1].group, both[1].newest), (1, 5, 0, 4), "newest member first, across groups: {both:?}");
        assert!(both.windows(2).all(|w| w[0].newest > w[1].newest), "{both:?}");
        // VACUUM: only runs it acts on, untrimmed
        let v = candidates(&entries, &all, None, 0.5, 3, Who::Vacuum, never).unwrap();
        assert!(v.iter().all(|r| r.rejected.is_none()));
        assert!(v.iter().any(|r| r.members == vec![1, 2, 3]), "{v:?}");
    }

    /// I37, I39: a manifest past INSERT_MANIFEST_BYTES defers planning whatever the budget, before
    /// anything is mapped or prepared.
    #[pg_test]
    fn deferred_planning_bounded() {
        assert_eq!(planning(INSERT_MANIFEST_BYTES + 1, u64::MAX), Err(PlanningRefused::ManifestTooLarge { manifest_bytes: INSERT_MANIFEST_BYTES + 1 }));
        assert!(planning(INSERT_MANIFEST_BYTES, u64::MAX).is_ok());
    }

    /// I37: the second check (before the swap) reads the same owned admission, and refuses a
    /// manifest past INSERT_MANIFEST_BYTES even with a budget that would hold it.
    #[pg_test]
    fn admission_rechecks_manifest_bound() {
        let a = Admission::new(u64::MAX / 4, 64 << 20, 10 << 20, 1 << 20, 0, vec![MergeInput { chain_id: 1, exclusion: None }]);
        assert!(a.check(1 << 20).is_ok());
        assert!(a.check(INSERT_MANIFEST_BYTES).is_ok());
        assert_eq!(a.check(INSERT_MANIFEST_BYTES + 1), Err(Refused::ManifestTooLarge { manifest_bytes: INSERT_MANIFEST_BYTES + 1 }));
        // and the budget is the one it was admitted under (no output buffer: the copy streams)
        let tight = Admission::new(FIXED_BYTES + (10 << 20) + am_bytes(1 << 20, 0, 4096, 64 << 20).unwrap(), 64 << 20, 10 << 20, 1 << 20, 0, Vec::new());
        assert!(tight.check(4096).is_ok());
        assert!(matches!(tight.check(4097), Err(Refused::OverBudget { .. })), "a larger manifest costs more");
    }

    /// I39: a budget under planning's own cost (FIXED_BYTES alone is 4 MiB) is planning's
    /// refusal: no candidate is looked at, nothing is probed, prepared or remembered.
    #[pg_test]
    fn budget_underflow() {
        segments(3, 20);
        let probes = crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed);
        Spi::run("SET maintenance_work_mem = '1MB'").unwrap();
        let (p, prepared) = plan_now(budget());
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert!(matches!(p, Planned::Deferred(PlanningRefused::OverBudget { .. })), "{p:?}");
        assert!(prepared.is_none());
        assert_eq!(crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed), probes, "nothing probed");
        let oid = open_named("m_idx").oid();
        assert_eq!(REJECTIONS.with(|r| r.borrow().over_count(oid)), 0, "nothing remembered");
        // the boundary: planning's cost exactly admitted
        let e = manifest_bytes();
        let cost = (K_READ + K_PLAN) * e + FIXED_BYTES;
        assert!(planning(e, cost).is_ok());
        assert!(planning(e, cost - 1).is_err());
    }

    /// I39: a budget above planning's cost but under every run's estimate refuses each candidate
    /// as `OverBudget`, at the engine's lower bound (no `prepare` spent), and remembers each; the
    /// next attempt answers from memory, and a larger budget admits the run again.
    #[pg_test]
    fn rejections_remember_every_over_budget() {
        segments(3, 200);
        let e = manifest_bytes();
        // past planning's cost, the inputs' headers, the slot tables' growth and the refusals'
        // memory (A3), short of every run's bound
        let budget = (K_READ + K_PLAN) * e + FIXED_BYTES + slot_growth("m_idx") + headers("m_idx") + remembering("m_idx") + 1024;
        let (p, _, stats) = plan_stats_of("m_idx", budget);
        let prepares = stats.prepares;
        let Planned::Runs { runs, admitted, .. } = p else { panic!("planning admitted: {p:?}") };
        let refused: Vec<&Run> = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).collect();
        assert!(!refused.is_empty(), "{runs:?}");
        assert!(runs.iter().all(|r| r.rejected.is_some()), "{runs:?}");
        assert_eq!((prepares, admitted.is_none()), (0, true), "refused at the bound, unprepared");
        let oid = open_named("m_idx").oid();
        assert_eq!(REJECTIONS.with(|r| r.borrow().over_count(oid)), refused.len());
        // the mappings dropped: only a remembered refusal answers without opening a file (G6)
        crate::view::forget(&open_named("m_idx"));
        let probes = crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed);
        let (again, _, stats) = plan_stats_of("m_idx", budget);
        let Planned::Runs { runs: runs2, .. } = again else { panic!() };
        assert_eq!(stats.prepares, 0);
        assert_eq!(crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed), probes, "a remembered refusal is answered before any file is opened again");
        assert_eq!(runs2.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count(), refused.len());
        let (big, prepared, stats) = plan_stats_of("m_idx", 1 << 40);
        let Planned::Runs { admitted, .. } = big else { panic!() };
        assert_eq!((stats.prepares, admitted.is_some(), prepared.is_some()), (1, true, true));
    }

    /// G5 (A1, Codex I5): a chain read past its first mebibyte holds at most its chain's bytes,
    /// and while it grows under twice them, as K_READ charges its words.
    #[pg_test]
    fn chain_read_holds_its_bytes() {
        Spi::run("CREATE TABLE cr (id serial, body text); CREATE INDEX cr_idx ON cr USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        Spi::run("INSERT INTO cr (body) SELECT bitbm25.test_entropy_text(i, 1024) FROM generate_series(1, 2600) i").unwrap();
        flush_all("cr_idx");
        let rel = open_named("cr_idx");
        let meta = meta_of("cr_idx");
        let chain = manifest_of("cr_idx").segments[0].chain;
        assert!(chain.bytes > 2 << 20 && chain.bytes < 7 << 19, "a chain between 2 and 3.5 MiB: {}", chain.bytes);
        crate::page::chain::READ_PEAK.store(0, std::sync::atomic::Ordering::Relaxed);
        let scope = crate::measure::AttemptScope::open();
        let bytes = crate::page::chain::read_chain(&rel, &chain, crate::page::stamp::Kind::Segment, meta.blocks).unwrap();
        let peak = scope.peak() as u64;
        drop(bytes);
        let held = crate::page::chain::READ_PEAK.load(std::sync::atomic::Ordering::Relaxed) as u64;
        assert!(held <= chain.bytes.next_multiple_of(8), "the read held {held} for a chain of {}", chain.bytes);
        assert!(peak <= 2 * chain.bytes, "the read peaked at {peak} for a chain of {}", chain.bytes);
    }

    /// H1 (Codex R1): a chain read reserves for the pages it has read, not for the bytes its
    /// reference declares: a reference declaring over 8 MiB whose third page links to the metapage
    /// fails having held no more than its first allocation (C11: at most 1 MiB before the pages are
    /// read), or twice the pages read past it.
    #[pg_test]
    fn chain_read_grows_with_pages_read() {
        use crate::page::chain::{read_chain, ReadError, READ_PEAK};
        const UP_FRONT: u64 = 1 << 20;
        Spi::run("CREATE TABLE cg (id serial, body text); CREATE INDEX cg_idx ON cg USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        Spi::run("INSERT INTO cg (body) SELECT bitbm25.test_entropy_text(i, 1024) FROM generate_series(1, 9600) i").unwrap();
        flush_all("cg_idx");
        let rel = open_named("cg_idx");
        let meta = meta_of("cg_idx");
        let chain = manifest_of("cg_idx").segments[0].chain;
        assert!(chain.bytes > 8 << 20, "a chain past 8 MiB: {}", chain.bytes);
        // page 2's link names the metapage: pages 0, 1 and 2 read, then the bad link
        Spi::run(&format!("SELECT bitbm25.test_corrupt_chain_link('cg_idx'::regclass, {}, 2, 0)", chain.chain_id)).unwrap();
        READ_PEAK.store(0, std::sync::atomic::Ordering::Relaxed);
        let scope = crate::measure::AttemptScope::open();
        let read = read_chain(&rel, &chain, crate::page::stamp::Kind::Segment, meta.blocks);
        let peak = scope.peak() as u64;
        let Err(e) = read else { panic!("read past the bad link") };
        assert!(matches!(e, ReadError::Link { ordinal: 3, block: 0, .. }), "{e:?}");
        let pages_read = 3 * crate::page::CAPACITY as u64;
        let allowed = UP_FRONT.max(2 * pages_read);
        let held = READ_PEAK.load(std::sync::atomic::Ordering::Relaxed) as u64;
        assert!(held <= allowed, "the read reserved {held} bytes for {pages_read} bytes of pages read (allowed {allowed}; the reference declares {})", chain.bytes);
        assert!(peak <= allowed, "the read peaked at {peak} bytes for {pages_read} bytes of pages read (allowed {allowed})");
    }

    /// G5 (A4, A6, Codex I5): combining two run sets holds their boundaries (two a run) and an
    /// output of at most as many runs as both, as K_CLAIM and K_SWAP charge them, nothing more.
    #[pg_test]
    fn run_sets_reserve_exactly() {
        use crate::page::alloc::Runs;
        let n = 1100u32;
        let a = Runs::from_pages((0..n).map(|k| 10 + 4 * k));
        let b = Runs::from_pages((0..n).map(|k| 12 + 4 * k));
        assert_eq!((a.runs().len(), b.runs().len()), (n as usize, n as usize));
        let charge = 3 * crate::page::manifest::RUN_BYTES as u64 * 2 * n as u64;
        for (name, f) in [("union", Runs::union as fn(&Runs, &Runs) -> Runs), ("minus", Runs::minus), ("both", Runs::both)] {
            let scope = crate::measure::AttemptScope::open();
            let out = f(&a, &b);
            let peak = scope.peak() as u64;
            drop(out);
            assert!(peak <= charge, "{name} peaked at {peak}, charged {charge}");
        }
    }

    /// Entries of a manifest of `n` more segments older than `real`'s, copies of its first entry
    /// under chain ids no segment has, each a remembered miss of `index` (so a barrier no file is
    /// opened for), and planning's charge for their manifest at its least encoded size.
    fn with_missed(index: &pgrx::PgRelation, incarnation: u64, real: &[SegmentEntry], n: usize) -> (Vec<SegmentEntry>, u64) {
        let mut entries: Vec<SegmentEntry> = (0..n)
            .map(|k| {
                let mut e = real[0].clone();
                e.chain.chain_id = (1 << 40) + k as u64;
                e
            })
            .collect();
        entries.extend_from_slice(real);
        REJECTIONS.with(|r| {
            let mut r = r.borrow_mut();
            for e in &entries[..n] {
                r.miss(index.oid(), incarnation, e.chain.chain_id);
            }
        });
        let e = (entries.len() * crate::page::manifest::SEGMENT_BYTES) as u64;
        (entries, e)
    }

    /// G1 (Sonnet I1, Codex N1): under partition_by the barriers are kept once, not once a group:
    /// 32 groups and 10,000 entries whose bounds weren't read plan within K_PLAN (A2) at their
    /// manifest's least size, each barrier a run of its own once.
    #[pg_test]
    fn barriers_kept_once() {
        Spi::run(
            "CREATE TABLE gb (id int, tenant int, body text);
             INSERT INTO gb SELECT i, i % 256, 'w' || (i % 7) || ' t' || i FROM generate_series(1, 12800) i;
             CREATE INDEX gb_idx ON gb USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 32, max_mutable_segment_size = 67108864)",
        )
        .unwrap();
        let rel = open_named("gb_idx");
        let meta = meta_of("gb_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let real = manifest_of("gb_idx").segments;
        assert!(real.len() >= 16, "a segment a range: {}", real.len());
        // every segment mapped by a query, so grouping reads every bound without a limit
        assert!(Spi::get_one::<i64>("SELECT count(*) FROM gb WHERE body ==> 'w1'").unwrap().unwrap() > 0);
        let (entries, e) = with_missed(&rel, meta.incarnation, &real, 10_000);
        let scope = crate::measure::AttemptScope::open();
        let (p, _) = plan_entries(&rel, &desc, meta.incarnation, &entries, e, 1 << 40, never, &mut PlanStats::default(), &mut |_| {});
        let peak = scope.peak() as u64;
        let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
        let barriers = runs.iter().filter(|r| r.rejected == Some(Reason::Barrier)).count();
        assert_eq!(barriers, 10_000, "a barrier run each, once");
        assert!(peak <= K_PLAN * e, "planning peaked at {peak}, charged {} ({} entries)", K_PLAN * e, entries.len());
    }

    /// G5 (A2, Codex I5): planning's collections are reserved exactly, so K_PLAN covers them at
    /// any count: 10,000 entries no run of which is a candidate (each past the cap) plan within
    /// it at their manifest's least size.
    #[pg_test]
    fn planning_collections_charged() {
        segments_in("pc", 2, 20);
        let rel = open_named("pc_idx");
        let meta = meta_of("pc_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let real = manifest_of("pc_idx").segments;
        // copies past the cap, none a miss: each a singleton over the cap
        let entries: Vec<SegmentEntry> = (0..10_000u64)
            .map(|k| {
                let mut e = real[0].clone();
                e.chain.chain_id = (1 << 41) + k;
                e.chain.bytes = 1 << 40;
                e
            })
            .chain(real.iter().cloned())
            .collect();
        let e = (entries.len() * crate::page::manifest::SEGMENT_BYTES) as u64;
        let scope = crate::measure::AttemptScope::open();
        let (p, _) = plan_entries(&rel, &desc, meta.incarnation, &entries, e, 1 << 40, never, &mut PlanStats::default(), &mut |_| {});
        let peak = scope.peak() as u64;
        let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
        assert!(runs.iter().filter(|r| r.rejected == Some(Reason::OverCap)).count() >= 10_000, "{}", runs.len());
        assert!(peak <= K_PLAN * e, "planning peaked at {peak}, charged {} ({} entries)", K_PLAN * e, entries.len());
    }

    /// Task 10 fix 4 (C): A2's pruning term holds pruning's sets at every manifest size: for n
    /// entries (n × SEGMENT_BYTES encoded bytes at least), at most 2n live chain ids in a set made
    /// at their count, within n × PRUNE_ENTRY_BYTES for every n up to the largest manifest's
    /// entries; and K_PLAN holds the term.
    #[pg_test]
    fn prune_term_bounds_sets() {
        let most = (INSERT_MANIFEST_BYTES as usize).div_ceil(crate::page::manifest::SEGMENT_BYTES);
        let past: Vec<usize> = (1..=most).filter(|&n| crate::view::table_bytes(2 * n, std::mem::size_of::<u64>()) > n as u64 * PRUNE_ENTRY_BYTES).take(4).collect();
        assert!(past.is_empty(), "past the term at {past:?} entries");
        assert!(K_PLAN * crate::page::manifest::SEGMENT_BYTES as u64 >= PRUNE_ENTRY_BYTES, "K_PLAN holds the term");
    }

    /// Task 10 fix 4 (C): pruning's sets are made at their entries' count, so each allocates what
    /// `view::table_bytes` says: 20,000 entries, every other one with an exclusion (30,000 live
    /// chain ids), pruned with a miss for the continuation's pass to keep, peak within the live
    /// set's table and a pruning batch (RED: the set grew by doubling, its old table and its new
    /// one held at once).
    #[pg_test]
    fn pruning_sets_reserved() {
        struct Never;
        impl crate::view::Halt for Never {
            fn halted(&mut self) -> bool {
                false
            }
            fn stopped(&self) -> bool {
                false
            }
        }
        segments_in("ps", 2, 20);
        let rel = open_named("ps_idx");
        let meta = meta_of("ps_idx");
        let real = manifest_of("ps_idx").segments;
        let entries: Vec<SegmentEntry> = (0..20_000u64)
            .map(|k| {
                let mut e = real[0].clone();
                e.chain.chain_id = (1 << 42) + k;
                e.exclusion = (k % 2 == 0).then(|| {
                    let mut x = e.chain.clone();
                    x.chain_id = (1 << 43) + k;
                    x
                });
                e
            })
            .collect();
        REJECTIONS.with(|r| r.borrow_mut().miss(rel.oid(), meta.incarnation, 1));
        let scope = crate::measure::AttemptScope::open();
        crate::cache::prune_slots(&rel, &entries, &mut Never);
        let peak = scope.peak() as u64;
        let bound = crate::view::table_bytes(30_000, std::mem::size_of::<u64>()) + crate::view::PRUNE_BATCH_BYTES;
        assert!(peak <= bound, "pruning peaked at {peak}: the live set's table and a batch are {bound}");
        assert!(!REJECTIONS.with(|r| r.borrow().missed(rel.oid(), meta.incarnation, 1)), "the miss no entry holds is gone");
    }

    /// G2 (Codex N2), RC-I4: under partition_by, an entry past the cap (9 MiB at a 4 MiB cap) is a
    /// barrier decided before any probe: never mapped, never checksummed and never remembered as a
    /// miss; the affordable pair in front of it in the same range is selected.
    #[pg_test]
    fn oversized_entry_barrier() {
        Spi::run(
            "CREATE TABLE ob (id serial, tenant int, body text);
             INSERT INTO ob (tenant, body) SELECT i % 64, 'w' || (i % 7) || ' t' || i FROM generate_series(1, 6400) i;
             CREATE INDEX ob_idx ON ob USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', max_mutable_segment_size = 67108864, max_merged_segment_size = 4096)",
        )
        .unwrap();
        Spi::run("INSERT INTO ob (tenant, body) SELECT 0, bitbm25.test_entropy_text(i, 1024) FROM generate_series(1, 9600) i").unwrap();
        flush_all("ob_idx");
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO ob (tenant, body) SELECT 0, bitbm25.test_entropy_text({s} * 100000 + 20000 + i, 1024) FROM generate_series(1, 900) i")).unwrap();
            flush_all("ob_idx");
        }
        let m = manifest_of("ob_idx");
        let n = m.segments.len();
        let (big, pair) = (&m.segments[n - 3], &m.segments[n - 2..]);
        assert!(big.chain.bytes > 8 << 20, "past twice the cap: {}", big.chain.bytes);
        assert!(pair.iter().all(|e| e.chain.bytes < 3 << 19), "{:?}", pair.iter().map(|e| e.chain.bytes).collect::<Vec<_>>());
        let rel = open_named("ob_idx");
        crate::view::forget(&rel);
        let (p, prepared) = plan_of("ob_idx", 1 << 40);
        let Planned::Runs { runs, admitted: Some((k, _)), .. } = p else { panic!("the pair in front was not selected: {p:?}") };
        assert_eq!(runs[k].members, vec![n - 2, n - 1]);
        assert!(prepared.is_some());
        let inc = meta_of("ob_idx").incarnation;
        assert!(!REJECTIONS.with(|r| r.borrow().missed(rel.oid(), inc, big.chain.chain_id)), "the oversized entry is no miss");
        assert!(crate::view::slot_state(&rel, inc, big.chain.chain_id).is_none(), "the oversized entry was neither mapped nor checksummed");
    }

    /// RC-I4 (I4/I12): an entry past the cap is a barrier before any probe, unless its slot is
    /// already verified. X, in the last range, lies between two small segments of the first range
    /// with cap < X ≤ 2 × cap, its cache file present. Cold: X is a barrier that splits the pair,
    /// never mapped. Mapped by a query's header-only open: still a barrier, its slot and token
    /// unchanged (no checksum). Verified explicitly: its bounds (in the last range) come from the
    /// slot, and the pair is one run, merged without X. RED: Task 9's grouping maps and checksums X.
    #[pg_test]
    fn barrier_control() {
        interleaved("bx", 0);
        let tenant = |base: i32, from: i32, rows: i32, bytes: i32| {
            Spi::run(&format!("INSERT INTO bx SELECT i, {base} + i % 8, bitbm25.test_entropy_text(i, {bytes}) FROM generate_series({from}, {from} + {rows} - 1) i")).unwrap();
            flush_all("bx_idx");
        };
        tenant(0, 10_000, 40, 64);
        // 64 tenants in eight ranges of eight: tenants 0-7 are the first range, 56-63 the last
        tenant(56, 20_000, 600, 512);
        tenant(0, 30_000, 40, 64);
        let m = manifest_of("bx_idx");
        let n = m.segments.len();
        let (a1, x, a2) = (&m.segments[n - 3], &m.segments[n - 2], &m.segments[n - 1]);
        let placed = ranges_of("bx_idx");
        assert!(placed[n - 3].is_some() && placed[n - 3] == placed[n - 1] && placed[n - 2].is_some() && placed[n - 2] != placed[n - 3], "the pair in one range, X in another: {placed:?}");
        let kb = (x.chain.bytes * 3 / 4) / 1024;
        Spi::run(&format!("ALTER INDEX bx_idx SET (max_merged_segment_size = {kb})")).unwrap();
        let cap = kb * 1024;
        assert!(cap < x.chain.bytes && x.chain.bytes <= 2 * cap && a1.chain.bytes + a2.chain.bytes <= cap, "cap {cap}: X {}, the pair {} + {}", x.chain.bytes, a1.chain.bytes, a2.chain.bytes);
        let rel = open_named("bx_idx");
        let inc = meta_of("bx_idx").incarnation;
        let state = || crate::view::slot_state(&rel, inc, x.chain.chain_id);
        let barrier = |p: &Planned| match p {
            Planned::Runs { runs, admitted, .. } => {
                assert!(admitted.as_ref().is_none_or(|(k, _)| !runs[*k].members.contains(&(n - 3)) && !runs[*k].members.contains(&(n - 1))), "the pair is split: {runs:?}");
                runs.iter().any(|r| r.rejected == Some(Reason::Barrier) && r.members == vec![n - 2])
            }
            _ => panic!("{p:?}"),
        };

        crate::view::forget(&rel);
        let (p, _) = plan_of("bx_idx", 1 << 40);
        assert!(barrier(&p), "cold, X is a barrier: {p:?}");
        assert!(state().is_none(), "X neither mapped nor checksummed");
        assert!(!REJECTIONS.with(|r| r.borrow().missed(rel.oid(), inc, x.chain.chain_id)), "X is no miss");

        // a query's header-only open maps X unverified
        crate::view::forget(&rel);
        Spi::run("SELECT bitbm25.test_search('bx_idx'::regclass, 'x', 1)").unwrap();
        let mapped = state();
        assert!(matches!(mapped, Some((false, _))), "{mapped:?}");
        let (p, _) = plan_of("bx_idx", 1 << 40);
        assert!(barrier(&p), "mapped but unverified, X is still a barrier: {p:?}");
        assert_eq!(state(), mapped, "X's slot and token unchanged: no checksum");

        // verified explicitly: its bounds come from the slot
        let never_stop = || false;
        let _ = crate::view::open_verified(&rel, inc, x, crate::cache::Build::WaitForBuilder, crate::cache::Scope::File, &never_stop);
        assert!(matches!(state(), Some((true, _))), "X verified");
        let (p, _) = plan_of("bx_idx", 1 << 40);
        let Planned::Runs { runs, admitted: Some((k, _)), .. } = &p else { panic!("the pair merges: {p:?}") };
        assert_eq!(runs[*k].members, vec![n - 3, n - 1], "the pair, without X");
    }

    /// H2 (Codex R2, Sonnet Minor 1): under partition_by, the examination's limit reached during
    /// grouping is a limit reached (F5). At a 4 MiB cap (8 MiB examined at most), three newest
    /// 2.5 MiB singletons in ranges of their own leave too little to examine either segment of an
    /// older eligible pair in a fourth range: the attempt is deferred at that limit, not a wrap
    /// (`no_run`), and the pair's misses stay for the next attempt.
    #[pg_test]
    fn grouping_limit_defers() {
        // 2,500 short rows a range, more live rows than any newer segment of its range, so no
        // range's build segment and the singleton after it are a run
        Spi::run(
            "CREATE TABLE gl (id serial, tenant int, body text);
             INSERT INTO gl (tenant, body) SELECT i % 64, 'w' || (i % 7) || ' t' || i FROM generate_series(1, 20000) i;
             CREATE INDEX gl_idx ON gl USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 8, max_mutable_segment_size = 67108864, max_merged_segment_size = 4096)",
        )
        .unwrap();
        // the eight ranges cut at tenants 8, 16, ..., 56: the pair in the first, then a newer
        // singleton in each of three others
        for (s, (tenant, rows)) in [(0, 1200), (0, 1200), (16, 1900), (32, 1900), (48, 1900)].into_iter().enumerate() {
            Spi::run(&format!("INSERT INTO gl (tenant, body) SELECT {tenant}, bitbm25.test_entropy_text({s} * 100000 + i, 1024) FROM generate_series(1, {rows}) i")).unwrap();
            flush_all("gl_idx");
        }
        let m = manifest_of("gl_idx");
        let n = m.segments.len();
        let (pair, singles) = (&m.segments[n - 5..n - 3], &m.segments[n - 3..]);
        let cap = 4u64 << 20;
        let spent: u64 = singles.iter().map(|e| e.chain.bytes).sum();
        let sizes = || m.segments[n - 5..].iter().map(|e| e.chain.bytes).collect::<Vec<_>>();
        assert!(spent <= examine_budget(cap), "the singletons are examined: {:?}", sizes());
        assert!(pair.iter().all(|e| spent + e.chain.bytes > examine_budget(cap)), "neither of the pair can be: {:?}", sizes());
        assert!(pair.iter().map(|e| e.chain.bytes).sum::<u64>() <= cap, "the pair fits the cap: {:?}", sizes());
        let rel = open_named("gl_idx");
        crate::view::forget(&rel);
        let (p, prepared) = plan_of("gl_idx", 1 << 40);
        assert!(prepared.is_none());
        let Planned::Runs { runs, admitted: None, limit, .. } = p else { panic!("{p:?}") };
        assert_eq!(limit, Some(Limit::Examined), "deferred at the examination's limit, not no_run: {runs:?}");
        let inc = meta_of("gl_idx").incarnation;
        for e in pair {
            assert!(REJECTIONS.with(|r| r.borrow().missed(rel.oid(), inc, e.chain.chain_id)), "the pair's misses kept for the next attempt");
        }
    }

    /// G3 (Codex N3): a remembered refusal is asked again exactly as a fresh decision: under
    /// partition_by (grouping maps a run's inputs before its remembered refusal is asked), a run
    /// refused, its mappings dropped, and the budget then raised to exactly its need is admitted.
    /// The need holds the slot tables' growth (Codex I2), charged only by an attempt that must
    /// grow them: a first plan grows them for this backend, so the three plans after it all see
    /// tables with room and charge the same growth, none.
    #[pg_test]
    fn remembered_admission_matches_fresh() {
        interleaved("ra", 6);
        let rel = open_named("ra_idx");
        crate::view::forget(&rel);
        drop(plan_of("ra_idx", 1 << 40));
        crate::view::forget(&rel);
        assert_eq!(slot_growth("ra_idx"), 0, "the slot tables have room");
        let (p, _) = plan_of("ra_idx", 1 << 40);
        let Planned::Runs { runs, admitted: Some((k, a)), .. } = p else { panic!("{p:?}") };
        let members = runs[k].members.clone();
        let need = a.check(manifest_bytes_of("ra_idx")).unwrap();
        crate::view::forget(&rel);
        let (p, _) = plan_of("ra_idx", need + FIXED_BYTES - 1);
        let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
        assert!(runs.iter().any(|r| r.members == members && r.rejected == Some(Reason::OverBudget)), "refused a byte short: {runs:?}");
        crate::view::forget(&rel);
        let (p, _) = plan_of("ra_idx", need + FIXED_BYTES);
        let Planned::Runs { runs, admitted, .. } = p else { panic!("{p:?}") };
        let got = admitted.map(|(k, _)| runs[k].members.clone());
        assert_eq!(got, Some(members), "admitted at exactly its need: {runs:?}");
    }

    /// G4 (Codex N4): the mappings an index's planning opened go with its rejections when a ninth
    /// index is planned in the backend.
    #[pg_test]
    fn planner_slots_follow_eviction() {
        let names: Vec<String> = (0..9).map(|k| format!("ev{k}")).collect();
        for t in &names {
            segments_in(t, 2, 20);
        }
        for t in &names {
            let idx = format!("{t}_idx");
            crate::view::forget(&open_named(&idx));
            let (p, prepared) = plan_of(&idx, 1 << 40);
            assert!(matches!(p, Planned::Runs { admitted: Some(_), .. }), "{p:?}");
            drop(prepared);
        }
        let slots = |idx: &str| {
            let rel = open_named(idx);
            let inc = meta_of(idx).incarnation;
            manifest_of(idx).segments.iter().filter(|e| crate::view::slot_state(&rel, inc, e.chain.chain_id).is_some()).count()
        };
        assert_eq!(slots("ev0_idx"), 0, "the evicted index's planner mappings");
        assert_eq!(slots("ev8_idx"), 2, "the newest index keeps its own");
    }

    /// H3 (Codex N4): a plain REINDEX keeps the index's OID and gives it a new relfilenode; the
    /// mappings its planning put under the old one go when it plans again, so a backend that plans
    /// one index across repeated REINDEXes holds what one generation does.
    #[pg_test]
    fn planner_slots_follow_reindex() {
        // the build segment holds more live rows than the two flushes after it, so each
        // generation's run is the same two flushed segments
        Spi::run("CREATE TABLE rx (id serial, body text); INSERT INTO rx (body) SELECT 'w' || (i % 7) || ' b' || i FROM generate_series(1, 100) i; CREATE INDEX rx_idx ON rx USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        let oid = open_named("rx_idx").oid();
        let mut filenodes = HashSet::new();
        let mut held = Vec::new();
        for g in 0..4 {
            Spi::run("REINDEX INDEX rx_idx").unwrap();
            filenodes.insert(Spi::get_one::<i64>("SELECT pg_relation_filenode('rx_idx')::bigint").unwrap().unwrap());
            for s in 0..2 {
                Spi::run(&format!("INSERT INTO rx (body) SELECT 'w' || (i % 7) || ' g{g} s{s} r' || i FROM generate_series(1, 20) i")).unwrap();
                flush_all("rx_idx");
            }
            let (p, prepared) = plan_of("rx_idx", 1 << 40);
            let Planned::Runs { runs, admitted: Some((k, _)), .. } = p else { panic!("generation {g}: {p:?}") };
            assert_eq!(runs[k].members.len(), 2, "generation {g}: the two flushes");
            drop(prepared);
            held.push(crate::view::slot_counts(oid));
        }
        assert_eq!(filenodes.len(), 4, "each REINDEX a new relfilenode");
        assert!(held[0].1 == 2, "planning put its run's two mappings: {held:?}");
        assert!(held.iter().all(|&h| h == held[0]), "the backend's (slots, planner slots) after each generation, as after one: {held:?}");
    }

    /// G6 (Codex I7): a run refused at the engine's lower bound has paid for the bound's read of
    /// its inputs' term dictionaries: the examination counts each refused run's bytes twice (its
    /// checksums, then the read).
    #[pg_test]
    fn bound_read_charged() {
        segments_in("br", 3, 200);
        let rel = open_named("br_idx");
        crate::view::forget(&rel);
        let budget = planning_floor("br_idx") + headers("br_idx") + remembering("br_idx") + 1024;
        let (p, _, stats) = plan_stats_of("br_idx", budget);
        let examined = stats.examined;
        let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
        let refused: u64 = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).map(|r| r.bytes).sum();
        assert!(refused > 0, "{runs:?}");
        assert_eq!(examined, 2 * refused, "checksums and the bound's read, each refused run's bytes");
    }

    /// G8 (Codex N5): `test_merge_run` merges no input with an exclusion (it would publish the
    /// excluded rows): it refuses, and the index is as it was.
    #[pg_test]
    fn test_merge_run_refuses_excluded() {
        segments(2, 20);
        let dead: HashSet<u64> = row_ids("m", "id <= 3").into_iter().collect();
        bulk_delete("m_idx", &dead);
        let m = manifest_of("m_idx");
        assert!(m.segments[0].exclusion.is_some());
        let ids: Vec<String> = m.segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let q = format!("SELECT outcome FROM bitbm25.test_merge_run('m_idx'::regclass, ARRAY[{}]::int8[], false, 1::int8 << 40, 1::int8 << 30)", ids.join(","));
        let r = crate::diag::catching(|| Spi::get_one::<String>(&q).unwrap().unwrap());
        assert!(r.as_ref().is_err_and(|e| e.contains("exclusion")), "{r:?}");
        let after = manifest_of("m_idx");
        assert_eq!((after.segments.len(), after.segments[0].exclusion.is_some()), (2, true));
    }

    /// G8 (Codex N6): `test_merge_run` admits under its budget before it opens a mapping or
    /// prepares: at a budget of one byte, nothing is opened and its heap barely moves.
    #[pg_test]
    fn test_merge_run_admits_first() {
        Spi::run("CREATE TABLE wa (id serial, body text, doc jsonb); CREATE INDEX wa_idx ON wa USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO wa (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 2000) i")).unwrap();
            flush_all("wa_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('wa_idx'::regclass, 1000)").unwrap();
        crate::view::forget(&open_named("wa_idx"));
        let ids: Vec<String> = manifest_of("wa_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let before = probes();
        let r = Spi::get_two::<String, i64>(&format!("SELECT outcome, heap_peak FROM bitbm25.test_merge_run('wa_idx'::regclass, ARRAY[{}]::int8[], false, 1, 1::int8 << 30)", ids.join(","))).unwrap();
        let (outcome, peak) = (r.0.unwrap(), r.1.unwrap() as u64);
        assert_eq!(outcome, "no_run");
        assert_eq!(probes(), before, "nothing opened");
        assert!(peak < 1 << 20, "heap peak {peak}: prepared before it was admitted");
    }

    /// G8 (Codex M3): past the 64 new mappings an attempt may open, `test_merge_run` refuses with
    /// an error that says so (it panicked, naming a missing file).
    #[pg_test]
    fn test_merge_run_past_map_limit() {
        many_segments("ml", 65);
        crate::view::forget(&open_named("ml_idx"));
        let ids: Vec<String> = manifest_of("ml_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let q = format!("SELECT outcome FROM bitbm25.test_merge_run('ml_idx'::regclass, ARRAY[{}]::int8[], false, 1::int8 << 40, 1::int8 << 30)", ids.join(","));
        let r = crate::diag::catching(|| Spi::get_one::<String>(&q).unwrap().unwrap());
        assert!(r.as_ref().is_err_and(|e| e.contains("64 new mappings")), "{r:?}");
    }

    /// The prepared path merges an admitted run: one segment in place of its inputs, every row
    /// found as before.
    #[pg_test]
    fn merge_run_merges() {
        segments(3, 50);
        let before = (count("w1"), count("s2"));
        let (p, prepared) = plan_now(1 << 40);
        let Planned::Runs { admitted: Some((_, admission)), .. } = p else { panic!("{p:?}") };
        let rel = open_named("m_idx");
        let guard = merge_lock(&rel, true).unwrap();
        let (o, _) = crate::insert_merge::merge_run_taken(&rel, prepared.unwrap(), &admission, &guard);
        drop(guard);
        assert_eq!(o, Outcome::Merged);
        assert!(manifest_of("m_idx").segments.len() < 3);
        assert!(meta_of("m_idx").in_flight.is_empty());
        assert_eq!((count("w1"), count("s2")), before);
    }

    /// R8, I37: a run whose input's exclusion changed after planning is refused at the swap: the
    /// index as it was, the output's pages back, no claim left in flight. And the second
    /// admission check, at a manifest grown since, defers the same way.
    #[pg_test]
    fn merge_run_refused_cleans() {
        segments(3, 50);
        let (p, prepared) = plan_now(1 << 40);
        let Planned::Runs { admitted: Some((_, admission)), .. } = p else { panic!("{p:?}") };
        crate::test_helpers::exclusion_swap("m_idx", "m");
        let before: Vec<_> = manifest_of("m_idx").segments.iter().map(|s| (s.chain.chain_id, s.exclusion.map(|c| c.chain_id))).collect();
        let rel = open_named("m_idx");
        let guard = merge_lock(&rel, true).unwrap();
        let (o, taken) = crate::insert_merge::merge_run_taken(&rel, prepared.unwrap(), &admission, &guard);
        drop(guard);
        assert_eq!(o, Outcome::Refused);
        let after: Vec<_> = manifest_of("m_idx").segments.iter().map(|s| (s.chain.chain_id, s.exclusion.map(|c| c.chain_id))).collect();
        assert_eq!(after, before);
        assert!(meta_of("m_idx").in_flight.is_empty(), "the refused claim was published unused");
        let free = manifest_of("m_idx").free;
        assert!(!taken.pages.is_empty() && taken.pages.pages().all(|b| free.contains(b)), "each refused page is free: {:?} not all in {free:?}", taken.pages);

        // the second check: admitted at this manifest's size exactly, then the manifest grows
        segments_in("m2", 3, 50);
        let (p, prepared) = plan_of("m2_idx", 1 << 40);
        let Planned::Runs { admitted: Some((_, wide)), .. } = p else { panic!("{p:?}") };
        // the same inputs, the budget exactly what this manifest needs
        let e_now = manifest_bytes_of("m2_idx");
        let need = am_bytes(0, 0, e_now, wide.cap()).unwrap() + (10 << 20);
        let tight = Admission::new(need + FIXED_BYTES, wide.cap(), 10 << 20, 0, 0, wide.inputs().to_vec());
        assert!(tight.check(e_now).is_ok());
        Spi::run("INSERT INTO m2 (body) SELECT 'late ' || i FROM generate_series(1, 30) i").unwrap();
        flush_all("m2_idx");
        assert!(manifest_bytes_of("m2_idx") > e_now);
        let before: Vec<_> = manifest_of("m2_idx").segments.iter().map(|s| s.chain.chain_id).collect();
        let (gen, next) = (meta_of("m2_idx").generation, meta_of("m2_idx").next_chain_id);
        let rel = open_named("m2_idx");
        let guard = merge_lock(&rel, true).unwrap();
        let (o, taken) = crate::insert_merge::merge_run_taken(&rel, prepared.unwrap(), &tight, &guard);
        drop(guard);
        assert_eq!(o, Outcome::DeferredPlanning, "the manifest grew past what the admission holds");
        // the plan's refusal before the claim: no chain id, no claim, the manifest as it was
        assert_eq!(taken, Taken::default());
        assert_eq!((meta_of("m2_idx").generation, meta_of("m2_idx").next_chain_id), (gen, next));
        assert_eq!(manifest_of("m2_idx").segments.iter().map(|s| s.chain.chain_id).collect::<Vec<_>>(), before);
        assert!(meta_of("m2_idx").in_flight.is_empty());

        // the swap's check (I37, C16): admitted at the manifest's size when the output was
        // written, the manifest grown before the structure lock. The plan's refusal there: a chain
        // id and a claim taken, the claim given back under RELEASED_OWNER (`alloc::release`), no
        // manifest written, the generation unchanged
        segments_in("m3", 3, 50);
        let (p, prepared) = plan_of("m3_idx", 1 << 40);
        let Planned::Runs { admitted: Some((_, wide)), .. } = p else { panic!("{p:?}") };
        let e_now = manifest_bytes_of("m3_idx");
        let engine = 10 << 20;
        let at = |e: u64| am_bytes(0, 0, e, wide.cap()).unwrap() + engine;
        let tight = Admission::new(at(e_now) + FIXED_BYTES, wide.cap(), engine, 0, 0, wide.inputs().to_vec());
        assert!(tight.check(e_now).is_ok());
        fn grow(rel: &pgrx::PgRelation) {
            let _ = rel;
            Spi::run("INSERT INTO m3 (body) SELECT 'late ' || i FROM generate_series(1, 30) i").unwrap();
            flush_all("m3_idx");
        }
        BEFORE_SWAP.with(|h| h.set(Some(grow)));
        let rel = open_named("m3_idx");
        let (gen, next) = (meta_of("m3_idx").generation, meta_of("m3_idx").next_chain_id);
        let guard = merge_lock(&rel, true).unwrap();
        let (o, taken) = crate::insert_merge::merge_run_taken(&rel, prepared.unwrap(), &tight, &guard);
        drop(guard);
        assert_eq!(o, Outcome::DeferredPlanning);
        let m = meta_of("m3_idx");
        assert!(manifest_bytes_of("m3_idx") > e_now);
        assert_eq!(m.generation, gen + 1, "the flush's swap alone");
        assert_eq!(taken.chain_ids, 1, "the merge's chain id");
        assert!(m.next_chain_id > next + 1, "the merge's chain id and the flush's: {next} then {}", m.next_chain_id);
        let mine: Vec<_> = m.in_flight.iter().filter(|c| taken.pages.pages().all(|b| c.pages.contains(b))).collect();
        assert_eq!(mine.len(), 1, "the claim stays in flight: {:?}", m.in_flight);
        assert_eq!(mine[0].owner, crate::page::alloc::RELEASED_OWNER, "given back, for the next publishing swap to free");
        assert!(taken.pages.pages().all(|b| !manifest_of("m3_idx").free.contains(b)), "not freed by a manifest write");
    }

    /// R6: the merge lock asked for under the structure lock is refused (lock order).
    #[pg_test]
    fn merge_lock_after_structure_lock_refused() {
        segments(1, 5);
        let f = fields("SELECT bitbm25.test_merge_lock_order('m_idx'::regclass)");
        assert_eq!(f[0], "XX000", "{f:?}");
        assert!(f[1].contains("merge lock"), "{f:?}");
        // the other order is the rule
        let rel = open_named("m_idx");
        let m = merge_lock(&rel, true).unwrap();
        let s = crate::page::manifest::structure_lock(&rel, true).unwrap();
        drop(s);
        drop(m);
    }

    /// R31: a mapping is verified once per slot; a slot mapped again (a query's, unverified)
    /// carries a new token, and is checksummed again before maintenance uses it.
    #[pg_test]
    fn verified_open_reverifies_new_mappings() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let e = manifest_of("m_idx").segments[0].clone();
        crate::view::forget(&rel);
        let Opened::Verified(v1) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, crate::cache::Scope::File, &|| false) else { panic!("not verified") };
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id), Some((true, v1.token())));
        assert_eq!(v1.segment().checksum(&|| false).unwrap(), (e.chain.bytes, e.header_crc));
        crate::view::forget(&rel);
        assert!(count("w1") > 0); // a query maps it, unverified
        let (verified, t2) = crate::view::slot_state(&rel, inc, e.chain.chain_id).expect("mapped by the query");
        assert!(!verified && t2 != v1.token(), "a new slot, a new token");
        let Opened::Verified(v2) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, crate::cache::Scope::File, &|| false) else { panic!("not verified") };
        assert_eq!(v2.token(), t2);
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id), Some((true, t2)));
    }

    /// R31: a cache file whose bytes are another segment's (a header-valid file) is found by the
    /// bulk delete's verification, rebuilt from the pages, and the right rows are excluded.
    #[pg_test]
    fn bulk_delete_damaged_tid() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let m = manifest_of("m_idx");
        let (a, b) = (&m.segments[0], &m.segments[1]);
        let (pa, pb) = (crate::cache::segment_path(&rel, inc, a), crate::cache::segment_path(&rel, inc, b));
        std::fs::copy(&pb, &pa).unwrap();
        crate::view::forget(&rel);
        let dead: HashSet<u64> = row_ids("m", "id <= 5").into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &dead);
        assert_eq!(removed as usize, dead.len(), "the rows of the first segment, from its own bytes");
        let seg = bitbm25::Segment::open(&pa).unwrap();
        assert_eq!(seg.checksum(&|| false).unwrap(), (a.chain.bytes, a.header_crc), "the file was rebuilt");
    }

    /// A table `p` with analyzed rows in its pending list (none flushed), three text fields. Small
    /// rows reach every reservation site; each pass polls once, at its start.
    fn pending_rows() {
        Spi::run("CREATE TABLE p (id serial, a text, b text, c text); CREATE INDEX p_idx ON p USING bitbm25 (a, b, c) WITH (max_mutable_segment_size = 67108864, pending_analyzed = true, positions = true)").unwrap();
        Spi::run("INSERT INTO p (a, b, c) SELECT 'alpha ' || i, 'beta ' || (i % 3), 'gamma delta ' || i FROM generate_series(1, 40) i").unwrap();
        assert_eq!(manifest_of("p_idx").segments.len(), 0);
    }

    const PENDING_QUERY: &str = "SELECT count(*) FROM p WHERE a ==> 'alpha'";

    /// Every (pass, site) pair the pending query's builds (pass1, pass2) and `verify`'s check
    /// (check) reach, from the engine's counts of their last runs on this backend.
    fn reached() -> Vec<(&'static str, &'static str)> {
        crate::view::forget(&open_named("p_idx"));
        Spi::get_one::<i64>(PENDING_QUERY).unwrap();
        Spi::run("SELECT bitbm25.verify('p_idx'::regclass)").unwrap();
        bitbm25::oracle::reservation_counts().into_iter().filter(|c| c.2 > 0).map(|c| (c.0, c.1)).collect()
    }

    /// I11, I20, I34: a reservation refused in any pass of an analyzed row's expansion is
    /// PostgreSQL's `out of memory` (53200), not `index-corrupted`; the session goes on, and with
    /// the setting reset the statement succeeds.
    #[pg_test]
    fn pending_oom_is_53200() {
        pending_rows();
        let pairs = reached();
        for pass in ["check", "pass1", "pass2"] {
            assert!(pairs.iter().any(|p| p.0 == pass), "{pass} reached: {pairs:?}");
        }
        assert!(pairs.contains(&("pass2", "lexicon_key")), "a three-field schema's key: {pairs:?}");
        for (pass, site) in &pairs {
            Spi::run(&format!("SET bitbm25.test_fail_reservation = '{pass}:{site}:1'")).unwrap();
            crate::view::forget(&open_named("p_idx"));
            let sql = if *pass == "check" { "SELECT bitbm25.verify('p_idx'::regclass)" } else { PENDING_QUERY };
            let f = fields(sql);
            assert_eq!(f[0], "53200", "{pass}:{site}: {f:?}");
            Spi::run("RESET bitbm25.test_fail_reservation").unwrap();
            crate::view::forget(&open_named("p_idx"));
            assert_eq!(Spi::get_one::<i64>(PENDING_QUERY).unwrap(), Some(40));
        }
    }

    /// The SQLSTATE `sql` raises, a cancel included (plpgsql's OTHERS leaves query_canceled out).
    fn sqlstate_with_cancel(sql: &str) -> String {
        Spi::run(&format!(
            "CREATE OR REPLACE FUNCTION pg_temp.state() RETURNS text LANGUAGE plpgsql AS $f$
             BEGIN EXECUTE {}; RETURN 'none';
             EXCEPTION WHEN query_canceled THEN RETURN '57014'; WHEN OTHERS THEN RETURN SQLSTATE; END $f$",
            pgrx::spi::quote_literal(sql)
        ))
        .unwrap();
        Spi::get_one::<String>("SELECT pg_temp.state()").unwrap().unwrap()
    }

    /// I11, I20: a cancel at a poll of any pass (its first: a small row's passes poll once) ends
    /// the statement as a cancel (57014), not as corruption, and the session goes on.
    #[pg_test]
    fn pending_expansion_cancels() {
        pending_rows();
        for pass in ["check", "pass1", "pass2"] {
            Spi::run(&format!("SET bitbm25.test_cancel_in_expansion = '{pass}:1'")).unwrap();
            crate::view::forget(&open_named("p_idx"));
            let sql = if pass == "check" { "SELECT bitbm25.verify('p_idx'::regclass)" } else { PENDING_QUERY };
            assert_eq!(sqlstate_with_cancel(sql), "57014", "{pass}");
            Spi::run("RESET bitbm25.test_cancel_in_expansion").unwrap();
        }
        crate::view::forget(&open_named("p_idx"));
        assert_eq!(Spi::get_one::<i64>(PENDING_QUERY).unwrap(), Some(40));
    }

    /// I38: a disarmed temporary name frees its path (`std::mem::forget` leaked it).
    #[pg_test]
    fn temp_disarm_frees_path() {
        let retained = crate::cache::heap_after_disarming(1000);
        assert!(retained < 4096, "{retained} bytes retained by 1000 disarmed names");
    }

    /// I38: an attempt's peak keeps its first phase's (the manifest decode's) when the next phase
    /// starts from a lower base after pruning.
    #[pg_test]
    fn attempt_scope_keeps_first_phase() {
        let mut scope = crate::measure::AttemptScope::open();
        let big = vec![1u8; 1 << 20];
        std::hint::black_box(&big);
        drop(big);
        scope.pruned(0);
        let small = vec![1u8; 100 << 10];
        std::hint::black_box(&small);
        drop(small);
        assert!(scope.peak() >= 1 << 20, "peak {} lost the first phase", scope.peak());
    }

    /// I38 (F18): the Rust heap a mapping retains is its header's metadata, reported apart from
    /// its mapped bytes, and the bound is tight: two segments whose 200 fields carry 1.5 KiB
    /// analyzer texts each retain what `metadata_bytes` says, within 16 KiB for both slots' own
    /// bookkeeping.
    #[pg_test]
    fn mappings_report_retained_heap() {
        wide_index("mr", 200, 2, 20);
        let rel = open_named("mr_idx");
        crate::view::forget(&rel);
        let before = crate::measure::live_heap();
        assert!(Spi::get_one::<i64>("SELECT count(*) FROM mr WHERE body ==> 'w1'").unwrap().unwrap() > 0);
        let (n, mapped, meta) = Spi::get_three::<i64, i64, i64>("SELECT slots, mapped_bytes, metadata_bytes FROM bitbm25.measure_mappings('mr_idx'::regclass)").unwrap();
        let (n, mapped, meta) = (n.unwrap(), mapped.unwrap(), meta.unwrap());
        assert_eq!(n, 2);
        let total: u64 = manifest_of("mr_idx").segments.iter().map(|s| s.chain.bytes).sum();
        assert_eq!(mapped as u64, total);
        assert!(meta > 256 << 10, "wide headers: metadata {meta}");
        let grew = crate::measure::live_heap().saturating_sub(before) as i64;
        assert!(grew >= meta && grew <= meta + (16 << 10), "the mappings retain their metadata: grew {grew}, metadata {meta}");
    }

    // ---- fix round 1 ----

    /// The metadata every segment's header of `index` opens to (A3), from its cache file.
    fn headers(index: &str) -> u64 {
        let rel = open_named(index);
        let inc = meta_of(index).incarnation;
        manifest_of(index).segments.iter().map(|e| bitbm25::Segment::metadata_bytes(&std::fs::read(crate::cache::segment_path(&rel, inc, e)).unwrap()).unwrap()).sum()
    }

    fn probes() -> u64 {
        crate::cache::PROBES.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn checksummed() -> u64 {
        crate::cache::CHECKSUMMED.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// What remembering a refusal of each of `index`'s runs (at most one an entry) grows the
    /// continuation's tables by from their state now, as an attempt charges it (Task 10 fix 4).
    fn remembering(index: &str) -> u64 {
        REJECTIONS.with(|r| r.borrow().over_growth(manifest_of(index).segments.len()))
    }

    /// Planning's own cost at the manifest's size now, the slot tables' growth an attempt admits
    /// with it (`slot_growth`), and FIXED_BYTES.
    fn planning_floor(index: &str) -> u64 {
        (K_READ + K_PLAN) * manifest_bytes_of(index) + slot_growth(index) + FIXED_BYTES
    }

    /// What this backend's slot tables would grow by for an attempt on `index` now (Codex I2).
    fn slot_growth(index: &str) -> u64 {
        crate::view::Room::of(open_named(index).oid(), INSERT_MAP_LIMIT).bytes()
    }

    /// The admitted run of `index` under `budget`, merged through `merge_run` (the merge lock held).
    fn merge_admitted(index: &str, budget: u64) -> Option<Outcome> {
        let (p, prepared) = plan_of(index, budget);
        let Planned::Runs { admitted: Some((_, admission)), .. } = p else { return None };
        let rel = open_named(index);
        let guard = merge_lock(&rel, true).unwrap();
        let (o, _) = crate::insert_merge::merge_run_taken(&rel, prepared.unwrap(), &admission, &guard);
        drop(guard);
        Some(o)
    }

    /// 190 stop words of 8 encoded bytes: an analyzer text of 1.5 KiB, the most one index
    /// option clause holds (1,536 bytes).
    fn long_stoplist() -> String {
        (0..190).map(|k| format!("w{k:04}")).collect::<Vec<_>>().join(" ")
    }

    /// A table `t` whose index has `paths` jsonb number paths (a field and three columns each),
    /// every field's analyzer text 1.5 KiB, and `n` segments of `rows` rows flushed after them.
    fn wide_index(t: &str, paths: i32, n: usize, rows: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, doc jsonb); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864, stopword_list = '{}')", long_stoplist())).unwrap();
        Spi::run(&format!("SELECT bitbm25.test_widen_paths('{t}_idx'::regclass, {paths})")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// F1 (A3): an input's header is admitted from its bytes before anything is built from them.
    /// Two segments whose 1,000 fields each carry 1.5 KiB analyzer texts, under a budget past
    /// planning's cost but short of one header: planning probes a file, builds nothing from it,
    /// and admits nothing.
    #[pg_test]
    fn header_admitted_before_open() {
        wide_index("h", 1000, 2, 20);
        let rel = open_named("h_idx");
        crate::view::forget(&rel);
        let e = manifest_of("h_idx").segments[1].clone();
        let path = crate::cache::segment_path(&rel, meta_of("h_idx").incarnation, &e);
        let header = bitbm25::Segment::metadata_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert!(header > 2 << 20, "a wide header: {header} bytes");
        let budget = planning_floor("h_idx") + header / 2;
        let before = probes();
        let scope = crate::measure::AttemptScope::open();
        let (p, prepared) = plan_of("h_idx", budget);
        let peak = scope.peak() as u64;
        assert!(prepared.is_none(), "{p:?}");
        assert!(peak < header, "nothing built before its header was admitted: peak {peak}, header {header}");
        assert!(probes() > before, "the header was read from a probe");
    }

    /// F1: a mapping a query left in this backend's slot is the inserter's too: no file opened.
    #[pg_test]
    fn planning_reuses_slots() {
        segments(3, 50);
        crate::view::forget(&open_named("m_idx"));
        assert!(count("w1") > 0); // the query maps every segment
        let before = probes();
        let (p, prepared) = plan_now(1 << 40);
        assert!(matches!(p, Planned::Runs { admitted: Some(_), .. }) && prepared.is_some(), "{p:?}");
        assert_eq!(probes(), before, "the slots' mappings, reused");
    }

    /// F1 (A1, A2): the manifest's decode and the candidates over it, measured, within planning's
    /// charge at 200 entries.
    #[pg_test]
    fn planning_cost_covers_decode() {
        many_segments("d", 200);
        let rel = open_named("d_idx");
        let meta = meta_of("d_idx");
        let scope = crate::measure::AttemptScope::open();
        let entries = crate::page::manifest::read_manifest(&rel, &meta).segments;
        let runs = candidates(&entries, &Groups::all(entries.len()), Some(1 << 30), 0.5, 0, Who::Inserter, never).unwrap();
        let peak = scope.peak() as u64;
        std::hint::black_box((&entries, &runs));
        let charge = (K_READ + K_PLAN) * meta.manifest.bytes;
        assert!(peak <= charge, "decode and candidates peaked at {peak}, charged {charge} ({} entries, {} bytes)", entries.len(), meta.manifest.bytes);
    }

    /// A table `t` whose index holds `n` one-row segments.
    fn many_segments(t: &str, n: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body) VALUES ('w s{s}')")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// F1 (A1, A2): the encoded manifest is admitted before it is decoded: under a budget one
    /// byte short of planning's cost at 200 entries, planning decodes nothing (its heap peak far
    /// under the decode's own).
    #[pg_test]
    fn manifest_admitted_before_decode() {
        many_segments("md", 200);
        let rel = open_named("md_idx");
        let meta = meta_of("md_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let scope = crate::measure::AttemptScope::open();
        let m = crate::page::manifest::read_manifest(&rel, &meta);
        let decode = scope.peak();
        drop(m);
        drop(scope);
        let budget = (K_READ + K_PLAN) * meta.manifest.bytes + FIXED_BYTES - 1;
        let scope = crate::measure::AttemptScope::open();
        let (p, _) = plan(&rel, &desc, &meta, budget, never, &mut PlanStats::default(), &mut |_| {});
        let peak = scope.peak();
        assert!(matches!(p, Planned::Deferred(PlanningRefused::OverBudget { .. })), "{p:?}");
        assert!(peak < decode / 4, "planning's peak {peak} against the decode's {decode}: decoded before it was admitted");
    }

    /// The range each segment of `index` lies in (None: it spans ranges), from verified parts.
    fn ranges_of(index: &str) -> Vec<Option<u16>> {
        let rel = open_named(index);
        let v = crate::view::open_view(&rel);
        let r = v.desc.ranges.clone().expect("ranges");
        let cols = v.desc.key_columns();
        v.parts.iter().map(|p| r.place(&cols.iter().map(|&c| p.segment.column_bounds(c as u16)).collect::<Vec<_>>())).collect()
    }

    /// A partitioned table `t`: 6,400 rows over 64 tenants, four ranges, then `rounds` flushes
    /// alternating between the first range's tenants and the last's.
    fn interleaved(t: &str, rounds: usize) {
        Spi::run(&format!(
            "CREATE TABLE {t} (id int, tenant int, body text);
             INSERT INTO {t} SELECT i, i % 64, 'w' || (i % 7) || ' t' || (i % 300) FROM generate_series(1, 6400) i;
             CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', max_mutable_segment_size = 67108864)"
        ))
        .unwrap();
        for k in 0..rounds {
            let base = if k % 2 == 0 { 0 } else { 48 };
            let from = 10_000 + k * 100;
            Spi::run(&format!("INSERT INTO {t} SELECT i, {base} + i % 16, 'w' || (i % 7) || ' n' || i FROM generate_series({from}, {from} + 49) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// F3: under partition_by the inserter groups by verified bounds, as VACUUM does: no run it
    /// would merge spans two ranges.
    #[pg_test]
    fn grouping_uses_verified_bounds() {
        interleaved("pi", 6);
        let placed = ranges_of("pi_idx");
        assert!(placed.iter().all(Option::is_some), "each flushed segment within one range: {placed:?}");
        let (p, _) = plan_of("pi_idx", 1 << 40);
        let Planned::Runs { runs, admitted, .. } = p else { panic!("{p:?}") };
        let open: Vec<&Run> = runs.iter().filter(|r| r.rejected.is_none()).collect();
        assert!(!open.is_empty() && admitted.is_some(), "{runs:?}");
        for r in open {
            let first = placed[r.members[0]];
            assert!(r.members.iter().all(|&i| placed[i] == first), "run {:?} spans ranges: {:?}", r.members, r.members.iter().map(|&i| placed[i]).collect::<Vec<_>>());
        }
        // VACUUM's grouping, over a file whose bytes are another range's segment: rebuilt first,
        // so its merges stay within ranges too
        let rel = open_named("pi_idx");
        let m = manifest_of("pi_idx");
        let n = m.segments.len();
        let inc = meta_of("pi_idx").incarnation;
        std::fs::copy(crate::cache::segment_path(&rel, inc, &m.segments[n - 2]), crate::cache::segment_path(&rel, inc, &m.segments[n - 1])).unwrap();
        crate::view::forget(&rel);
        crate::test_helpers::cleanup("pi_idx");
        let after = ranges_of("pi_idx");
        assert!(after.iter().all(Option::is_some), "every segment within one range after VACUUM: {after:?}");
    }

    /// F4: the inserter's cap is min(4 × flush_bytes, max_merged_segment_size × 1024): two 3 MiB
    /// segments at a 1 MiB flush threshold are not one run.
    #[pg_test]
    fn insert_cap_splits() {
        Spi::run("CREATE TABLE c3 (id serial, body text); CREATE INDEX c3_idx ON c3 USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2u64 {
            Spi::run(&format!("INSERT INTO c3 (body) SELECT bitbm25.test_entropy_text({s} * 100000 + i, 1024) FROM generate_series(1, 3000) i")).unwrap();
            flush_all("c3_idx");
        }
        let m = manifest_of("c3_idx");
        assert!(m.segments.iter().all(|e| e.chain.bytes > 2 << 20), "{:?}", m.segments.iter().map(|e| e.chain.bytes).collect::<Vec<_>>());
        Spi::run("ALTER INDEX c3_idx SET (max_mutable_segment_size = 1048576)").unwrap();
        let (p, prepared) = plan_of("c3_idx", 1 << 40);
        let Planned::Runs { runs, admitted, .. } = p else { panic!("{p:?}") };
        assert!(runs.iter().all(|r| r.members.len() < 2), "no run of both, refused or not: past 4 MiB: {runs:?}");
        assert!(admitted.is_none() && prepared.is_none());
    }

    /// F4: with no max_merged_segment_size the output's limit is the insert cap, never twice the
    /// inputs: two small segments merged under 1,000 new paths (a far wider output) merge.
    #[pg_test]
    fn run_not_refused_for_twice_inputs() {
        Spi::run("CREATE TABLE tw (id serial, body text, doc jsonb); CREATE INDEX tw_idx ON tw USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO tw (body) SELECT 'w s{s} r' || i FROM generate_series(1, 3) i")).unwrap();
            flush_all("tw_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('tw_idx'::regclass, 1000)").unwrap();
        assert_eq!(merge_admitted("tw_idx", 1 << 40), Some(Outcome::Merged));
        assert_eq!(manifest_of("tw_idx").segments.len(), 1);
    }

    /// F5: `over` keeps only runs whose inputs are all still current: many flushes, each refused
    /// at its bound, leave no more remembered runs than the manifest has candidates.
    #[pg_test]
    fn rejections_bounded_after_flushes() {
        segments(2, 200);
        let oid = open_named("m_idx").oid();
        let mut refused = 0;
        for k in 0..12 {
            Spi::run(&format!("INSERT INTO m (body) SELECT 'w' || (i % 7) || ' k{k} r' || i FROM generate_series(1, 200) i")).unwrap();
            flush_all("m_idx");
            let (p, _) = plan_now(planning_floor("m_idx") + headers("m_idx") + remembering("m_idx") + 1024);
            let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
            refused = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count();
        }
        assert!(refused > 0);
        let kept = REJECTIONS.with(|r| r.borrow().over_count(oid));
        assert!(kept <= refused, "{kept} remembered over {refused} current refusals");
    }

    /// F5: an affordable older pair behind 32 remembered over-budget pairs is reached: remembered
    /// refusals are answered before any file is opened, so the map limit isn't spent on them.
    #[pg_test]
    fn older_pair_reached() {
        Spi::run("CREATE TABLE op (id serial, body text); CREATE INDEX op_idx ON op USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..66 {
            Spi::run(&format!("INSERT INTO op (body) SELECT 'w' || (i % 7) || ' s{s} r' || i || ' ' || md5(i::text) FROM generate_series(1, 600) i")).unwrap();
            flush_all("op_idx");
        }
        let m = manifest_of("op_idx");
        let avg = m.segments.iter().map(|e| e.chain.bytes).sum::<u64>() / 66;
        let kb = (avg * 5 / 2).div_ceil(1024).max(64);
        assert!(avg * 3 > kb * 1024 && avg * 2 < kb * 1024, "segments of {avg} bytes, cap {kb} kB: pairs");
        Spi::run(&format!("ALTER INDEX op_idx SET (max_mutable_segment_size = 67108864, max_merged_segment_size = {kb})")).unwrap();
        let rel = open_named("op_idx");
        let meta = meta_of("op_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let runs = candidates(&m.segments, &Groups::all(66), Some(kb * 1024), 0.5, 0, Who::Inserter, never).unwrap();
        let open: Vec<&Run> = runs.iter().filter(|r| r.rejected.is_none()).collect();
        assert_eq!(open.len(), 33, "{runs:?}");
        assert!(open.iter().all(|r| r.members.len() == 2));
        // a previous attempt refused the newest 32
        REJECTIONS.with(|r| {
            let mut r = r.borrow_mut();
            r.planned(rel.oid());
            for run in &open[..32] {
                r.over(RejectionKey::of(rel.oid(), meta.incarnation, &m.segments, run, desc.id()), u64::MAX / 4, 0);
            }
        });
        crate::view::forget(&rel);
        let (p, prepared) = plan_of("op_idx", 1 << 40);
        let Planned::Runs { runs, admitted: Some((k, _)), .. } = p else { panic!("the older pair was not reached: {p:?}") };
        assert_eq!(runs[k].members, open[32].members);
        assert!(prepared.is_some());
    }

    /// F6 (Codex I1): a header-valid cache file of another segment, under an entry with an
    /// exclusion, is verified, rebuilt and used by VACUUM's paths, never refused as the wrong
    /// segment's exclusion.
    #[pg_test]
    fn foreign_file_under_exclusion_rebuilt() {
        segments(2, 20);
        let dead: HashSet<u64> = row_ids("m", "id <= 3").into_iter().collect();
        bulk_delete("m_idx", &dead);
        let m = manifest_of("m_idx");
        assert!(m.segments[0].exclusion.is_some());
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let (pa, pb) = (crate::cache::segment_path(&rel, inc, &m.segments[0]), crate::cache::segment_path(&rel, inc, &m.segments[1]));
        std::fs::copy(&pb, &pa).unwrap();
        crate::view::forget(&rel);
        let more: HashSet<u64> = row_ids("m", "id between 4 and 5").into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &more);
        assert_eq!(removed as usize, more.len());
        let seg = bitbm25::Segment::open(&pa).unwrap();
        assert_eq!(seg.checksum(&|| false).unwrap(), (m.segments[0].chain.bytes, m.segments[0].header_crc), "rebuilt from its pages");
        crate::view::forget(&rel);
        crate::test_helpers::cleanup("m_idx");
    }

    /// F6: VACUUM verifies only what it uses: a cleanup with nothing to merge checksums nothing,
    /// and a file a VACUUM builds is verified by its own build, never read again.
    #[pg_test]
    fn vacuum_verification_scoped() {
        segments(3, 20);
        crate::test_helpers::cleanup("m_idx");
        assert_eq!(manifest_of("m_idx").segments.len(), 1, "merged");
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        let before = checksummed();
        crate::test_helpers::cleanup("m_idx");
        assert_eq!(checksummed(), before, "nothing to merge: nothing read");
        // the file gone: the bulk delete builds it and uses that build's mapping, verified
        let e = manifest_of("m_idx").segments[0].clone();
        let inc = meta_of("m_idx").incarnation;
        std::fs::remove_file(crate::cache::segment_path(&rel, inc, &e)).unwrap();
        crate::view::forget(&rel);
        let dead: HashSet<u64> = row_ids("m", "id <= 2").into_iter().collect();
        let before = checksummed();
        bulk_delete("m_idx", &dead);
        assert_eq!(checksummed(), before, "a file VACUUM built is not read again");
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id).map(|s| s.0), Some(true), "and its slot is verified");
        // a fresh backend's bulk delete reads each segment's header and ids section once (where
        // each file's format 7 header puts them, read here), nothing else, and leaves every slot
        // unverified: a merge still checksums the whole file
        Spi::run("INSERT INTO m (body) SELECT 'w' || (i % 7) || ' s9 r' || i FROM generate_series(1, 300) i").unwrap();
        flush_all("m_idx");
        let m = manifest_of("m_idx");
        assert_eq!(m.segments.len(), 2);
        let want: u64 = m.segments.iter().map(|s| header_and_ids(&crate::cache::segment_path(&rel, inc, s))).sum();
        assert!(want < m.segments.iter().map(|s| s.chain.bytes).sum::<u64>(), "a part of the files: {want} bytes of {m:?}");
        crate::view::forget(&rel);
        let dead: HashSet<u64> = row_ids("m", "id <= 4").into_iter().collect();
        let before = checksummed();
        bulk_delete("m_idx", &dead);
        assert_eq!(checksummed() - before, want, "the bulk delete reads each segment's header and ids once");
        for s in &m.segments {
            assert_eq!(crate::view::slot_state(&rel, inc, s.chain.chain_id).map(|s| s.0), Some(false), "segment {}'s slot left unverified", s.chain.chain_id);
        }
    }

    /// The cache file at `path` as its format 7 header lays it out: where the header ends (its
    /// checksum included), and the (offset, bytes) of section `kind` of field 0.
    fn file_layout(path: &std::path::Path, kind: u16) -> (u64, (u64, u64)) {
        let b = std::fs::read(path).unwrap();
        let (u16_at, u32_at, u64_at) = (|o: usize| u16::from_le_bytes([b[o], b[o + 1]]), |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize, |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()));
        let (fields, columns, sections) = (u16_at(52) as usize, u16_at(54) as usize, u32_at(12));
        let table = 64 + 64 * fields + 8 * columns;
        let e = (0..sections).map(|k| table + 32 * k).find(|&e| (u16_at(e), u16_at(e + 2)) == (kind, 0)).unwrap_or_else(|| panic!("no section of kind {kind}"));
        ((table + 32 * sections + 4) as u64, (u64_at(e + 8), u64_at(e + 16)))
    }

    /// The bytes of the cache file at `path` that a bulk delete's check reads: the header and the
    /// ids section (kind 4).
    fn header_and_ids(path: &std::path::Path) -> u64 {
        let (head, (_, ids)) = file_layout(path, 4);
        head + ids
    }

    /// Task 9 follow-up: a damaged byte in a section a bulk delete doesn't read (the postings,
    /// kind 3) passes its check, and the rows excluded are exactly the dead ones, from the intact
    /// ids; the slot stays unverified, so the checks of every byte still find the damage:
    /// `bitbm25.verify` reports it, and a merge's input check removes the file.
    #[pg_test]
    fn bulk_delete_unread_damage() {
        segments(1, 1000);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let e = manifest_of("m_idx").segments[0].clone();
        let path = crate::cache::segment_path(&rel, inc, &e);
        let (_, (off, len)) = file_layout(&path, 3);
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, {}, NULL, NULL)", e.chain.chain_id, off + len / 2)).unwrap();
        crate::view::forget(&rel);
        let dead: HashSet<u64> = row_ids("m", "id <= 5").into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &dead);
        assert_eq!(removed as usize, dead.len());
        assert_eq!(crate::view::slot_state(&rel, inc, e.chain.chain_id).map(|s| s.0), Some(false), "the slot left unverified");
        let f = fields("SELECT bitbm25.verify('m_idx'::regclass)");
        assert_eq!(f[0], "XX001", "verify reports the damaged file: {f:?}");
        assert!(matches!(crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, crate::cache::Scope::File, &|| false), Opened::Damaged), "a merge's input check finds it");
        assert!(!path.exists(), "and removes it");
        // rebuilt from its pages by the next query: every row but the dead ones
        crate::view::forget(&rel);
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM m WHERE body ==> 's0'").unwrap(), Some(995));
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM m WHERE body ==> 's0' AND id <= 5").unwrap(), Some(0));
        assert_eq!(manifest_of("m_idx").segments[0].excluded, 5);
    }

    /// F12 (C4): an engine OutOfMemory without a payload is PostgreSQL's `out of memory`, and a
    /// full disk is `disk full`.
    #[pg_test]
    fn engine_kinds_mapped() {
        assert_eq!(fields("SELECT bitbm25.test_raise_engine('out_of_memory')")[0], "53200");
        assert_eq!(fields("SELECT bitbm25.test_raise_engine('storage_full')")[0], "53100");
    }

    /// F14 (Codex M1): an attempt's scope never resets the outer heap scope's peak.
    #[pg_test]
    fn attempt_scope_keeps_outer_peak() {
        Spi::run("SELECT bitbm25.measure_heap_scope(true)").unwrap();
        let live = crate::measure::live_heap() as i64;
        let big = vec![1u8; 4 << 20];
        std::hint::black_box(&big);
        drop(big);
        let _scope = crate::measure::AttemptScope::open();
        let peak = Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
        assert!(peak >= live + (4 << 20), "the outer peak {peak} lost what it saw (live {live})");
    }

    /// F13 (I6): VACUUM still merges (positive control).
    #[pg_test]
    fn merge_all_still_merges() {
        segments(3, 20);
        crate::test_helpers::cleanup("m_idx");
        assert!(manifest_of("m_idx").segments.len() < 3);
        assert_eq!(count("w1"), Spi::get_one::<i64>("SELECT count(*) FROM m WHERE body LIKE 'w1 %'").unwrap().unwrap());
    }

    fn rows_of(index: &str) -> Vec<(u64, u64)> {
        manifest_of(index).segments.iter().map(|e| (e.rows, e.excluded)).collect()
    }

    /// F13 (I6): VACUUM's dynamic count, an all-dead run and a skipped run give W0's merges and
    /// final manifest (vacuum.rs at 344dcb8, worked through by hand below).
    #[pg_test]
    fn merge_all_dynamic_kept() {
        // target_segment_count 4 over six equal segments: W0 merges the newest three (6 + 1 − 4),
        // then the four left form one plan run that trimming leaves under two members: done
        Spi::run("CREATE TABLE dk (id serial, body text); CREATE INDEX dk_idx ON dk USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, target_segment_count = 4)").unwrap();
        for s in 0..6 {
            Spi::run(&format!("INSERT INTO dk (body) SELECT 'w s{s} r' || i FROM generate_series(1, 20) i")).unwrap();
            flush_all("dk_idx");
        }
        crate::test_helpers::cleanup("dk_idx");
        assert_eq!(rows_of("dk_idx"), vec![(20, 0), (20, 0), (20, 0), (60, 0)]);
        // an all-dead run: the newest two's rows all deleted; W0 drops that run, merging nothing
        segments_in("ad", 3, 20);
        let dead: HashSet<u64> = row_ids("ad", "id > 20").into_iter().collect();
        bulk_delete("ad_idx", &dead);
        crate::test_helpers::cleanup("ad_idx");
        let left = rows_of("ad_idx");
        assert_eq!(left.iter().map(|r| r.0 - r.1).sum::<u64>(), 20, "{left:?}");
        assert!(left.iter().all(|r| r.0 > r.1), "no all-dead segment left: {left:?}");
        // a skipped run: admission (its need over maintenance_work_mem, which at 64 kB is under
        // FIXED_BYTES alone) leaves it, and the loop ends with the manifest as it was
        segments_in("sk", 3, 200);
        let before = rows_of("sk_idx");
        Spi::run("SET maintenance_work_mem = '64kB'").unwrap();
        crate::test_helpers::cleanup("sk_idx");
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert_eq!(rows_of("sk_idx"), before);
    }

    /// Task 10 fix 5 (E2): VACUUM admits its merges with the inserter's rule. Two segments built
    /// before the schema widened by 1000 paths (each a field and three columns): sized from the
    /// inputs alone (W0's `memory_needed`) their merge is far under what it needs under the
    /// current schema, the engine's estimate (E1–E12) with the access method's terms (A1–A6,
    /// `am_bytes`) and FIXED_BYTES. With `maintenance_work_mem` between the two VACUUM leaves the
    /// run, as the inserter does (RED: it merged, sized by the inputs); with 1 MiB over the need it
    /// merges. Logs the numbers and VACUUM's measured peak.
    #[pg_test]
    fn vacuum_admission_widened() {
        Spi::run("CREATE TABLE wv (id serial, body text, doc jsonb); CREATE INDEX wv_idx ON wv USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO wv (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 2000) i")).unwrap();
            flush_all("wv_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('wv_idx'::regclass, 1000)").unwrap();
        let rel = open_named("wv_idx");
        let v = crate::view::open_view(&rel);
        let merge = || bitbm25::Merge::in_schema(std::sync::Arc::new(v.desc.engine_schema()), v.parts.clone()).unwrap();
        let w0 = merge().memory_needed() as u64;
        // SAFETY: the index's catalog row.
        let scratch = crate::build::scratch_dir(unsafe { (*(*rel.as_ptr()).rd_rel).reltablespace });
        let estimate = merge().scratch(&scratch.0).prepare().unwrap().estimate().unwrap();
        let inputs: u64 = v.parts.iter().map(|p| p.segment.held_metadata_bytes().unwrap()).sum();
        let need = estimate + am_bytes(inputs, 0, manifest_bytes_of("wv_idx"), 0).unwrap() + FIXED_BYTES;
        drop(v);
        assert!(w0 + (2 << 20) < need, "the inputs alone size it under its need: W0 {w0}, need {need}");
        let between = (w0 + need) / 2;
        Spi::run(&format!("SET maintenance_work_mem = '{}kB'", between / 1024)).unwrap();
        let (p, _) = plan_of("wv_idx", budget());
        assert!(matches!(&p, Planned::Deferred(_)) || matches!(&p, Planned::Runs { admitted: None, .. }), "the inserter refuses it: {p:?}");
        crate::test_helpers::cleanup("wv_idx");
        assert_eq!(manifest_of("wv_idx").segments.len(), 2, "VACUUM leaves it too, at {between} bytes (W0 {w0}, need {need})");
        let peak = cleanup_at("wv_idx", need + (1 << 20) + 1023);
        pgrx::log!("vacuum_admission_widened: W0 memory_needed {w0}, engine estimate {estimate}, need {need}, left at {between}; VACUUM's measured peak above live {peak}");
        assert_eq!(manifest_of("wv_idx").segments.len(), 1, "with 1 MiB over its need VACUUM merges it");
    }

    /// Task 10 fix 6 (F1): a run whose inputs' metadata already rule its merge out is refused
    /// before the sizing pass. Two segments under a schema widened by 1000 paths: the engine's
    /// floor (`estimate_floor`, from rows and fields alone) with the AM terms passes a budget the
    /// sizing pass's own bound (E13) fits, and VACUUM at that budget walks no term and leaves both.
    #[pg_test]
    fn vacuum_floor_refuses_unsized() {
        Spi::run("CREATE TABLE wf (id serial, body text, doc jsonb); CREATE INDEX wf_idx ON wf USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO wf (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 2000) i")).unwrap();
            flush_all("wf_idx");
        }
        Spi::run("SELECT bitbm25.test_widen_paths('wf_idx'::regclass, 1000)").unwrap();
        let v = crate::view::open_view(&open_named("wf_idx"));
        let merge = bitbm25::Merge::in_schema(std::sync::Arc::new(v.desc.engine_schema()), v.parts.clone()).unwrap();
        let am = am_bytes(v.parts.iter().map(|p| p.segment.held_metadata_bytes().unwrap()).sum(), 0, manifest_bytes_of("wf_idx"), 0).unwrap() + FIXED_BYTES;
        let (floor, bound) = (merge.estimate_floor().unwrap() + am, merge.prepare_bound().unwrap() + am);
        drop(v);
        assert!(bound + (2 << 20) < floor, "the sizing pass's bound fits under the floor: bound {bound}, floor {floor}");
        let budget = floor - (1 << 20);
        Spi::run(&format!("SET maintenance_work_mem = '{}kB'", budget / 1024)).unwrap();
        let walks = bitbm25::oracle::TERM_WALKS.load(std::sync::atomic::Ordering::Relaxed);
        crate::test_helpers::cleanup("wf_idx");
        let walked = bitbm25::oracle::TERM_WALKS.load(std::sync::atomic::Ordering::Relaxed) - walks;
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert_eq!(walked, 0, "VACUUM at {budget} bytes ran no sizing pass (floor need {floor}, bound need {bound})");
        assert_eq!(manifest_of("wf_idx").segments.len(), 2, "and left the run");
    }

    /// What VACUUM's merge of the entries `at` of `index` needs: the engine's estimate, the AM
    /// terms (the schema, the inputs' metadata and their exclusions' bits, the manifest now, an
    /// output of the inputs' size) and FIXED_BYTES.
    fn vacuum_need(index: &str, at: impl IntoIterator<Item = usize>) -> u64 {
        let rel = open_named(index);
        let v = crate::view::open_view(&rel);
        let parts: Vec<bitbm25::Part> = at.into_iter().map(|i| v.parts[i].clone()).collect();
        let held: u64 = parts.iter().map(|p| p.segment.held_metadata_bytes().unwrap() + p.exclusion.as_ref().map_or(0, |_| 16 + 8 * p.segment.info().rows.div_ceil(64))).sum();
        let held = held + v.desc.engine_schema_bytes();
        let bytes: u64 = parts.iter().map(|p| p.segment.held_len().unwrap()).sum();
        // SAFETY: the index's catalog row.
        let scratch = crate::build::scratch_dir(unsafe { (*(*rel.as_ptr()).rd_rel).reltablespace });
        let estimate = bitbm25::Merge::in_schema(std::sync::Arc::new(v.desc.engine_schema()), parts).unwrap().scratch(&scratch.0).prepare().unwrap().estimate().unwrap();
        estimate + am_bytes(held, 0, manifest_bytes_of(index), bytes).unwrap() + FIXED_BYTES
    }

    /// Task 10 fix 6 (F2): a run too big for the budget is merged in parts that each fit. Six
    /// equal segments of distinct terms, at a budget that admits the merge of three of them but
    /// not of four: VACUUM merges them in two or three parts, newest first, never above the
    /// budget, and every row is still found.
    #[pg_test]
    fn vacuum_merges_in_parts() {
        Spi::run("CREATE TABLE vp (id serial, body text); CREATE INDEX vp_idx ON vp USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..6 {
            Spi::run(&format!("INSERT INTO vp (body) SELECT 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, 3000) i")).unwrap();
            flush_all("vp_idx");
        }
        let budget = vacuum_need("vp_idx", 3..6).max(vacuum_need("vp_idx", 0..3)) + (64 << 10);
        let four = vacuum_need("vp_idx", 2..6).min(vacuum_need("vp_idx", 0..4));
        assert!(budget < four, "three fit where four don't: budget {budget}, four {four}");
        let peak = cleanup_at("vp_idx", budget);
        let left = rows_of("vp_idx");
        assert!((2..=3).contains(&left.len()), "merged in parts that fit {} bytes: {left:?}", budget / 1024 * 1024);
        assert!(peak <= budget / 1024 * 1024, "VACUUM's measured peak {peak} within the budget {}", budget / 1024 * 1024);
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM vp WHERE body ==> 'common'").unwrap().unwrap(), 18_000);
    }

    /// Task 10 fix 6 (F2): a part short of the run keeps merge_plan's rule, its oldest member
    /// holding no more live rows than the rest of it, so VACUUM doesn't rewrite a segment to take
    /// in newer ones a fraction of its size. Three segments of 12000 rows and two of 300, at a
    /// budget halfway between what the merge of the newest three needs and what the merge of two
    /// of the large ones needs: VACUUM merges the two small ones and leaves the large ones.
    #[pg_test]
    fn vacuum_parts_keep_the_plan_rule() {
        Spi::run("CREATE TABLE vr (id serial, body text); CREATE INDEX vr_idx ON vr USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for (s, rows) in [12000, 12000, 12000, 300, 300].into_iter().enumerate() {
            Spi::run(&format!("INSERT INTO vr (body) SELECT 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, {rows}) i")).unwrap();
            flush_all("vr_idx");
        }
        let (three, large) = (vacuum_need("vr_idx", 2..5), vacuum_need("vr_idx", 1..3));
        let budget = three + (large - three) / 2;
        assert!(three + (1 << 20) < budget, "the newest three fit, with room: three {three}, two large {large}");
        Spi::run(&format!("SET maintenance_work_mem = '{}kB'", budget / 1024)).unwrap();
        crate::test_helpers::cleanup("vr_idx");
        Spi::run("RESET maintenance_work_mem").unwrap();
        assert_eq!(rows_of("vr_idx"), vec![(12000, 0), (12000, 0), (12000, 0), (600, 0)], "the small ones merged, the large ones left");
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM vr WHERE body ==> 'common'").unwrap().unwrap(), 36_600);
    }

    /// VACUUM's cleanup of `index` at a budget of `bytes` (whole kB of it), and its measured peak
    /// above what was live before it.
    fn cleanup_at(index: &str, bytes: u64) -> u64 {
        Spi::run(&format!("SET maintenance_work_mem = '{}kB'", bytes / 1024)).unwrap();
        let before = Spi::get_one::<i64>("SELECT live FROM bitbm25.measure_heap_scope(true)").unwrap().unwrap();
        crate::test_helpers::cleanup(index);
        let peak = Spi::get_one::<i64>("SELECT peak FROM bitbm25.measure_heap_scope(false)").unwrap().unwrap();
        Spi::run("RESET maintenance_work_mem").unwrap();
        (peak - before) as u64
    }

    /// Deletes the rows of `t` that `which` names from its index, as a VACUUM's bulk delete does.
    fn delete_from(t: &str, which: &str) {
        let dead: HashSet<u64> = row_ids(t, which).into_iter().collect();
        bulk_delete(&format!("{t}_idx"), &dead);
    }

    /// Task 10 fix 7 (review finding 1): what one merge needed never decides another. An index with
    /// a typed column, whose merge needs about 1 MiB whatever its size: VACUUM first merges a tail
    /// of two small segments, whose need per byte is many times the old segment's, then rewrites
    /// the old one, 30% deleted, since its rewrite fits the budget.
    #[pg_test]
    fn vacuum_rewrites_after_a_tail_merge() {
        Spi::run("CREATE TABLE vt (id serial, body text, created_at timestamptz DEFAULT now()); CREATE INDEX vt_idx ON vt USING bitbm25 (body, created_at) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for (s, rows) in [6000, 100, 100].into_iter().enumerate() {
            Spi::run(&format!("INSERT INTO vt (body) SELECT 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, {rows}) i")).unwrap();
            flush_all("vt_idx");
        }
        delete_from("vt", "id <= 1800");
        assert_eq!(rows_of("vt_idx"), [(6000, 1800), (100, 0), (100, 0)]);
        let need = vacuum_need("vt_idx", 0..1);
        assert!(vacuum_need("vt_idx", 1..3) < need, "the tail's merge fits too");
        cleanup_at("vt_idx", need + (64 << 10));
        assert_eq!(rows_of("vt_idx"), [(4200, 0), (200, 0)], "the tail merged, and the old segment rewritten, at 64 KiB over its need {need}");
    }

    /// Task 10 fix 7 (review finding 2): VACUUM holds no segment's metadata or exclusion past what
    /// its merge is charged. Sixty segments with an exclusion each and a wide header (100 paths,
    /// each field's analyzer text 1.5 KiB), at a budget that fits a merge of two: the run's
    /// segments together hold more than that budget, and VACUUM's measured peak stays within it.
    #[pg_test]
    fn vacuum_holds_what_it_charges() {
        wide_index("vh", 100, 60, 10);
        delete_from("vh", "id % 5 = 0");
        assert!(rows_of("vh_idx").iter().all(|&r| r == (10, 2)), "an exclusion each: {:?}", rows_of("vh_idx"));
        let budget = vacuum_need("vh_idx", 58..60) + (256 << 10);
        let rel = open_named("vh_idx");
        let held: u64 = crate::view::open_view(&rel).parts.iter().map(|p| p.segment.held_metadata_bytes().unwrap()).sum();
        assert!(held > budget, "the run's metadata alone is past the budget: {held} bytes, budget {budget}");
        crate::view::forget(&rel);
        let peak = cleanup_at("vh_idx", budget);
        let left = rows_of("vh_idx");
        pgrx::log!("vacuum_holds_what_it_charges: budget {budget}, the run's metadata {held}, VACUUM's measured peak {peak}, segments left {}", left.len());
        assert!(left.len() < 60, "VACUUM merged: {left:?}");
        assert!(peak <= budget, "VACUUM's measured peak {peak} within its budget {budget}, the run's metadata {held}");
    }

    /// Task 10 fix 7 (review finding 3): in a run whose merges don't fit, a segment with no live
    /// row is dropped and one past `dead_percent_threshold` rewritten alone, at a budget that fits
    /// that rewrite and no merge of two.
    #[pg_test]
    fn vacuum_drops_dead_rows_over_budget() {
        Spi::run("CREATE TABLE vd (id serial, body text); CREATE INDEX vd_idx ON vd USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for s in 0..5 {
            Spi::run(&format!("INSERT INTO vd (body) SELECT 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, 3000) i")).unwrap();
            flush_all("vd_idx");
        }
        delete_from("vd", "id BETWEEN 3001 AND 6000 OR id BETWEEN 9001 AND 10800");
        assert_eq!(rows_of("vd_idx"), [(3000, 0), (3000, 3000), (3000, 0), (3000, 1800), (3000, 0)]);
        let budget = vacuum_need("vd_idx", 3..4) + (64 << 10);
        let two = vacuum_need("vd_idx", 3..5).min(vacuum_need("vd_idx", 1..3));
        assert!(budget < two, "one rewrite fits where no merge does: budget {budget}, two {two}");
        cleanup_at("vd_idx", budget);
        assert_eq!(rows_of("vd_idx"), [(3000, 0), (3000, 0), (1200, 0), (3000, 0)]);
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM vd WHERE body ==> 'common'").unwrap().unwrap(), 10_200);
    }

    /// Task 10 fix 7 (review finding 1): under `partition_by` no group's merge decides another's.
    /// The last range's two small segments merge first, at many times the need per byte of the
    /// others (the typed column's fixed part); the middle range's two large ones don't fit; the
    /// first range's run, which does, still merges.
    #[pg_test]
    fn vacuum_groups_admitted_apart() {
        Spi::run(
            "CREATE TABLE vg (id serial, tenant int, body text);
             INSERT INTO vg (tenant, body) SELECT i % 3, 'w' || (i % 7) || ' t' || i FROM generate_series(1, 900) i;
             CREATE INDEX vg_idx ON vg USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 3, max_mutable_segment_size = 67108864)",
        )
        .unwrap();
        assert_eq!(rows_of("vg_idx"), [(300, 0); 3], "a segment a range");
        for (s, (tenant, rows)) in [(0, 3000), (0, 3000), (1, 10000), (1, 10000), (2, 100), (2, 100)].into_iter().enumerate() {
            Spi::run(&format!("INSERT INTO vg (tenant, body) SELECT {tenant}, 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, {rows}) i")).unwrap();
            flush_all("vg_idx");
        }
        assert_eq!(rows_of("vg_idx").iter().map(|r| r.0).collect::<Vec<_>>(), [300, 300, 300, 3000, 3000, 10000, 10000, 100, 100]);
        let (first, middle) = (vacuum_need("vg_idx", [0, 3, 4]), vacuum_need("vg_idx", [1, 5]));
        assert!(first + (64 << 10) < middle, "the first range's run fits where nothing of the middle's does: {first}, {middle}");
        cleanup_at("vg_idx", first + (64 << 10));
        let mut left: Vec<u64> = rows_of("vg_idx").iter().map(|r| r.0).collect();
        left.sort_unstable();
        assert_eq!(left, [200, 300, 300, 6300, 10000, 10000], "the first range's run and the last's small pair merged, the middle's left");
    }

    /// Task 10 fix 7 (review finding 1): with `max_merged_segment_size` a plan's run is split in
    /// two; the newest, two small segments with a typed column, merges first, and the older one,
    /// two large segments whose merge fits, still merges.
    #[pg_test]
    fn vacuum_capped_runs_admitted_apart() {
        Spi::run("CREATE TABLE vc (id serial, body text, created_at timestamptz DEFAULT now()); CREATE INDEX vc_idx ON vc USING bitbm25 (body, created_at) WITH (max_mutable_segment_size = 67108864)").unwrap();
        for (s, rows) in [4000, 4000, 100, 100].into_iter().enumerate() {
            Spi::run(&format!("INSERT INTO vc (body) SELECT 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, {rows}) i")).unwrap();
            flush_all("vc_idx");
        }
        let large: u64 = manifest_of("vc_idx").segments[..2].iter().map(|e| e.chain.bytes).sum();
        Spi::run(&format!("ALTER INDEX vc_idx SET (max_merged_segment_size = {})", large.div_ceil(1024))).unwrap();
        let need = vacuum_need("vc_idx", 0..2);
        cleanup_at("vc_idx", need + (64 << 10));
        assert_eq!(rows_of("vc_idx"), [(8000, 0), (200, 0)], "both runs merged, at 64 KiB over the larger's need {need}");
    }

    /// `t` with a segment for each of `rows`, each of that many rows of terms no other segment has.
    fn distinct_segments(t: &str, rows: impl IntoIterator<Item = u32>) {
        for (s, rows) in rows.into_iter().enumerate() {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// Task 10 fix 8 (C): what one run's merge showed decides nothing in another. Under
    /// `partition_by` the newest range's two tiny segments merge first; the range before it holds
    /// eight equal segments whose merge fits whole, and is left with one.
    #[pg_test]
    fn vacuum_group_whole_after_a_tiny_one() {
        Spi::run(
            "CREATE TABLE vw (id serial, tenant int, body text);
             INSERT INTO vw (tenant, body) SELECT 0, 's0t' || i || ' s0u' || (i * 7) || ' common' FROM generate_series(1, 2000) i;
             INSERT INTO vw (tenant, body) SELECT 1, 'z' || i FROM generate_series(1, 10) i;
             CREATE INDEX vw_idx ON vw USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 2, max_mutable_segment_size = 67108864)",
        )
        .unwrap();
        for s in 1..8 {
            Spi::run(&format!("INSERT INTO vw (tenant, body) SELECT 0, 's{s}t' || i || ' s{s}u' || (i * 7) || ' common' FROM generate_series(1, 2000) i")).unwrap();
            flush_all("vw_idx");
        }
        Spi::run("INSERT INTO vw (tenant, body) SELECT 1, 'z' || i FROM generate_series(11, 20) i").unwrap();
        flush_all("vw_idx");
        assert_eq!(rows_of("vw_idx").iter().map(|r| r.0).collect::<Vec<_>>(), [2000, 10, 2000, 2000, 2000, 2000, 2000, 2000, 2000, 10]);
        let whole = vacuum_need("vw_idx", (0..9).filter(|&i| i != 1));
        cleanup_at("vw_idx", whole + (64 << 10));
        assert_eq!(rows_of("vw_idx"), [(16000, 0), (20, 0)], "each range one segment, at 64 KiB over the larger's need {whole}");
    }

    /// Task 10 fix 8 (C): the same under `max_merged_segment_size`: a plan's run cut into eight
    /// equal segments, whose merge fits, and the two tiny ones after them, merged first.
    #[pg_test]
    fn vacuum_capped_run_whole_after_a_tiny_one() {
        Spi::run("CREATE TABLE vx (id serial, body text, created_at timestamptz DEFAULT now()); CREATE INDEX vx_idx ON vx USING bitbm25 (body, created_at) WITH (max_mutable_segment_size = 67108864)").unwrap();
        distinct_segments("vx", [2000, 2000, 2000, 2000, 2000, 2000, 2000, 2000, 10, 10]);
        let eight: u64 = manifest_of("vx_idx").segments[..8].iter().map(|e| e.chain.bytes).sum();
        Spi::run(&format!("ALTER INDEX vx_idx SET (max_merged_segment_size = {})", eight.div_ceil(1024))).unwrap();
        let whole = vacuum_need("vx_idx", 0..8);
        cleanup_at("vx_idx", whole + (64 << 10));
        assert_eq!(rows_of("vx_idx"), [(16000, 0), (20, 0)], "both runs whole, at 64 KiB over the larger's need {whole}");
    }

    /// Task 10 fix 8 (A): an index far over the budget costs little at every VACUUM. A hundred equal
    /// segments of the same few terms, one of them 300 times a row: no two fit, only a whole sizing
    /// pass shows that, and its bounds don't. The terms VACUUM's refused passes walk stay under twice
    /// the run's, at the first VACUUM and at the second.
    #[pg_test]
    fn vacuum_refused_passes_bounded() {
        Spi::run("CREATE TABLE vb (id serial, body text); CREATE INDEX vb_idx ON vb USING bitbm25 (body) WITH (positions = true, max_mutable_segment_size = 67108864)").unwrap();
        for _ in 0..100 {
            Spi::run("INSERT INTO vb (body) SELECT repeat('a ', 300) || 'w' || (i % 7) FROM generate_series(1, 100) i").unwrap();
            flush_all("vb_idx");
        }
        let (one, two) = (vacuum_need("vb_idx", 99..100), vacuum_need("vb_idx", 98..100));
        assert!(one + (128 << 10) < two, "a pair needs far more than one: {one}, {two}");
        let terms = 8;
        for vacuum in 1..=2 {
            let walks = || bitbm25::oracle::TERM_WALKS.load(std::sync::atomic::Ordering::Relaxed);
            let before = walks();
            cleanup_at("vb_idx", one + (two - one) * 3 / 4);
            let walked = walks() - before;
            pgrx::log!("vacuum_refused_passes_bounded: VACUUM {vacuum} walked {walked} terms of {}", 100 * terms);
            assert_eq!(manifest_of("vb_idx").segments.len(), 100, "nothing fits");
            assert!(walked > 0, "a pass was needed to refuse them");
            assert!((walked as u64) < 2 * 100 * terms, "VACUUM {vacuum}'s refused passes walked {walked} terms, of {} in the index", 100 * terms);
        }
    }

    /// Task 10 fix 8 (B): the one merge that fits is found wherever it is in the run (fix 7 found it
    /// too, with a sizing pass for every segment). The newest
    /// pair doesn't fit, nor does any part but the two small segments among the large ones.
    #[pg_test]
    fn vacuum_merges_the_smallest_pair() {
        Spi::run("CREATE TABLE vs (id serial, body text); CREATE INDEX vs_idx ON vs USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        distinct_segments("vs", [3000, 3000, 200, 300, 3000, 3000]);
        let (small, next) = (vacuum_need("vs_idx", 2..4), vacuum_need("vs_idx", 3..5));
        assert!(small + (128 << 10) < next && next <= vacuum_need("vs_idx", 4..6), "only the small pair fits: {small}, {next}");
        cleanup_at("vs_idx", small + (64 << 10));
        assert_eq!(rows_of("vs_idx"), [(3000, 0), (3000, 0), (500, 0), (3000, 0), (3000, 0)]);
    }

    /// Task 10 fix 8 (item 1): an exclusion is refused before it is read. A segment of 300,000 rows,
    /// most of them deleted, its exclusion in no cache, at a budget whose room beside the fixed
    /// allowance and the manifest's terms holds the header and one and a half times the bitmap:
    /// reading it takes twice the bitmap, and rewriting its rows far more. VACUUM leaves it, and its
    /// measured peak stays within that room.
    #[pg_test]
    fn vacuum_refuses_an_exclusion_unread() {
        Spi::run(
            "CREATE TABLE ve (id serial, body text);
             INSERT INTO ve (body) SELECT 'w' || (i % 7) FROM generate_series(1, 300000) i;
             CREATE INDEX ve_idx ON ve USING bitbm25 (body) WITH (target_segment_count = 1, max_mutable_segment_size = 67108864)",
        )
        .unwrap();
        delete_from("ve", "id > 1000");
        assert_eq!(rows_of("ve_idx"), [(300_000, 299_000)]);
        let rel = open_named("ve_idx");
        let header = crate::view::open_view(&rel).parts[0].segment.held_metadata_bytes().unwrap();
        crate::view::forget(&rel);
        let bitmap = 300_000u64.div_ceil(64) * 8;
        let fixed = am_bytes(0, 0, manifest_bytes_of("ve_idx"), 0).unwrap() + FIXED_BYTES;
        let budget = fixed + header + bitmap * 3 / 2;
        let peak = cleanup_at("ve_idx", budget);
        assert_eq!(rows_of("ve_idx"), [(300_000, 299_000)], "its rewrite doesn't fit");
        assert!(peak <= budget - fixed, "VACUUM's measured peak {peak} within the room {} beside its fixed terms, the bitmap {bitmap}", budget - fixed);
    }

    /// Task 10 fix 8 (item 2): one VACUUM checksums a segment once, however often it opens it: for
    /// its key bounds, then in the whole run, then in the parts that fit. Six equal segments at a
    /// budget that fits two, without `partition_by` and with it.
    #[pg_test]
    fn vacuum_checksums_once() {
        for (t, options) in [("vk", ""), ("vl", "partition_by = 'tenant', target_segment_count = 1, ")] {
            Spi::run(&format!("CREATE TABLE {t} (id serial, body text, tenant int DEFAULT 1); INSERT INTO {t} (body) SELECT 's9t' || i || ' s9u' || (i * 7) || ' common' FROM generate_series(1, 3000) i; CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, tenant) WITH ({options}max_mutable_segment_size = 67108864)")).unwrap();
            distinct_segments(t, [3000; 5]);
            let index = format!("{t}_idx");
            let before = manifest_of(&index).segments;
            assert_eq!(before.len(), 6);
            let budget = (0..5).map(|i| vacuum_need(&index, i..i + 2)).max().unwrap() + (64 << 10);
            assert!(budget < vacuum_need(&index, 3..6), "two fit where three don't");
            crate::view::forget(&open_named(&index));
            let read = checksummed();
            cleanup_at(&index, budget);
            let read = checksummed() - read;
            let after = manifest_of(&index).segments;
            assert!(after.len() < 6, "VACUUM merged");
            // each segment it found, and with partition_by each it made, whose bounds it reads too
            let made: u64 = after.iter().filter(|e| before.iter().all(|b| b.chain.chain_id != e.chain.chain_id)).map(|e| e.chain.bytes).sum();
            let once = before.iter().map(|e| e.chain.bytes).sum::<u64>() + if options.is_empty() { 0 } else { made };
            assert_eq!(read, once, "{index}: each segment's bytes checksummed once");
        }
    }

    /// Task 10 fix 8 (item 5): VACUUM admits a merge again under the structure lock, at the
    /// manifest's size then. Forty segments flushed between the merge's last check and the lock grow
    /// what the swap takes past the budget: the merge is dropped, its inputs stay, its pages go
    /// back, and the next VACUUM with room merges everything.
    #[pg_test]
    fn vacuum_admits_again_at_publication() {
        Spi::run("CREATE TABLE vq (id serial, body text); CREATE INDEX vq_idx ON vq USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        distinct_segments("vq", [500, 500]);
        let before = manifest_of("vq_idx").segments;
        let budget = vacuum_need("vq_idx", 0..2) + (32 << 10);
        crate::vacuum::BEFORE_LOCK.set(Some(|| flush_late("vq")));
        cleanup_at("vq_idx", budget);
        let after = manifest_of("vq_idx").segments;
        assert_eq!(after.iter().map(|e| e.chain.chain_id).take(2).collect::<Vec<_>>(), before.iter().map(|e| e.chain.chain_id).collect::<Vec<_>>(), "the merge was dropped, its inputs stay");
        assert_eq!(after.len(), 42);
        assert_eq!(meta_of("vq_idx").in_flight, [], "and its pages went back");
        crate::test_helpers::cleanup("vq_idx");
        assert_eq!(rows_of("vq_idx"), [(1040, 0)]);
        assert_eq!(Spi::get_one::<i64>("SELECT count(*) FROM vq WHERE body ==> 'common OR late'").unwrap().unwrap(), 1040);
    }

    /// Forty flushed segments of one row each, which grow the manifest of `t`'s index.
    fn flush_late(t: &str) {
        for _ in 0..40 {
            Spi::run(&format!("INSERT INTO {t} (body) VALUES ('late')")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// Task 10 fix 8, round 2 (1, 4): each claim for the merge's output is admitted at the manifest's
    /// size then, which the claim decodes. Forty segments flushed before the output's first claim,
    /// or before its second, take the merge past the budget: it is dropped with no page claimed
    /// since, what it had claimed goes back in the same VACUUM, and the next one merges everything.
    #[pg_test]
    fn vacuum_admits_each_claim() {
        let late: [(usize, &str, fn()); 2] = [(0, "vy", || flush_late("vy")), (1, "vz", || flush_late("vz"))];
        for (n, t, grow) in late {
            let index = format!("{t}_idx");
            Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {index} ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
            distinct_segments(t, [12_000, 12_000]); // an output past one claim's 64 pages
            let before = manifest_of(&index).segments;
            let budget = vacuum_need(&index, 0..2) + (32 << 10);
            crate::page::chain::test_claims::BEFORE.set(Some((n, grow)));
            cleanup_at(&index, budget);
            assert_eq!(crate::page::chain::test_claims::BEFORE.get().map(|b| b.0), None, "the output made more than {n} claims");
            assert_eq!(crate::page::chain::test_claims::SINCE.get(), 1, "{index}: no claim after the one refused");
            let after = manifest_of(&index).segments;
            assert_eq!(after[..2], before[..], "{index}: the merge was dropped, its inputs stay");
            assert_eq!(after.len(), 42);
            assert_eq!(meta_of(&index).in_flight, [], "{index}: and its pages went back");
            crate::test_helpers::cleanup(&index);
            assert_eq!(rows_of(&index), [(24_040, 0)]);
        }
    }

    /// Task 10 fix 8, round 2 (2): the engine schema is built once, its paths sharing one parsed
    /// analyzer, and charged. A thousand jsonb paths under a stop list of 190 words: parsed for each
    /// path they take over 9 MB. At a budget that opens the inputs and little more, then at one that
    /// fits the merge, VACUUM's measured peak stays within it; one with nothing to merge builds none.
    #[pg_test]
    fn vacuum_schema_within_budget() {
        wide_index("va", 1000, 2, 20);
        let opened = am_bytes(headers("va_idx"), 0, manifest_bytes_of("va_idx"), 0).unwrap() + FIXED_BYTES + (1 << 20);
        for budget in [opened, vacuum_need("va_idx", 0..2) + (1 << 20)] {
            crate::view::forget(&open_named("va_idx"));
            crate::descriptor::forget_cached(false);
            let built = crate::testing::engine_schemas();
            let peak = cleanup_at("va_idx", budget);
            let built = crate::testing::engine_schemas() - built;
            pgrx::log!("vacuum_schema_within_budget: budget {budget}, VACUUM's measured peak {peak}, schemas built {built}");
            assert!(peak <= budget / 1024 * 1024, "VACUUM's measured peak {peak} within its budget {budget}");
            assert!(built <= 1, "{built} engine schemas built");
        }
        assert_eq!(rows_of("va_idx"), [(40, 0)], "merged at its need");
        crate::descriptor::forget_cached(false);
        let built = crate::testing::engine_schemas();
        crate::test_helpers::cleanup("va_idx");
        assert_eq!(crate::testing::engine_schemas(), built, "nothing to merge: no schema built");
    }

    /// Task 10 fix 8, round 2 (3): `partition_by`'s grouping copies no key. A segment whose one key
    /// is 4 MiB, its column's least and greatest value both: VACUUM's measured peak at 8 MiB stays
    /// within it (RED: each decoded, then cloned, 16 MiB).
    #[pg_test]
    fn vacuum_groups_without_copying_keys() {
        Spi::run(
            "CREATE TABLE vj (id serial, body text, k text COLLATE \"C\");
             INSERT INTO vj (body, k) VALUES ('one', repeat('k', 4194304));
             CREATE INDEX vj_idx ON vj USING bitbm25 (body, k bitbm25_keyword_ops) WITH (partition_by = 'k', target_segment_count = 1)",
        )
        .unwrap();
        assert_eq!(rows_of("vj_idx"), [(1, 0)]);
        assert!(manifest_of("vj_idx").segments[0].chain.bytes > 8 << 20, "the key is in the segment, and in its block's summary");
        crate::view::forget(&open_named("vj_idx"));
        let peak = cleanup_at("vj_idx", 8 << 20);
        pgrx::log!("vacuum_groups_without_copying_keys: VACUUM's measured peak {peak}");
        assert!(peak <= 8 << 20, "VACUUM's measured peak {peak} within 8 MiB");
    }

    /// Task 10 fix 8, round 2 (6): an error of the operating system's as VACUUM maps a cache file is
    /// raised, and the file, which is good, stays; the next VACUUM merges from it.
    #[pg_test]
    fn vacuum_map_failure_keeps_the_file() {
        use std::os::unix::fs::MetadataExt;
        segments_in("vn", 2, 200);
        let (rel, inc) = (open_named("vn_idx"), meta_of("vn_idx").incarnation);
        let inodes = || manifest_of("vn_idx").segments.iter().map(|e| std::fs::metadata(crate::cache::segment_path(&rel, inc, e)).unwrap().ino()).collect::<Vec<_>>();
        let before = inodes();
        crate::view::forget(&rel);
        crate::cache::FAIL_MAP.set(true);
        let raised = PgTryBuilder::new(|| {
            crate::test_helpers::cleanup("vn_idx");
            None
        })
        .catch_others(|e| match e {
            pg_sys::panic::CaughtError::PostgresError(r) | pg_sys::panic::CaughtError::ErrorReport(r) | pg_sys::panic::CaughtError::RustPanic { ereport: r, .. } => Some((r.message().to_string(), r.detail().unwrap_or_default().to_string())),
        })
        .execute();
        let (message, detail) = raised.expect("VACUUM fails where the mapping does");
        assert!(message.starts_with("could not open bitbm25 cache file") && detail.contains("os error 12"), "{message}: {detail}");
        assert_eq!(inodes(), before, "both cache files as they were");
        crate::test_helpers::cleanup("vn_idx");
        assert_eq!(rows_of("vn_idx"), [(400, 0)]);
    }

    /// Task 10 fix 8, round 2 (9): VACUUM takes a mapping this backend already verified, and
    /// checksums it no more. Three ranges of a segment each, every one read for its key's bounds.
    #[pg_test]
    fn vacuum_takes_verified_mappings() {
        Spi::run(
            "CREATE TABLE vv (id serial, tenant int, body text);
             INSERT INTO vv (tenant, body) SELECT i % 3, 'w' || (i % 7) || ' t' || i FROM generate_series(1, 900) i;
             CREATE INDEX vv_idx ON vv USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 3)",
        )
        .unwrap();
        let (rel, inc) = (open_named("vv_idx"), meta_of("vv_idx").incarnation);
        let segments = manifest_of("vv_idx").segments;
        assert_eq!(segments.len(), 3);
        crate::view::forget(&rel);
        for e in &segments {
            assert!(matches!(crate::view::open_verified(&rel, inc, e, Build::Alone, crate::cache::Scope::File, &|| false), Opened::Verified(_)));
        }
        let read = checksummed();
        crate::test_helpers::cleanup("vv_idx");
        assert_eq!(checksummed() - read, 0, "each mapping was verified");
        assert_eq!(manifest_of("vv_idx").segments, segments, "nothing merges");
    }

    /// F13 (C13): a slot's verified mapping outlives its file's replacement; once evicted, the
    /// replacement (one payload byte changed, header intact) is mapped again, checksummed and
    /// found damaged: the inserter's open returns Damaged and the file is removed.
    #[pg_test]
    fn verified_open_finds_damaged_payload() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let inc = meta_of("m_idx").incarnation;
        let e = manifest_of("m_idx").segments[0].clone();
        crate::view::forget(&rel);
        let Opened::Verified(v1) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, crate::cache::Scope::File, &|| false) else { panic!("not verified") };
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, {}, NULL, NULL)", e.chain.chain_id, e.chain.bytes - 64)).unwrap();
        let Opened::Verified(again) = crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, crate::cache::Scope::File, &|| false) else { panic!("the slot's mapping") };
        assert_eq!(again.token(), v1.token(), "the old verified mapping still serves");
        crate::view::forget(&rel);
        assert!(matches!(crate::view::open_verified(&rel, inc, &e, Build::WaitForBuilder, crate::cache::Scope::File, &|| false), Opened::Damaged), "the replacement is damaged");
        assert!(!crate::cache::segment_path(&rel, inc, &e).exists(), "and removed");
    }

    /// F13 (C15): one row's stored id rewritten to another row's: the bulk delete's verification
    /// finds it, rebuilds the file, and excludes exactly the deleted row; the rewritten row is
    /// still found by its terms.
    #[pg_test]
    fn bulk_delete_rewritten_id() {
        segments(1, 1000);
        let row = |id: i32| row_ids("m", &format!("id = {id}"))[0];
        let (r17, r900) = (row(17), row(900));
        let e = manifest_of("m_idx").segments[0].clone();
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, 0, {r17}, {r900})", e.chain.chain_id)).unwrap();
        crate::view::forget(&open_named("m_idx"));
        Spi::run("DELETE FROM m WHERE id = 900").unwrap();
        let dead: HashSet<u64> = [r900].into_iter().collect();
        let (_, _, removed) = bulk_delete("m_idx", &dead);
        assert_eq!(removed, 1.0);
        assert_eq!(count("r17"), 1, "row 17 is found by its terms");
        assert_eq!(count("r900"), 0);
        let ex = manifest_of("m_idx").segments[0].excluded;
        assert_eq!(ex, 1);
    }

    /// A table `pf` like `p` at the smallest flush threshold: `FLUSHING_INSERT` crosses it, so
    /// the INSERT itself flushes analyzed rows (`add_pending` at flush time).
    fn flushing_rows() {
        Spi::run("CREATE TABLE pf (id serial, a text, b text, c text); CREATE INDEX pf_idx ON pf USING bitbm25 (a, b, c) WITH (max_mutable_segment_size = 131072, pending_analyzed = true, positions = true)").unwrap();
    }

    const FLUSHING_INSERT: &str = "INSERT INTO pf (a, b, c) SELECT 'alpha ' || i, 'beta ' || (i % 3), 'gamma delta ' || i FROM generate_series(1, 4000) i";

    /// The (pass, site) pairs a flushing INSERT reaches, from the engine's counts of its runs.
    fn flush_reached() -> Vec<(&'static str, &'static str)> {
        let before = manifest_of("pf_idx").segments.len();
        Spi::run(FLUSHING_INSERT).unwrap();
        assert!(manifest_of("pf_idx").segments.len() > before, "the INSERT flushed");
        bitbm25::oracle::reservation_counts().into_iter().filter(|c| c.2 > 0).map(|c| (c.0, c.1)).collect()
    }

    /// F16 (I11, I20, M4): a reservation refused in any pass a flushing INSERT reaches is
    /// PostgreSQL's `out of memory` (53200) for the INSERT, and with the setting reset it succeeds.
    #[pg_test]
    fn pending_flush_oom_is_53200() {
        flushing_rows();
        let pairs = flush_reached();
        assert!(pairs.iter().any(|p| p.0 == "pass1") && pairs.iter().any(|p| p.0 == "pass2"), "{pairs:?}");
        for (pass, site) in &pairs {
            Spi::run(&format!("SET bitbm25.test_fail_reservation = '{pass}:{site}:1'")).unwrap();
            let f = fields(FLUSHING_INSERT);
            assert_eq!(f[0], "53200", "{pass}:{site}: {f:?}");
            Spi::run("RESET bitbm25.test_fail_reservation").unwrap();
        }
        Spi::run(FLUSHING_INSERT).unwrap();
    }

    /// F16 (I11, I20, M4): a cancel at a poll of any pass a flushing INSERT reaches ends the
    /// INSERT as a cancel (57014), not as corruption.
    #[pg_test]
    fn pending_flush_cancels() {
        flushing_rows();
        let pairs = flush_reached();
        let passes: HashSet<&str> = pairs.iter().map(|p| p.0).collect();
        for pass in ["check", "pass1", "pass2"].into_iter().filter(|p| passes.contains(p)) {
            Spi::run(&format!("SET bitbm25.test_cancel_in_expansion = '{pass}:1'")).unwrap();
            assert_eq!(sqlstate_with_cancel(FLUSHING_INSERT), "57014", "{pass}");
            Spi::run("RESET bitbm25.test_cancel_in_expansion").unwrap();
        }
        Spi::run(FLUSHING_INSERT).unwrap();
    }

    /// The 66-segment index `op` of `older_pair_reached`, capped at about 2.5 segments.
    fn pairs_index(t: &str) -> u64 {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..66 {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i || ' ' || md5(i::text) FROM generate_series(1, 600) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
        let m = manifest_of(&format!("{t}_idx"));
        let avg = m.segments.iter().map(|e| e.chain.bytes).sum::<u64>() / 66;
        let kb = (avg * 5 / 2).div_ceil(1024).max(64);
        Spi::run(&format!("ALTER INDEX {t}_idx SET (max_merged_segment_size = {kb})")).unwrap();
        kb * 1024
    }

    /// F5: an attempt that reaches a limit (here twice the cap examined, each pair refused at its
    /// bound) is deferred, the limit named, not `no_run`; and its misses stay for the next.
    #[pg_test]
    fn limit_defers() {
        let cap = pairs_index("ld");
        let (p, prepared) = plan_of("ld_idx", planning_floor("ld_idx") + (1 << 20));
        let Planned::Runs { runs, admitted: None, limit, .. } = p else { panic!("{p:?}") };
        assert!(prepared.is_none());
        assert_eq!(limit, Some(Limit::Examined), "{runs:?}");
        let looked = runs.iter().filter(|r| r.rejected == Some(Reason::OverBudget)).count();
        assert!(looked > 0 && looked < runs.len(), "stopped within the candidates: {looked} of {}", runs.len());
        assert!(looked as u64 * 2 <= examine_budget(cap) / (cap / 3), "each refusal paid its examination");
    }

    /// The wide case of `wide_schema_over_budget`: `t` with two 2,000-row segments, then 1,000
    /// new paths; its segments' chain ids.
    fn wide_case(t: &str) -> String {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, doc jsonb); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO {t} (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 2000) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
        Spi::run(&format!("SELECT bitbm25.test_widen_paths('{t}_idx'::regclass, 1000)")).unwrap();
        manifest_of(&format!("{t}_idx")).segments.iter().map(|e| e.chain.chain_id.to_string()).collect::<Vec<_>>().join(",")
    }

    /// `test_merge_run` of `t`'s segments `ids` under `budget` and `cap`: its outcome, estimate and
    /// heap peak.
    fn wide_run(t: &str, ids: &str, budget: u64, cap: u64) -> (String, u64, u64) {
        let r = Spi::get_three::<String, i64, i64>(&format!("SELECT outcome, estimate, heap_peak FROM bitbm25.test_merge_run('{t}_idx'::regclass, ARRAY[{ids}]::int8[], false, {budget}, {cap})")).unwrap();
        (r.0.unwrap(), r.1.unwrap() as u64, r.2.unwrap() as u64)
    }

    /// F2, Sonnet I2: the run's measured heap peak stays within its estimate and FIXED_BYTES on
    /// the wide case (1,000 new paths over two small segments), at an output limit just above the
    /// real output; the same run admitted without the engine's term passes that bound (a negative
    /// control: the check fails for an undercharge). Each step on a copy of the case.
    #[pg_test]
    fn wide_schema_over_budget() {
        // the real output's size, merged under the insert cap (4 × the 64 MiB flush threshold)
        let ids = wide_case("ws0");
        assert_eq!(wide_run("ws0", &ids, 1 << 40, 256 << 20).0, "merged");
        let out = manifest_of("ws0_idx").segments[0].chain.bytes;
        let cap = (out + out / 16).next_multiple_of(1 << 16);
        // the estimate at that limit
        let ids = wide_case("ws1");
        let (o, estimate, _) = wide_run("ws1", &ids, 1 << 40, cap);
        assert_eq!(o, "merged");
        assert!(cap < 64 << 20, "estimate {estimate}, cap {cap}");
        // a byte short refused; exactly admitted, merged within it
        let ids = wide_case("ws2");
        assert_eq!(wide_run("ws2", &ids, estimate + FIXED_BYTES - 1, cap).0, "no_run");
        let (o, admitted, peak) = wide_run("ws2", &ids, estimate + FIXED_BYTES, cap);
        assert_eq!((o.as_str(), admitted), ("merged", estimate));
        assert!(peak <= estimate + FIXED_BYTES, "heap peak {peak} past the estimate {estimate} + FIXED_BYTES");
        // the negative control: admitted without the engine's term, the run's peak passes the
        // bound
        let ids = wide_case("ws3");
        DROP_TERM.with(|d| d.set(Some("engine")));
        let (o, short, peak) = wide_run("ws3", &ids, 1 << 40, cap);
        DROP_TERM.with(|d| d.set(None));
        assert!(o == "merged" && short < estimate, "{o} {short}");
        assert!(peak > short + FIXED_BYTES, "without the engine's term the peak {peak} still fits {short} + FIXED_BYTES: the check can't fail");
    }

    /// Finding 21: a cache file whose length isn't the manifest's (here a larger segment's bytes)
    /// is refused before its header is parsed or any byte checksummed: what the checksums read
    /// stays within the bytes examined (charged at the manifest's lengths), and the file is
    /// removed as damaged.
    #[pg_test]
    fn wrong_length_refused_unread() {
        // the oldest segment large, then two small: a small one's file gets the large one's bytes
        Spi::run("CREATE TABLE wl (id serial, body text); CREATE INDEX wl_idx ON wl USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        Spi::run("INSERT INTO wl (body) SELECT 'w1 longer ' || repeat('x', 400) || i FROM generate_series(1, 200) i").unwrap();
        flush_all("wl_idx");
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO wl (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 20) i")).unwrap();
            flush_all("wl_idx");
        }
        let rel = open_named("wl_idx");
        let segs = manifest_of("wl_idx").segments;
        let (big, small) = (&segs[0], &segs[1]);
        assert!(big.chain.bytes > small.chain.bytes);
        Spi::run(&format!("SELECT bitbm25.test_put_cache_file('wl_idx'::regclass, {}, false)", small.chain.chain_id)).unwrap();
        let put = crate::cache::segment_path(&rel, meta_of("wl_idx").incarnation, small);
        assert_eq!(std::fs::metadata(&put).unwrap().len(), big.chain.bytes, "the file is the large segment's: longer than the manifest says");
        crate::view::forget(&rel);
        let checksummed = crate::cache::CHECKSUMMED.load(std::sync::atomic::Ordering::Relaxed);
        let (p, _, stats) = plan_stats_of("wl_idx", 1 << 40);
        let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
        assert!(runs.iter().any(|r| r.rejected == Some(Reason::Damaged)), "{runs:?}");
        let read = crate::cache::CHECKSUMMED.load(std::sync::atomic::Ordering::Relaxed) - checksummed;
        assert!(read <= stats.examined, "checksums read {read} bytes, past the {} examined: the wrong file was read", stats.examined);
        assert!(!put.exists(), "removed as damaged");
    }

    /// Finding 21's slot path (M1): a query mapped the wrong-length file first, so planning finds
    /// it in the backend's slot, unverified, not on disk. The slot is refused before a byte of it is
    /// checksummed (RED: the whole longer mapping was read, then refused), dropped, and its file
    /// removed as damaged.
    #[pg_test]
    fn wrong_length_slot_refused_unread() {
        Spi::run("CREATE TABLE wq (id serial, body text); CREATE INDEX wq_idx ON wq USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)").unwrap();
        Spi::run("INSERT INTO wq (body) SELECT 'w1 longer ' || repeat('x', 400) || i FROM generate_series(1, 200) i").unwrap();
        flush_all("wq_idx");
        for s in 0..2 {
            Spi::run(&format!("INSERT INTO wq (body) SELECT 'w' || (i % 7) || ' s{s} r' || i FROM generate_series(1, 20) i")).unwrap();
            flush_all("wq_idx");
        }
        let rel = open_named("wq_idx");
        let inc = meta_of("wq_idx").incarnation;
        let segs = manifest_of("wq_idx").segments;
        let (big, small) = (&segs[0], &segs[1]);
        Spi::run(&format!("SELECT bitbm25.test_put_cache_file('wq_idx'::regclass, {}, false)", small.chain.chain_id)).unwrap();
        let put = crate::cache::segment_path(&rel, inc, small);
        crate::view::forget(&rel);
        Spi::run("SELECT count(*) FROM wq WHERE body ==> 'w1'").unwrap();
        let (seg, verified, _) = crate::view::slot_segment(&rel, inc, small.chain.chain_id).expect("the query mapped the file");
        assert_eq!((verified, seg.held_len()), (false, Some(big.chain.bytes)), "the slot holds the larger segment's bytes, unverified");
        drop(seg);
        let checksummed = crate::cache::CHECKSUMMED.load(std::sync::atomic::Ordering::Relaxed);
        let (p, _, stats) = plan_stats_of("wq_idx", 1 << 40);
        let Planned::Runs { runs, .. } = p else { panic!("{p:?}") };
        assert!(runs.iter().any(|r| r.rejected == Some(Reason::Damaged)), "{runs:?}");
        let read = crate::cache::CHECKSUMMED.load(std::sync::atomic::Ordering::Relaxed) - checksummed;
        assert!(!stats.record.checksummed.contains(&small.chain.chain_id), "the slot was checksummed: {:?}", stats.record.checksummed);
        assert!(read <= stats.examined, "checksums read {read} bytes, past the {} examined: the wrong mapping was read", stats.examined);
        assert!(crate::view::slot_segment(&rel, inc, small.chain.chain_id).is_none(), "the slot is dropped");
        assert!(!put.exists(), "removed as damaged");
    }

    /// F7: a checksum the stop cut short is never taken for verified: planning returns
    /// Interrupted, and leaves the slot unverified.
    #[pg_test]
    fn stopped_checksum_not_verified() {
        segments(2, 20);
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        fn always() -> bool {
            true
        }
        let meta = meta_of("m_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        let (p, prepared) = plan(&rel, &desc, &meta, 1 << 40, always, &mut PlanStats::default(), &mut |_| {});
        assert!(matches!(p, Planned::Interrupted), "{p:?}");
        assert!(prepared.is_none());
        for e in manifest_of("m_idx").segments {
            assert_ne!(crate::view::slot_state(&rel, meta.incarnation, e.chain.chain_id).map(|s| s.0), Some(true), "nothing verified");
        }
    }

    /// Codex M1: a candidate's rejection key is built a member at a time between polls: over one
    /// candidate run of 200 members, no more than 64 units of planning's work (a member walked into
    /// a key is one) pass between two of its stop's calls (RED: one poll a run, before its 200
    /// members were walked).
    #[pg_test]
    fn planning_polls_key_members() {
        many_segments("pk", 200);
        let rel = open_named("pk_idx");
        let meta = meta_of("pk_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        thread_local! {
            static LAST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
            static GAP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        fn gaps() -> bool {
            let now = PLAN_WORK.with(|w| w.get());
            GAP.with(|g| g.set(g.get().max(now - LAST.with(|l| l.get()))));
            LAST.with(|l| l.set(now));
            false
        }
        LAST.with(|l| l.set(PLAN_WORK.with(|w| w.get())));
        let before = PLAN_WORK.with(|w| w.get());
        let (p, _) = plan(&rel, &desc, &meta, 1 << 40, gaps, &mut PlanStats::default(), &mut |_| {});
        assert!(matches!(&p, Planned::Runs { runs, .. } if runs.iter().any(|r| r.members.len() == 200)), "one run of every entry: {p:?}");
        gaps();
        let (gap, work) = (GAP.with(|g| g.get()), PLAN_WORK.with(|w| w.get()) - before);
        assert!(work >= 2 * 200, "the members walked by the candidates and the key: {work} units");
        assert!(gap <= 64, "{gap} units of planning's work between two stop calls");
    }

    /// F11, G7: planning polls its stop every 64 units of its work, across grouping, the
    /// candidates, their keys and the runs, before any probe: over 100 entries (every one a
    /// remembered miss, so a barrier and a run of its own), a stop that says stop at its second
    /// call is asked once in grouping (entry 63) and once in the candidates (their 28th barrier),
    /// and ends the plan as Interrupted with no file opened.
    #[pg_test]
    fn planning_polls_entries() {
        many_segments("pp", 100);
        thread_local! { static CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
        fn second() -> bool {
            CALLS.with(|c| c.set(c.get() + 1));
            CALLS.with(|c| c.get()) >= 2
        }
        let rel = open_named("pp_idx");
        let meta = meta_of("pp_idx");
        let desc = crate::descriptor::read_descriptor(&rel, &meta);
        REJECTIONS.with(|r| {
            let mut r = r.borrow_mut();
            for e in manifest_of("pp_idx").segments {
                r.miss(rel.oid(), meta.incarnation, e.chain.chain_id);
            }
        });
        let before = probes();
        let (p, _) = plan(&rel, &desc, &meta, 1 << 40, second, &mut PlanStats::default(), &mut |_| {});
        assert!(matches!(p, Planned::Interrupted), "{p:?}");
        assert_eq!(CALLS.with(|c| c.get()), 2);
        assert_eq!(probes(), before);
        // G7 (Codex I10): no more than 64 units of planning's work between two of its stop's
        // calls, or after the last: grouping, the candidates, their keys and the runs alike
        thread_local! {
            static LAST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
            static GAP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        }
        fn gaps() -> bool {
            let now = PLAN_WORK.with(|w| w.get());
            GAP.with(|g| g.set(g.get().max(now - LAST.with(|l| l.get()))));
            LAST.with(|l| l.set(now));
            false
        }
        LAST.with(|l| l.set(PLAN_WORK.with(|w| w.get())));
        GAP.with(|g| g.set(0));
        let (p, _) = plan(&rel, &desc, &meta, 1 << 40, gaps, &mut PlanStats::default(), &mut |_| {});
        assert!(matches!(p, Planned::Runs { .. }), "{p:?}");
        gaps();
        let gap = GAP.with(|g| g.get());
        assert!(gap <= 64, "{gap} units of planning's work between two stop calls");
    }

    /// F12: the output past its limit is `output_over_cap` by its refusal id; a run whose output
    /// fits merges under the same limit.
    #[pg_test]
    fn scratch_limit_by_id() {
        segments(2, 2000);
        let ids: Vec<String> = manifest_of("m_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let arr = format!("ARRAY[{}]::int8[]", ids.join(","));
        let over = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('m_idx'::regclass, {arr}, false, 1::int8 << 40, 4096)")).unwrap().unwrap();
        assert_eq!(over, "output_over_cap");
        assert_eq!(manifest_of("m_idx").segments.len(), 2);
        assert!(meta_of("m_idx").in_flight.is_empty(), "nothing claimed");
        let ok = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('m_idx'::regclass, {arr}, false, 1::int8 << 40, 1::int8 << 30)")).unwrap().unwrap();
        assert_eq!(ok, "merged");
    }

    /// F12: an assembly error that is not the limit (a real full disk) is raised as a disk error,
    /// never `output_over_cap`.
    #[pg_test]
    fn storage_full_is_disk_error() {
        let e = std::io::Error::new(std::io::ErrorKind::StorageFull, "No space left on device");
        assert_eq!(assemble_failure(&e), AssembleFailure::Raise);
    }

    /// F14 (Codex M1): pruning lowers the attempt's base by the bytes it freed of what was live
    /// before the attempt, and freed caches never credit the attempt; an allocation the attempt
    /// made before pruning and still holds after it stays counted in the next phase (a base reset
    /// to the live heap at pruning would drop it).
    #[pg_test]
    fn attempt_scope_prunes_base() {
        let held = vec![1u8; 2 << 20];
        std::hint::black_box(&held);
        let mut scope = crate::measure::AttemptScope::open();
        let kept = vec![1u8; 4 << 20]; // the attempt's own, live across pruning
        std::hint::black_box(&kept);
        drop(held); // a cache freed by pruning
        scope.pruned(2 << 20);
        let mine = vec![1u8; 3 << 20];
        std::hint::black_box(&mine);
        assert!(scope.peak() >= 7 << 20, "the attempt's 4 MiB kept across pruning and 3 MiB after: peak {}", scope.peak());
        drop((mine, kept));
    }

    /// F14 (I18): a slot whose file was replaced at its path is counted unlinked, with its bytes.
    #[pg_test]
    fn mappings_count_unlinked() {
        segments(2, 20);
        let rel = open_named("m_idx");
        crate::view::forget(&rel);
        assert!(count("w1") > 0);
        let e = manifest_of("m_idx").segments[0].clone();
        Spi::run(&format!("SELECT bitbm25.test_replace_cache_file('m_idx'::regclass, {}, 0, NULL, NULL)", e.chain.chain_id)).unwrap();
        let row = Spi::get_two::<i64, i64>("SELECT unlinked, unlinked_bytes FROM bitbm25.measure_mappings('m_idx'::regclass)").unwrap();
        assert_eq!((row.0.unwrap(), row.1.unwrap() as u64), (1, e.chain.bytes));
    }

    // ---- fix round 2 ----

    fn unlinked(index: &str) -> (i64, u64) {
        let row = Spi::get_two::<i64, i64>(&format!("SELECT unlinked, unlinked_bytes FROM bitbm25.measure_mappings('{index}'::regclass)")).unwrap();
        (row.0.unwrap(), row.1.unwrap() as u64)
    }

    /// Codex N7 (I18): a slot's file identity is the mapped file's, taken from the open file it
    /// was mapped from: a file replaced at its path, or removed, between the mapping and the
    /// slot's recording still counts as unlinked.
    #[pg_test]
    fn slot_identity_from_mapped_file() {
        segments(2, 20);
        let rel = open_named("m_idx");
        let total: u64 = manifest_of("m_idx").segments.iter().map(|e| e.chain.bytes).sum();
        fn replace(path: &std::path::Path) {
            let tmp = path.with_extension("swap");
            std::fs::copy(path, &tmp).unwrap();
            std::fs::rename(&tmp, path).unwrap();
        }
        fn remove(path: &std::path::Path) {
            std::fs::remove_file(path).unwrap();
        }
        for (hook, what) in [(replace as fn(&std::path::Path), "replaced"), (remove, "removed")] {
            crate::view::forget(&rel);
            crate::view::BEFORE_PUT_SLOT.with(|h| h.set(Some(hook)));
            assert!(count("w1") > 0);
            crate::view::BEFORE_PUT_SLOT.with(|h| h.set(None));
            assert_eq!(unlinked("m_idx"), (2, total), "{what} between mapping and recording");
        }
    }

    /// Codex N8: `CHECKSUMMED` counts the bytes a checksum read: a stop at its first chunk adds
    /// nothing, a stop after one chunk adds that chunk, and a whole checksum the mapping's length.
    #[pg_test]
    fn checksummed_counts_bytes_read() {
        // 100,000 distinct 32-byte terms: a first segment of two chunks (1.26 MB)
        Spi::run("CREATE TABLE ck (id serial, body text); CREATE INDEX ck_idx ON ck USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, tokenizer = 'whitespace')").unwrap();
        Spi::run("INSERT INTO ck (body) SELECT md5(i::text) || ' ' || md5((-i)::text) FROM generate_series(1, 50000) i").unwrap();
        flush_all("ck_idx");
        let rel = open_named("ck_idx");
        let meta = meta_of("ck_idx");
        let e = manifest_of("ck_idx").segments[0].clone();
        assert!(e.chain.bytes > 1 << 20, "two chunks at least: {} bytes", e.chain.bytes);
        let seg = crate::cache::ensure(&rel, meta.incarnation, meta.blocks, false, &e, Build::WaitForBuilder);
        let read = |stop: &dyn Fn() -> bool| {
            let before = checksummed();
            let r = crate::cache::checksum_matches(&seg, &e, crate::cache::Scope::File, stop);
            (r, checksummed() - before)
        };
        assert_eq!(read(&|| true), (None, 0), "stopped before its first chunk");
        let calls = std::cell::Cell::new(0);
        let second = || {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        assert_eq!(read(&second), (None, 1 << 20), "stopped after its first chunk");
        assert_eq!(read(&|| false), (Some(true), e.chain.bytes), "read whole");
    }

    /// Codex M1: a shrinking realloc that moves holds both blocks at once, and the peak counts
    /// them: System reallocates a 64-byte-aligned block by alloc, copy and free, so shrinking one
    /// from 8 MiB to 4 MiB holds 12 MiB.
    #[pg_test]
    fn moving_shrink_counts_overlap() {
        let scope = crate::measure::AttemptScope::open();
        let (big, small) = (std::alloc::Layout::from_size_align(8 << 20, 64).unwrap(), std::alloc::Layout::from_size_align(4 << 20, 64).unwrap());
        // SAFETY: a block of `big` reallocated to `small`'s size and freed with `small`.
        let (p, q) = unsafe {
            let p = std::alloc::alloc(big);
            assert!(!p.is_null());
            let q = std::alloc::realloc(p, big, small.size());
            assert!(!q.is_null());
            std::alloc::dealloc(q, small);
            (p as usize, q as usize)
        };
        assert_ne!(p, q, "the block moved");
        assert!(scope.peak() >= 12 << 20, "8 MiB and 4 MiB held at once: peak {}", scope.peak());
    }

    /// Codex N9: `test_widen_paths` numbers its paths after the highest it finds: with `p1`
    /// published by a row, widening by one publishes `p2`, two paths in all; asked for more
    /// than the descriptor holds, it refuses.
    #[pg_test]
    fn widen_paths_numbers_after_highest() {
        Spi::run("CREATE TABLE wp (id serial, body text, doc jsonb); CREATE INDEX wp_idx ON wp USING bitbm25 (body, doc)").unwrap();
        Spi::run(r#"INSERT INTO wp (body, doc) VALUES ('a', '{"p1": 1}')"#).unwrap();
        let paths = || {
            let rel = open_named("wp_idx");
            crate::descriptor::read_descriptor(&rel, &meta_of("wp_idx")).paths.iter().map(|p| p.path.join(".")).collect::<Vec<_>>()
        };
        assert_eq!(paths(), ["p1"]);
        Spi::run("SELECT bitbm25.test_widen_paths('wp_idx'::regclass, 1)").unwrap();
        assert_eq!(paths(), ["p1", "p2"]);
        let f = fields(&format!("SELECT bitbm25.test_widen_paths('wp_idx'::regclass, {})", crate::row::MAX_JSON_PATHS - 1));
        assert!(f[1].contains("test_widen_paths"), "{f:?}");
    }

    /// A table `t` whose index has two int columns (`id`, `n`), 8 bytes a row each, and `n`
    /// segments of `rows` rows (about 42 bytes a row).
    fn columns_index(t: &str, n: usize, rows: usize) {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, n int8); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, id, n) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..n {
            Spi::run(&format!("INSERT INTO {t} (body, n) SELECT 'w' || (i % 7) || ' s{s}', hashtext(i::text)::int8 * 1000003 FROM generate_series(1, {rows}) i")).unwrap();
            flush_all(&format!("{t}_idx"));
        }
    }

    /// The most scratch bytes held at once while `f` runs, above what was held when it began (the
    /// engine's meter).
    fn scratch_peak_after(f: impl FnOnce()) -> u64 {
        bitbm25::take_scratch_peak();
        let base = bitbm25::take_scratch_peak();
        f();
        bitbm25::take_scratch_peak() - base
    }

    /// Codex I6 (F12): the scratch limit, twice the cap, bounds a refused run's scratch apart from
    /// the output limit: the column files (two int columns of 40,000 rows, over 1 MB) are written
    /// before any output byte, so at a 16 KiB cap the scratch limit refuses the run within 32 KiB
    /// of scratch, where the output limit alone lets every column file be written first.
    #[pg_test]
    fn scratch_limit_bounds_refused_run() {
        columns_index("sc", 2, 20000);
        let ids: Vec<String> = manifest_of("sc_idx").segments.iter().map(|e| e.chain.chain_id.to_string()).collect();
        let cap: u64 = 16 << 10;
        let mut outcome = String::new();
        let peak = scratch_peak_after(|| {
            outcome = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('sc_idx'::regclass, ARRAY[{}]::int8[], false, 1::int8 << 40, {cap})", ids.join(","))).unwrap().unwrap();
        });
        assert_eq!(outcome, "output_over_cap");
        assert!(peak <= scratch_limit(cap), "scratch peaked at {peak} bytes, past twice the cap ({})", scratch_limit(cap));
    }
}
