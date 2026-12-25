//! Tests of the measure build's observers (write-path R14, R30, I15, I16, I44, I45):
//! `measure_claims`, `measure_manifest_state`'s `free_runs`, `measure_anchor`, the publication
//! gate and `measure_extension_windows`. Each reads what the observer says against what the index
//! and the statements did.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use pgrx::prelude::*;

    use crate::insert_merge_tests::tests::{insert, table, SMALL};
    use crate::test_helpers::{field, log_lines};
    use crate::testing::{manifest_of, meta_of, open_named};

    /// `measure_claims()` as (pre_extended, hold_extended, max_hold_extended, hold_repaired,
    /// max_repair_step, append_size_reads).
    fn claims() -> [i64; 6] {
        Spi::connect(|c| {
            let r = c.select("SELECT pre_extended, hold_extended, max_hold_extended, hold_repaired, max_repair_step, append_size_reads FROM bitbm25.measure_claims()", None, &[]).unwrap().first();
            std::array::from_fn(|i| r.get::<i64>(i + 1).unwrap().unwrap())
        })
    }

    /// One window of `measure_extension_windows()`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Window {
        kind: String,
        site: String,
        blocks: i64,
        pages: i64,
        start_us: i64,
        end_us: i64,
    }

    fn windows() -> Vec<Window> {
        Spi::connect(|c| {
            c.select("SELECT kind, site, blocks, pages, start_us, end_us FROM bitbm25.measure_extension_windows()", None, &[])
                .unwrap()
                .map(|r| Window {
                    kind: r.get::<String>(1).unwrap().unwrap(),
                    site: r.get::<String>(2).unwrap().unwrap(),
                    blocks: r.get::<i64>(3).unwrap().unwrap(),
                    pages: r.get::<i64>(4).unwrap().unwrap(),
                    start_us: r.get::<i64>(5).unwrap().unwrap(),
                    end_us: r.get::<i64>(6).unwrap().unwrap(),
                })
                .collect()
        })
    }

    fn now_us() -> i64 {
        Spi::get_one::<i64>("SELECT (extract(epoch FROM clock_timestamp()) * 1000000)::bigint").unwrap().unwrap()
    }

    fn blocks_of(index: &str) -> i64 {
        Spi::get_one::<i64>(&format!("SELECT pg_relation_size('{index}'::regclass) / current_setting('block_size')::bigint")).unwrap().unwrap()
    }

    /// The (kind, site) pairs of `ws`.
    fn pairs(ws: &[Window]) -> BTreeSet<(String, String)> {
        ws.iter().map(|w| (w.kind.clone(), w.site.clone())).collect()
    }

    fn set(p: &[(&str, &str)]) -> BTreeSet<(String, String)> {
        p.iter().map(|(k, s)| (k.to_string(), s.to_string())).collect()
    }

    /// `measure_claims`: the blocks a claim extends outside any hold (a claim over 64 pages) and
    /// inside its hold (one of at most 64), the most one hold extended, the blocks a hold had to
    /// repair, and the most one repair step added; none of it changes anything else.
    #[pg_test]
    fn claims_counters() {
        table("cc", "max_mutable_segment_size = 67108864");
        let rel = open_named("cc_idx");
        let before = claims();
        // 10 pages from an empty file: extended inside the one hold
        crate::page::alloc::claim(&rel, 10);
        let a = claims();
        assert_eq!((a[0] - before[0], a[1] - before[1], a[2], a[3] - before[3]), (0, 10, 10.max(before[2]), 0), "{before:?} {a:?}");
        // 200 pages: 64 at a time outside any hold, then one hold records them, extending none
        crate::page::alloc::claim(&rel, 200);
        let b = claims();
        assert_eq!((b[0] - a[0], b[1] - a[1], b[2]), (200, 0, a[2]), "{a:?} {b:?}");
        // a file shorter than the metapage says: the claim repairs it outside its hold, one call
        // (at most 64 blocks) at a time, and no hold repairs anything
        let short = meta_of("cc_idx").blocks + 100;
        crate::page::meta::update_meta(&rel, |m| m.blocks = short);
        crate::page::alloc::claim(&rel, 1);
        let c = claims();
        assert!((1..=64).contains(&c[4]), "the most one repair step added: {c:?}");
        assert_eq!(c[3] - b[3], 0, "no hold repaired");
        // a caller that didn't repair (none should): its hold repairs, and says so
        crate::page::meta::update_meta(&rel, |m| m.blocks += 5);
        crate::page::meta::update_meta(&rel, |m| crate::page::alloc::extend(&rel, m, 1, 1));
        let d = claims();
        assert_eq!(d[3] - c[3], 5, "the hold repaired the five blocks it found missing: {c:?} {d:?}");
    }

    /// I45's fast path: an append whose record fits the tail page reads no file size. A statement
    /// stream of single-row INSERTs into an empty list reads it once for each page the list gained
    /// (its first page plus the tail's ordinal), not once for each of the thousand.
    #[pg_test]
    fn append_fast_path() {
        table("af", "max_mutable_segment_size = 67108864");
        let before = claims()[5];
        for i in 0..1000 {
            Spi::run(&format!("INSERT INTO af (body) VALUES ('word{i} common words of one short row')")).unwrap();
        }
        let tail: i64 = Spi::get_one("SELECT tail FROM bitbm25.measure_manifest_state('af_idx'::regclass)").unwrap().unwrap();
        let pages = (tail >> 16) + 1;
        assert!(pages >= 5, "the thousand rows filled several pages: {pages}");
        assert_eq!(claims()[5] - before, pages, "one size read for each page the list gained, not 1000");
    }

    /// `measure_manifest_state` appends `free_runs`: the runs of the manifest's free list, after
    /// the five columns the benchmark's capture reads.
    #[pg_test]
    fn manifest_state_free_runs() {
        table("fr", "max_mutable_segment_size = 67108864");
        let state = || {
            Spi::connect(|c| {
                let t = c.select("SELECT * FROM bitbm25.measure_manifest_state('fr_idx'::regclass)", None, &[]).unwrap();
                let cols = t.columns().unwrap();
                let r = t.first();
                (cols, (1..=6).map(|i| r.get::<i64>(i).unwrap().unwrap()).collect::<Vec<_>>())
            })
        };
        let (cols, v) = state();
        assert_eq!(cols, 6, "the five columns, then free_runs");
        assert_eq!(v[5], 0, "no free page yet");
        Spi::run("SELECT bitbm25.test_fragment_free('fr_idx'::regclass, 12)").unwrap();
        let (_, v) = state();
        assert_eq!(v[5], 12, "twelve one-page runs");
        assert_eq!(v[5], manifest_of("fr_idx").free.runs().len() as i64);
    }

    /// `measure_anchor` returns the incarnation, generation and segment count `measure_manifest_state`
    /// has, and logs them as one `anchor` line with its label; a label that isn't one word is refused.
    #[pg_test]
    fn anchor_logs_the_state() {
        table("an", "max_mutable_segment_size = 67108864");
        insert("an", 0, 100, 64);
        crate::test_helpers::flush_all("an_idx");
        let oid = open_named("an_idx").oid().to_u32().to_string();
        let mut got = (0, 0, 0);
        let lines = log_lines("bitbm25 anchor:", || {
            got = Spi::connect(|c| {
                let r = c.select("SELECT incarnation, generation, segments FROM bitbm25.measure_anchor('an_idx'::regclass, 'start')", None, &[]).unwrap().first();
                (r.get::<i64>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap())
            });
        });
        let m = meta_of("an_idx");
        assert_eq!(got, (m.incarnation as i64, m.generation as i64, manifest_of("an_idx").segments.len() as i64));
        assert_eq!(lines.len(), 1, "{lines:#?}");
        let l = &lines[0];
        assert_eq!((field(l, "label"), field(l, "index"), field(l, "incarnation"), field(l, "generation"), field(l, "segments")), ("start", oid.as_str(), got.0.to_string().as_str(), got.1.to_string().as_str(), got.2.to_string().as_str()), "{l}");
        for bad in ["two words", "", "tab\there"] {
            let r = crate::diag::catching(|| Spi::run(&format!("SELECT bitbm25.measure_anchor('an_idx'::regclass, '{bad}')")).unwrap());
            assert!(r.is_err_and(|e| e.contains("label")), "{bad:?} is refused");
        }
    }

    /// The publication gate: a setting of this build, off by default, that an inserter merge's
    /// publication waits on. With nobody holding the key it passes at once and leaves no advisory
    /// lock behind (a driver's hold, and the wait it makes, is t/049's).
    #[pg_test]
    fn publication_gate_passes_when_free() {
        assert_eq!(Spi::get_one::<String>("SHOW bitbm25.measure_publication_gate").unwrap().unwrap(), "0");
        table("pg", &format!("{SMALL}, merge_on_insert = true"));
        Spi::run("SET bitbm25.measure_publication_gate = 4242").unwrap();
        let before = crate::insert_merge::counters().merges;
        insert("pg", 0, 4000, 200);
        assert_eq!(crate::insert_merge::counters().merges, before + 1, "the merge passed its gate: {:?}", crate::insert_merge::last());
        // this backend's alone: the tests beside this one take advisory locks too
        let held: i64 = Spi::get_one("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()").unwrap().unwrap();
        assert_eq!(held, 0, "the gate's lock was released once taken");
        // a negative key is no key
        assert!(crate::diag::catching(|| Spi::run("SET bitbm25.measure_publication_gate = -1").unwrap()).is_err());
    }

    /// Every block the file grows has a window of the work that grew it, and the windows' blocks
    /// sum to the file's growth: the flushing statements of an index that merges, an append's new
    /// pages and the manifest's claims included. Each work's windows are at the sites it holds:
    /// the flush's and the merge's claim hold, swap and publish, the manifest claim's hold, the
    /// append's hold.
    #[pg_test]
    fn windows_account_for_growth() {
        table("wa", &format!("{SMALL}, merge_on_insert = true"));
        windows();
        let (size0, t0) = (blocks_of("wa_idx"), now_us());
        insert("wa", 0, 6000, 200);
        let t1 = now_us();
        let ws = windows();
        let grown = blocks_of("wa_idx") - size0;
        assert!(grown > 100, "the statement grew the index: {grown}");
        assert_eq!(ws.iter().map(|w| w.blocks).sum::<i64>(), grown, "every extension has a window: {ws:#?}");
        assert_eq!(
            pairs(&ws),
            set(&[("append", "hold"), ("flush", "hold"), ("flush", "swap"), ("flush", "publish"), ("manifest", "hold"), ("merge", "hold"), ("merge", "swap"), ("merge", "publish")]),
            "{ws:#?}"
        );
        for w in &ws {
            assert!(t0 <= w.start_us && w.start_us <= w.end_us && w.end_us <= t1, "a window lies inside the statement, in Unix microseconds: {w:?} ({t0}..{t1})");
            match (w.kind.as_str(), w.site.as_str()) {
                ("append", "hold") => assert_eq!((w.blocks, w.pages), (1, 0), "only an append that grew the file is a window: {w:?}"),
                (_, "swap" | "publish") => assert_eq!((w.blocks, w.pages), (0, 0), "{w:?}"),
                (_, "hold") => assert!(w.pages > 0 || w.blocks == 0, "a hold that extended recorded pages: {w:?}"),
                _ => {}
            }
        }
        let by_kind: BTreeMap<&str, usize> = ws.iter().filter(|w| w.site == "publish").fold(BTreeMap::new(), |mut m, w| {
            *m.entry(w.kind.as_str()).or_default() += 1;
            m
        });
        assert_eq!(by_kind.get("merge"), Some(&1), "one merge publication: {by_kind:?}");
        assert!(by_kind["flush"] >= 2, "{by_kind:?}");
        // the merge-off control: no merge window at all
        Spi::run("ALTER INDEX wa_idx SET (merge_on_insert = false)").unwrap();
        windows();
        insert("wa", 6000, 6000, 200);
        let off = windows();
        assert!(off.iter().all(|w| w.kind != "merge"), "{off:#?}");
    }

    /// A claim over 64 pages extends outside any hold, a window for each extension call (at the
    /// site `extend`, its blocks), then holds that record them; a short file's repair is a window of
    /// its own kind, `repair`, and the windows drain: a second call sees none.
    #[pg_test]
    fn windows_of_a_large_claim_and_a_repair() {
        table("wl", "max_mutable_segment_size = 67108864");
        let rel = open_named("wl_idx");
        windows();
        let before = blocks_of("wl_idx");
        crate::page::alloc::claim(&rel, 200);
        let ws = windows();
        assert_eq!(ws.iter().filter(|w| w.site == "extend").map(|w| w.blocks).sum::<i64>(), 200, "{ws:#?}");
        assert!(ws.iter().filter(|w| w.site == "extend").all(|w| w.blocks <= 64 && w.kind == "other"), "{ws:#?}");
        assert_eq!(ws.iter().filter(|w| w.site == "hold").map(|w| w.pages).sum::<i64>(), 200, "the holds record the claim: {ws:#?}");
        assert_eq!(ws.iter().map(|w| w.blocks).sum::<i64>(), blocks_of("wl_idx") - before);
        assert!(windows().is_empty(), "the list is emptied by each call");
        let short = meta_of("wl_idx").blocks + 70;
        crate::page::meta::update_meta(&rel, |m| m.blocks = short);
        crate::page::alloc::claim(&rel, 1);
        let ws = windows();
        let repaired: Vec<&Window> = ws.iter().filter(|w| w.kind == "repair").collect();
        assert!(!repaired.is_empty() && repaired.iter().all(|w| w.site == "extend"), "{ws:#?}");
        assert_eq!(repaired.iter().map(|w| w.blocks).sum::<i64>(), 70, "{ws:#?}");
    }

    /// More windows than the static list keeps, unread: the next call raises rather than answer
    /// with a short list, and the list is empty again after it.
    #[pg_test]
    fn windows_overflow_raises() {
        table("wo", "max_mutable_segment_size = 67108864");
        let rel = open_named("wo_idx");
        windows();
        for _ in 0..8300 {
            drop(crate::page::alloc::claim(&rel, 1));
        }
        let r = crate::diag::catching(windows);
        assert!(r.as_ref().is_err_and(|e| e.contains("extension-windows-overflowed") || e.contains("dropped later ones")), "{:?}", r.map(|w| w.len()));
        assert!(windows().is_empty(), "the failed call emptied the list");
    }

    /// The AM sites' accounting: a site records the heap it held above the level it began at, the
    /// most over its class's sites, and a site inside another is the inner class's own: what it
    /// held while open and what it kept are not the outer site's. None counts outside an armed
    /// attempt.
    #[pg_test]
    fn site_peaks_nest() {
        use crate::measure::{site, site_peaks, sites_attempt, Am};
        let grab = |n: usize| std::hint::black_box(Vec::<u8>::with_capacity(n));
        let near = |got: usize, want: usize| assert!(got.abs_diff(want) <= 4096, "{got} is not within 4 KiB of {want}");
        sites_attempt(true);
        let kept;
        {
            let _a2 = site(Am::A2);
            drop(grab(100_000)); // A2's own, freed
            let held = grab(100_000); // A2's own, kept
            {
                let _a3 = site(Am::A3);
                drop(grab(4 << 20)); // A3's, freed
                kept = grab(50_000); // A3's, kept after it closes
            }
            let after = grab(200_000); // A2's own again, beside what it kept
            drop((held, after));
        }
        let p = site_peaks();
        near(p[Am::A3 as usize], 4 << 20);
        near(p[Am::A2 as usize], 300_000); // what it kept and what it added after, never what A3 kept
        assert_eq!((p[Am::A1 as usize], p[Am::A4 as usize], p[Am::A5 as usize], p[Am::A6 as usize]), (0, 0, 0, 0));
        // the most over a class's sites, not their sum
        {
            let _a2 = site(Am::A2);
            drop(grab(2 << 20));
        }
        near(site_peaks()[Am::A2 as usize], 2 << 20);
        {
            let _a2 = site(Am::A2);
            drop(grab(1 << 10));
        }
        near(site_peaks()[Am::A2 as usize], 2 << 20);
        drop(kept);
        // a new attempt starts from zero; outside one nothing is measured
        sites_attempt(true);
        assert_eq!(site_peaks(), [0; 6]);
        sites_attempt(false);
        {
            let _a1 = site(Am::A1);
            drop(grab(1 << 20));
        }
        assert_eq!(site_peaks(), [0; 6], "no attempt, no measure");
    }

    /// An inserter merge's sites: each class of R14's table has its charge (the AM terms at the
    /// planned manifest, which sum to the record's `am`) and the heap its sites held, each class's
    /// site reached by a merge that maps its inputs, claims and swaps.
    #[pg_test]
    fn attempt_sites() {
        table("st", &format!("{SMALL}, merge_on_insert = true"));
        insert("st", 0, 4000, 200);
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        let rows: Vec<(String, Option<i64>, i64)> = Spi::connect(|c| {
            c.select("SELECT class, charge, peak FROM bitbm25.test_last_merge_sites()", None, &[])
                .unwrap()
                .map(|r| (r.get::<String>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap(), r.get::<i64>(3).unwrap().unwrap()))
                .collect()
        });
        assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["A1", "A2", "A3", "A4", "A5", "A6"], "{rows:?}");
        assert_eq!(rows.iter().map(|r| r.1.unwrap()).sum::<i64>(), r.am.unwrap(), "the charges are the AM terms: {rows:?}");
        for (class, charge, peak) in &rows {
            assert!(*peak > 0, "{class}'s site was reached: {rows:?}");
            assert!(peak <= &charge.unwrap(), "{class} held {peak} bytes, past its charge {charge:?}: {rows:?}");
        }
        // an attempt that admitted no run has no charges
        Spi::run("SELECT bitbm25.test_insert_merge('st_idx'::regclass)").unwrap();
        let after = crate::insert_merge::last();
        if after.am.is_none() {
            assert!(after.site_charges.iter().all(Option::is_none), "{after:?}");
        }
    }

    /// `test_segment_metadata` is `Segment::metadata_bytes` of the segment's header, read from its
    /// cache file if the server has one and from its chain if not: the two agree.
    #[pg_test]
    fn segment_metadata_from_file_or_chain() {
        table("sm", "max_mutable_segment_size = 67108864");
        insert("sm", 0, 200, 80);
        crate::test_helpers::flush_all("sm_idx");
        let m = manifest_of("sm_idx");
        let e = &m.segments[0];
        let meta = meta_of("sm_idx");
        let file = std::fs::read(crate::cache::segment_path(&open_named("sm_idx"), meta.incarnation, e)).expect("a flush installs its cache file");
        let want = ::bitbm25::Segment::metadata_bytes(&file).unwrap() as i64;
        let ask = || Spi::get_one::<i64>(&format!("SELECT bitbm25.test_segment_metadata('sm_idx'::regclass, {})", e.chain.chain_id)).unwrap().unwrap();
        assert!(want > 0);
        assert_eq!(ask(), want, "from the file");
        Spi::run(&format!("SELECT bitbm25.test_remove_cache_file('sm_idx'::regclass, {})", e.chain.chain_id)).unwrap();
        assert_eq!(ask(), want, "from the chain, the file gone");
        assert!(crate::diag::catching(|| Spi::get_one::<i64>("SELECT bitbm25.test_segment_metadata('sm_idx'::regclass, 999999)")).is_err(), "a chain id the manifest lacks");
    }

    /// Codex I2: `view::table_bytes` bounds what each slot table made `with_capacity(n)`
    /// allocates, measured by the counting allocator, at sizes on both sides of a doubling, and
    /// from 15 entries up (where hashbrown's bucket rule is the formula's) is within 32 bytes of it.
    #[pg_test]
    fn slot_table_bytes_bound() {
        let mut bad = Vec::new();
        for n in [1, 3, 7, 8, 14, 15, 16, 28, 29, 64, 100, 1000, 28_672, 28_673, 100_000] {
            for (i, (measured, bound)) in crate::view::measured_tables(n).into_iter().enumerate() {
                if measured > bound || (n >= 15 && bound - measured > 32) {
                    bad.push(format!("table {i} at {n}: measured {measured}, bound {bound}"));
                }
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }

    /// Codex I2: admission counts the growth of the backend's slot tables. Twin indexes of two
    /// fresh segments each; SEGMENTS filled with copies of a real slot (keys of no index) to at
    /// least 28,672 slots. With room for 64 more, the first twin's attempt maps both its segments
    /// and merges: its estimate. With no room, a put grows the table, a replacement of several MiB
    /// allocated in the attempt: at that estimate plus FIXED_BYTES and 1 MiB, the second twin's
    /// attempt defers at planning, refusal 'slot-growth', with nothing probed, taken or claimed
    /// and the table as it was. With 16 MiB more it merges, the growth measured in A3's site and
    /// within A3's charge, the attempt's peak within its estimate (RED: the attempt merged at the
    /// first budget, the replacement uncharged, A3's peak past its charge).
    #[pg_test]
    fn slot_growth_admitted() {
        use crate::insert_merge_tests::tests::set_budget;
        use crate::merge::FIXED_BYTES;
        let twin = |t: &str| {
            table(t, "max_mutable_segment_size = 67108864");
            for s in 0..2 {
                insert(t, s * 50, 50, 256);
                crate::test_helpers::flush_all(&format!("{t}_idx"));
            }
            open_named(&format!("{t}_idx"))
        };
        let (a, b) = (twin("ga"), twin("gb"));
        // a real slot to copy, then each twin cold: its attempt maps both its segments
        Spi::run("SELECT bitbm25.test_search('ga_idx'::regclass, 'x', 1)").unwrap();
        crate::view::fill_slots(28_672, 64);
        crate::view::forget(&a);
        crate::view::forget(&b);
        set_budget(1 << 30);
        crate::insert_merge::attempt(&a);
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.maps), ("merged", 2), "{r:?}");
        let e0 = r.estimate.expect("an estimate") as u64;
        // no room: the next put grows the table
        let (len, cap) = crate::view::fill_slots(28_672, 0);
        assert!(cap >= 28_672 && len == cap, "{len} slots in a table of {cap}");
        set_budget(e0 + FIXED_BYTES + (1 << 20));
        crate::insert_merge::attempt(&b);
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.refusal, r.probes, r.chain_ids_taken, r.claimed_pages.as_str()), ("deferred_planning", "slot-growth", 0, 0, ""), "{r:?}");
        assert_eq!(crate::view::slot_table(), (len, cap), "the table neither grown nor rebuilt");
        set_budget(e0 + FIXED_BYTES + (16 << 20));
        crate::insert_merge::attempt(&b);
        Spi::run("RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.maps), ("merged", 2), "{r:?}");
        let grown = crate::view::slot_table().1;
        assert!(grown > cap, "the table grew in the attempt: {cap} to {grown}");
        let (charge, peak) = (r.site_charges[2].unwrap_or(0), r.site_peaks[2]);
        assert!(peak >= 2 << 20 && peak <= charge, "A3: the growth measured ({peak} bytes) and within its charge ({charge}): {r:?}");
        let estimate = r.estimate.expect("an estimate") as u64;
        assert!(r.heap_peak as u64 <= estimate + FIXED_BYTES, "the attempt's peak {} within its estimate {estimate} + FIXED_BYTES", r.heap_peak);
    }

    /// Task 10 fix 4 (C): admission counts the continuation's growth. An index of two fresh
    /// segments whose cache files are gone, so its attempt remembers a miss; REJECTIONS' misses
    /// filled with keys of no index until full, so remembering it grows the table, a replacement
    /// of about 4 MiB. At planning's floor (its manifest and the slot tables' growth) plus 1 MiB the
    /// attempt defers, refusal 'rejection-growth', with nothing probed past the miss and the table
    /// as it was. With 16 MiB more it remembers the miss: the run left not cached, the growth
    /// measured in A3's site and within the growth the refusal charged, the attempt's peak within
    /// all it charged (RED: the run left not cached at the first budget, the growth uncharged).
    #[pg_test]
    fn rejection_growth_admitted() {
        use crate::insert_merge_tests::tests::set_budget;
        use crate::merge::{FIXED_BYTES, K_PLAN, K_READ, REJECTIONS};
        table("rg", "max_mutable_segment_size = 67108864");
        for s in 0..2 {
            insert("rg", s * 50, 50, 256);
            crate::test_helpers::flush_all("rg_idx");
        }
        let rel = open_named("rg_idx");
        let ids: Vec<u64> = manifest_of("rg_idx").segments.iter().map(|e| e.chain.chain_id).collect();
        for id in &ids {
            Spi::run(&format!("SELECT bitbm25.test_remove_cache_file('rg_idx'::regclass, {id})")).unwrap();
        }
        crate::view::forget(&rel);
        let (len, cap) = REJECTIONS.with(|r| r.borrow_mut().fill_misses(28_672));
        assert!(cap >= 28_672 && len == cap, "{len} misses in a table of {cap}");
        let floor = || (K_READ + K_PLAN) * meta_of("rg_idx").manifest.bytes + crate::view::Room::of(rel.oid(), crate::merge::INSERT_MAP_LIMIT).bytes() + FIXED_BYTES;
        let floor0 = floor();
        set_budget(floor0 + (1 << 20));
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.refusal, r.probes, r.chain_ids_taken), ("deferred_planning", "rejection-growth", 1, 0), "{r:?}");
        assert_eq!(REJECTIONS.with(|r| r.borrow().misses_table()), (len, cap), "the table neither grown nor rebuilt");
        let charged = r.need.expect("the refusal's need") as u64 - floor0;
        assert!(charged >= 4 << 20, "the growth charged: {charged}");
        let floor1 = floor();
        set_budget(floor1 + (16 << 20));
        crate::insert_merge::attempt(&rel);
        Spi::run("RESET maintenance_work_mem").unwrap();
        let r = crate::insert_merge::last();
        assert_eq!((r.outcome, r.chain_ids_taken), ("no_run", 0), "{r:?}");
        assert!(REJECTIONS.with(|r| r.borrow().misses_table()).1 > cap, "the table grew in the attempt");
        let peak = r.site_peaks[2] as u64;
        assert!(peak >= 4 << 20 && peak <= charged, "A3: the growth measured ({peak} bytes) and within its charge ({charged}): {r:?}");
        assert!(r.heap_peak as u64 <= floor1 + charged, "the attempt's peak {} within all it charged {}", r.heap_peak, floor1 + charged);
    }

    /// Task 10 fix 4 (C): `Rejections::growth` bounds what remembering a miss or a refusal
    /// allocates at its peak, measured by the counting allocator, from tables with no room left
    /// at sizes on both sides of a doubling; where a table of 15 entries or more is rebuilt (and
    /// no new set beside it) within 32 bytes of it, and nothing for what is already remembered.
    #[pg_test]
    fn rejection_growth_bound() {
        let mut bad = Vec::new();
        for n in [1, 3, 7, 14, 15, 16, 28, 29, 100, 1000, 28_672, 28_673] {
            for (what, measured, charge, exact) in crate::merge::measured_rejections(n) {
                if measured > charge || (exact && charge - measured > 32) {
                    bad.push(format!("{what} at {n}: measured {measured}, charged {charge}"));
                }
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }
}
