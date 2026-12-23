//! Tests of write-path Task 10's claims and what an ending leaves behind (findings 7 and 9 of the
//! revision 13 re-check): the pages and holds a merge's claim takes, the pages a cancelled attempt
//! gives back, and the mappings a published merge drops.
//! Each drives `insert_merge::attempt` on a fixture it has just read, so the free pages it reads are
//! the ones the claim then takes (a statement's own flush and manifest claims would take some
//! first).

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use pgrx::prelude::*;

    use crate::insert_merge::{claim_pages, Record};
    use crate::insert_merge_tests::tests::{all_in_flight, flushes, in_flight, insert, table, SMALL};
    use crate::page::alloc::{self, Claim, Points, Runs, TakeId};
    use crate::page::CAPACITY;
    use crate::test_helpers::flush_all;
    use crate::testing::{manifest_of, meta_of, open_named};

    /// The pages free now on `index`: its manifest's free list less every claim in flight.
    pub(crate) fn effective_free(index: &str) -> Vec<u32> {
        let rel = open_named(index);
        alloc::free_now(&rel, &meta_of(index), usize::MAX).pages().collect()
    }

    pub(crate) fn pages_of(text: &str) -> Vec<u32> {
        text.split(',').filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect()
    }

    /// One row of `test_claim_holds()`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Hold {
        pub(crate) claim: i64,
        pub(crate) kind: String,
        pub(crate) hold: i32,
        pub(crate) recorded: Vec<u32>,
        pub(crate) free_scans: i32,
        pub(crate) hold_extended: i32,
        pub(crate) pre_extended: i32,
        pub(crate) extend_calls: Vec<u32>,
    }

    /// The claim holds recorded since the last call (a query: it raises if the trace filled up).
    fn holds() -> Vec<Hold> {
        Spi::connect(|c| {
            c.select("SELECT claim, kind, hold, recorded, free_scans, hold_extended, pre_extended, extend_calls FROM bitbm25.test_claim_holds()", None, &[])
                .unwrap()
                .map(|r| Hold {
                    claim: r.get::<i64>(1).unwrap().unwrap(),
                    kind: r.get::<String>(2).unwrap().unwrap(),
                    hold: r.get::<i32>(3).unwrap().unwrap(),
                    recorded: pages_of(&r.get::<String>(4).unwrap().unwrap()),
                    free_scans: r.get::<i32>(5).unwrap().unwrap(),
                    hold_extended: r.get::<i32>(6).unwrap().unwrap(),
                    pre_extended: r.get::<i32>(7).unwrap().unwrap(),
                    extend_calls: pages_of(&r.get::<String>(8).unwrap().unwrap()),
                })
                .collect()
        })
    }

    /// `f` with the claim trace on, and the holds it recorded.
    pub(crate) fn traced<T>(f: impl FnOnce() -> T) -> (T, Vec<Hold>) {
        holds();
        Spi::run("SET bitbm25.test_claim_trace = on").unwrap();
        let r = f();
        Spi::run("RESET bitbm25.test_claim_trace").unwrap();
        (r, holds())
    }

    // ---- the page count ----

    /// A chain of `len` bytes takes one page per `CAPACITY` bytes, at least one: the boundaries a
    /// merge's output can't be tuned to (a segment's length moves in steps of its content).
    #[pg_test]
    fn claim_pages_boundaries() {
        let c = CAPACITY as u64;
        assert_eq!(c % 8, 0, "a page's capacity is a multiple of 8, as segment lengths are");
        for (len, pages) in [(0, 1), (8, 1), (c - 8, 1), (c, 1), (c + 8, 2), (2 * c, 2), (2 * c + 8, 3), (64 * c, 64), (64 * c + 8, 65), (65 * c, 65), (65 * c + 8, 66)] {
            assert_eq!(claim_pages(len), pages, "{len} bytes");
        }
    }

    // ---- the claim of a merge ----

    /// A merge by `attempt` of two segments of `rows` rows each, 64 bytes of words a row, in a
    /// table of its own (a 1 MiB flush, so a 4 MiB cap), with its claim observed: the effective free
    /// pages read just before, `fragment` of them first split into that many one-page runs.
    struct Observed {
        r: Record,
        free: Vec<u32>,
        holds: Vec<Hold>,
        index: String,
    }

    fn observe(t: &str, rows: i64, fragment: Option<i32>) -> Observed {
        table(t, "max_mutable_segment_size = 1048576");
        for s in 0..2 {
            insert(t, s * rows, rows, 64);
            flush_all(&format!("{t}_idx"));
        }
        let index = format!("{t}_idx");
        if let Some(k) = fragment {
            let freed = Spi::get_one::<String>(&format!("SELECT bitbm25.test_fragment_free('{index}'::regclass, {k})")).unwrap().unwrap();
            assert_eq!(effective_free(&index), pages_of(&freed), "the free list is exactly the {k} one-page runs");
        }
        let free = effective_free(&index);
        let rel = open_named(&index);
        let ((), holds) = traced(|| crate::insert_merge::attempt(&rel));
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        Observed { r, free, holds: holds.into_iter().filter(|h| h.kind == "merge").collect(), index }
    }

    /// What a claim of `n` pages did over the free pages `free` (finding 9): `taken` the first
    /// free pages, the rest extended; one hold up to 64 pages, or when the free pages cover them
    /// all (no empty second hold), else two with nobody else extending; the first hold extends
    /// within itself only up to 64 pages.
    fn check_claim(what: &str, n: usize, free: &[u32], stats: (u32, u32, u32), holds: &[Hold], claimed: &[u32]) {
        let taken = n.min(free.len());
        assert_eq!(claimed.len(), n, "{what}");
        let claimed_set: BTreeSet<u32> = claimed.iter().copied().collect();
        let first_free: BTreeSet<u32> = free.iter().take(taken).copied().collect();
        assert_eq!(claimed_set.iter().filter(|p| free.contains(p)).copied().collect::<BTreeSet<u32>>(), first_free, "{what}: the first {taken} free pages, no other free page");
        let (stats_holds, extended, max_hold) = stats;
        let want_holds = if n <= 64 || taken == n { 1 } else { 2 };
        assert_eq!(stats_holds, want_holds, "{what}: {n} pages, {taken} of them free");
        assert_eq!(extended as usize, n - taken, "{what}: extended = pages - the free pages taken");
        assert!(max_hold <= 64, "{what}: no hold extends past 64");
        assert_eq!(holds.len() as u32, want_holds, "{what}: {holds:?}");
        assert!(holds.windows(2).all(|w| w[0].claim == w[1].claim) && holds.iter().enumerate().all(|(i, h)| h.hold == i as i32 + 1), "{what}: one claim, holds numbered: {holds:?}");
        let recorded: BTreeSet<u32> = holds.iter().flat_map(|h| h.recorded.iter().copied()).collect();
        assert_eq!(recorded, claimed_set, "{what}: the holds recorded the claim's pages");
        assert_eq!(holds.iter().map(|h| h.free_scans).sum::<i32>(), 1, "{what}: one scan of the free list");
        assert_eq!(holds.iter().map(|h| h.hold_extended + h.pre_extended).sum::<i32>() as usize, n - taken, "{what}");
        assert!(holds.iter().all(|h| h.hold_extended <= 64 && h.extend_calls.iter().all(|&c| c <= 64) && h.extend_calls.iter().sum::<u32>() as i32 == h.pre_extended), "{what}: {holds:?}");
        if n > 64 {
            assert_eq!(holds[0].hold_extended, 0, "{what}: a claim over 64 pages extends outside its first hold");
        }
    }

    fn check_observed(what: &str, o: &Observed) -> usize {
        let r = &o.r;
        let n = claim_pages(r.output_bytes as u64) as usize;
        assert_eq!(r.output_bytes % 8, 0, "{what}: a segment's length is a multiple of 8: {}", r.output_bytes);
        let claimed = pages_of(&r.claimed_pages);
        check_claim(what, n, &o.free, (r.holds as u32, r.extended as u32, r.max_hold_extended as u32), &o.holds, &claimed);
        assert_eq!(r.free_scans, 1, "{what}");
        let after: BTreeSet<u32> = effective_free(&o.index).into_iter().collect();
        assert!(claimed.iter().all(|p| !after.contains(p)), "{what}: after the swap no claimed page is free");
        let free_listed = Spi::get_one::<String>(&format!("SELECT bitbm25.test_free_pages('{}'::regclass)", o.index)).unwrap().unwrap();
        assert!(pages_of(&free_listed).iter().all(|p| !claimed.contains(p)), "{what}: nor listed free");
        assert!(r.heap_peak as u64 <= r.estimate.unwrap() as u64 + crate::merge::FIXED_BYTES, "{what}: heap peak {} within the estimate and FIXED_BYTES", r.heap_peak);
        n
    }

    /// C17, C3, I10, finding 9: the pages and holds of a merge's claim, read from the record and
    /// the claim's own rows of `test_claim_holds()` (the merge's picked out by kind), derived from
    /// the output's length, the free pages read just before and what the claim could take, never
    /// a count fixed beforehand: outputs of about one page, a few pages, and over 64, from an
    /// empty free list (two holds beyond 64 pages) and over one-page free runs covering them (one
    /// hold, no empty second one), the cap-sized claim of the plan's A5 being the room test's.
    /// Exact page counts, and so the 64/65 boundary, are `claim_exact_boundaries`' (a merge's
    /// output can't be dialed to the byte).
    #[pg_test]
    fn claim_exact() {
        let tiny = observe("ce1", 20, None);
        assert_eq!(check_observed("tiny", &tiny), 1, "a few short rows are one page");
        let few = observe("ce2", 300, None);
        assert!(check_observed("few", &few) >= 2, "{:?}", few.r);
        let big = observe("ce3", 6_000, None);
        let n = check_observed("big, unfragmented", &big);
        assert!(n > 64, "the big output ({} bytes) is over 64 pages", big.r.output_bytes);
        assert!(big.free.len() < n, "the free list ({}) doesn't cover the {n} pages", big.free.len());
        assert_eq!(big.r.holds, 2);
        // the same output over one-page runs that cover it: all in the first hold
        let frag = observe("ce4", 6_000, Some(n as i32 + 8));
        assert_eq!(check_observed("big, fragmented", &frag), n);
        assert_eq!((frag.r.holds, frag.r.extended), (1, 0), "the free runs cover the claim: one hold, nothing extended: {:?}", frag.r);
        assert_eq!(frag.holds.len(), 1, "no empty second hold: {:?}", frag.holds);
    }

    /// C17, I10, finding 9: exact page counts through `try_claim`, over an empty free list and over
    /// one-page runs that do and don't cover the claim: 1 and 64 pages one hold, 65 and more two
    /// unless the free pages cover them all, the blocks it extended as many as the free pages left
    /// short, each hold's extension within 64.
    #[pg_test]
    fn claim_exact_boundaries() {
        // (4,100 pages, a 32 MB output: sixty-four extension calls outside any hold, then two holds)
        for (n, runs) in [(1u32, 0), (64, 0), (65, 0), (128, 0), (129, 0), (64, 64), (65, 65), (65, 100), (130, 70), (200, 200), (4_100, 0)] {
            let t = format!("cb_{n}_{runs}");
            table(&t, SMALL);
            let index = format!("{t}_idx");
            if runs > 0 {
                Spi::run(&format!("SELECT bitbm25.test_fragment_free('{index}'::regclass, {runs})")).unwrap();
            }
            let free = effective_free(&index);
            assert!(free.len() >= runs as usize, "{t}: the free list before: {free:?}");
            let rel = open_named(&index);
            let (c, h) = traced(|| crate::diag::catching(|| alloc::try_claim(&rel, n, &|| false, &|_| true, Points::Generic, &|_| {}, TakeId::No).unwrap_or_else(|u| panic!("a claim that stops for nothing: {u:?}"))).unwrap());
            let claimed = c.claim.pages.pages().collect::<Vec<u32>>();
            let h: Vec<Hold> = h.into_iter().filter(|h| h.kind == "claim").collect();
            check_claim(&t, n as usize, &free, (c.stats.holds, c.stats.extended(), c.stats.max_hold_extended), &h, &claimed);
        }
    }

    /// The most one-page runs a claim from a fresh owner can record (the encoded metapage within
    /// half the page), from the metapage as it stands.
    fn runs_that_fit(index: &str) -> u32 {
        let meta = meta_of(index);
        let (mut lo, mut hi) = (0u32, 2000u32);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut m = meta.clone();
            m.in_flight.push(Claim { owner: pg_sys::TransactionId::from(4_000_000u32), pages: Runs::from_pages((0..mid).map(|i| 1_000_000 + 2 * i)), unused: Runs::default() });
            // the rule itself (half the page), not `has_room`, which the claim under test asks
            if crate::page::meta::encoded_len(&m) <= CAPACITY / 2 {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    /// R14's A5, C17, finding 7: the room rule at its edge, computed from the actual metapage (an
    /// ordinary 8 KiB build fits fewer than 500 runs beside the metapage's fixed fields, and a
    /// claim whose free pages would crowd it takes none of them). Over `fit + 8` one-page free runs,
    /// a claim of `fit` pages takes exactly those runs and extends nothing; a claim of `fit + 1`
    /// takes none of them, and extends its pages as one run.
    #[pg_test]
    fn free_runs_within_room() {
        let mut fits = Vec::new();
        for (name, want_free) in [("fr1", true), ("fr2", false)] {
            table(name, SMALL);
            let index = format!("{name}_idx");
            let fit = runs_that_fit(&index);
            assert!((100..800).contains(&fit), "{fit} runs fit the metapage beside its fixed fields");
            Spi::run(&format!("SELECT bitbm25.test_fragment_free('{index}'::regclass, {})", fit + 8)).unwrap();
            let free = effective_free(&index);
            assert_eq!(free.len() as u32, fit + 8);
            assert_eq!(runs_that_fit(&index), fit, "the metapage, a dead claim's record gone, fits the same");
            let rel = open_named(&index);
            let n = if want_free { fit } else { fit + 1 };
            let (c, h) = traced(|| crate::diag::catching(|| alloc::try_claim(&rel, n, &|| false, &|_| true, Points::Generic, &|_| {}, TakeId::No).unwrap_or_else(|u| panic!("a claim: {u:?}"))).unwrap());
            let claimed: Vec<u32> = c.claim.pages.pages().collect();
            let h: Vec<Hold> = h.into_iter().filter(|h| h.kind == "claim").collect();
            if want_free {
                assert_eq!(claimed, free[..fit as usize].to_vec(), "the first {fit} one-page runs");
                assert_eq!((c.stats.holds, c.stats.extended()), (1, 0), "one hold, nothing extended: {h:?}");
                assert_eq!(h.len(), 1, "{h:?}");
            } else {
                assert!(claimed.iter().all(|p| !free.contains(p)), "none of the free runs: they would crowd the metapage");
                assert_eq!((c.stats.holds, c.stats.extended()), (2, n), "no free page: two holds, every page extended");
                assert_eq!(h.iter().map(|h| h.recorded.len()).collect::<Vec<_>>(), vec![0, n as usize], "{h:?}");
            }
            fits.push(fit);
        }
        assert_eq!(fits[0], fits[1]);
    }

    /// Finding 9: the claim trace is an interval of observation. Off (the default), claims record
    /// nothing, however many a fixture makes, and the next read is empty; on, the rows are kept up
    /// to 1,024, and a trace that filled up raises when read, never drops rows silently, then reads
    /// empty again.
    #[pg_test]
    fn claim_trace_is_observation_only() {
        table("tr", SMALL);
        let rel = open_named("tr_idx");
        let many = |n: u32| {
            for _ in 0..n {
                alloc::claim(&rel, 1);
            }
        };
        many(1_100);
        assert_eq!(holds(), vec![], "off: nothing recorded");
        Spi::run("SET bitbm25.test_claim_trace = on").unwrap();
        many(3);
        let kept = holds();
        assert_eq!((kept.len(), kept.iter().map(|h| h.kind.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>()), (3, vec!["claim"]));
        assert!(kept.windows(2).all(|w| w[1].claim == w[0].claim + 1 && w[0].hold == 1), "{kept:?}");
        many(1_100);
        let over = crate::diag::catching(holds);
        assert!(over.as_ref().is_err_and(|e| e.contains("filled up")), "{over:?}");
        many(2);
        Spi::run("RESET bitbm25.test_claim_trace").unwrap();
        assert_eq!(holds().len(), 2, "after the error the trace reads again");
    }

    // ---- what a cancelled attempt gives back ----

    /// R7, I2, finding 9: a private claim of this transaction first, then a flushing statement
    /// cancelled in its copy (`test_cancel_after_bytes`): the merge's claim moved to
    /// `RELEASED_OWNER`'s record (exactly `claimed_pages`), the private claim untouched (its owner's
    /// record holds exactly its two pages), nothing deferred; and after a recycling swap the
    /// released pages are free, the private ones not. The statement's own flush swaps ran before
    /// the merge, so the released pages wait for the next swap, here the recycle.
    #[pg_test]
    fn released_pages_exact() {
        // a 1 MiB flush (a 4 MiB cap) and a statement of 2.6 MB of text: two flushes, a merged output
        // over 1 MiB, so its copy writes a second chunk, where the cancel after 64 KiB is seen
        table("rp", "max_mutable_segment_size = 1048576, merge_on_insert = true");
        for s in 0..3 {
            insert("rp", s * 100, 100, 64);
            flush_all("rp_idx");
        }
        let owned = |index: &str, owner: i64| all_in_flight(index).into_iter().find(|(o, _)| *o == owner).map(|(_, p)| p).unwrap_or_default();
        let private = Spi::get_one::<String>("SELECT bitbm25.test_claim_private('rp_idx'::regclass, 2)").unwrap().unwrap();
        assert_eq!(pages_of(&private).len(), 2);
        let me = all_in_flight("rp_idx").into_iter().find(|(_, p)| pages_of(&private).iter().all(|x| pages_of(p).contains(x))).map(|(o, _)| o).expect("the private claim is in flight");
        let (before, f) = (crate::insert_merge::counters(), flushes());
        Spi::run("SET bitbm25.test_cancel_after_bytes = 65536").unwrap();
        insert("rp", 1_000, 13_000, 200);
        Spi::run("RESET bitbm25.test_cancel_after_bytes").unwrap();
        assert!(flushes() >= f + 2, "the statement flushed twice");
        let r = crate::insert_merge::last();
        assert!(r.output_bytes > 1 << 20 && !r.claimed_pages.is_empty(), "an output over one copy chunk: {r:?}");
        assert_eq!(r.outcome, "interrupted", "the copy cancelled after 64 KiB: {r:?}");
        assert_eq!(owned("rp_idx", 1), r.claimed_pages, "RELEASED_OWNER holds exactly the merge's claim");
        let mine = pages_of(&owned("rp_idx", me));
        for p in pages_of(&private) {
            assert!(mine.contains(&p), "the private claim's page {p} is untouched in {mine:?}");
        }
        assert!(pages_of(&r.claimed_pages).iter().all(|p| !mine.contains(p)), "the released pages left the owner's record: {mine:?}");
        assert_eq!(crate::insert_merge::counters().release_deferred, before.release_deferred, "nothing deferred");
        // a publishing swap frees them
        Spi::run("SELECT bitbm25.test_recycle('rp_idx'::regclass)").unwrap();
        let free = pages_of(&Spi::get_one::<String>("SELECT bitbm25.test_free_pages('rp_idx'::regclass)").unwrap().unwrap());
        assert!(pages_of(&r.claimed_pages).iter().all(|p| free.contains(p)), "the released pages are free");
        assert!(pages_of(&private).iter().all(|p| !free.contains(p)), "the private claim's pages are not");
        assert_eq!(owned("rp_idx", 1), "", "nothing left under RELEASED_OWNER");
    }

    // ---- released pages and the swaps that free them ----

    /// A table of three flushed segments with a jsonb column, so that every arm of a swap has
    /// something to do on it, and this backend's descriptor warm (an attempt takes only cached ones).
    fn arms_fixture(t: &str) -> pgrx::PgRelation {
        Spi::run(&format!("CREATE TABLE {t} (id serial, body text, doc jsonb); CREATE INDEX {t}_idx ON {t} USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)")).unwrap();
        for s in 0..3 {
            insert(t, s * 50, 50, 256);
            flush_all(&format!("{t}_idx"));
        }
        let rel = open_named(&format!("{t}_idx"));
        let d = crate::descriptor::read_descriptor(&rel, &meta_of(&format!("{t}_idx")));
        crate::descriptor::engine_schema_of(&d);
        rel
    }

    /// `pages` pages claimed and given back (`alloc::release`): they sit under `RELEASED_OWNER`,
    /// in flight and so not free, until a swap that publishes. Their numbers.
    fn released(rel: &pgrx::PgRelation, index: &str, pages: u32) -> Vec<u32> {
        assert_eq!(in_flight(index, 1), "", "nothing released yet");
        let c = alloc::claim(rel, pages);
        assert_eq!(alloc::release(rel, &[c]), alloc::Released::Released);
        let held = pages_of(&in_flight(index, 1));
        assert_eq!(held.len() as u32, pages);
        let free = effective_free(index);
        assert!(held.iter().all(|p| !free.contains(p)), "released pages are not free yet: {held:?} in {free:?}");
        held
    }

    /// After a swap: `held` are free, nothing is left under `RELEASED_OWNER`, and no block is
    /// unaccounted.
    fn freed(what: &str, index: &str, held: &[u32]) {
        let free = effective_free(index);
        assert!(held.iter().all(|p| free.contains(p)), "{what}: the released pages {held:?} are free: {free:?}");
        assert_eq!(in_flight(index, 1), "", "{what}: nothing left under RELEASED_OWNER");
        let lost = Spi::get_one::<i64>(&format!("SELECT unaccounted FROM bitbm25.test_page_accounting('{index}'::regclass)")).unwrap().unwrap();
        assert_eq!(lost, 0, "{what}: no block unaccounted");
    }

    fn generation(index: &str) -> u64 {
        meta_of(index).generation
    }

    /// I2: pages a cancelled writer gave back are freed by whichever swap publishes next, whatever
    /// its arm: a flush, an exclusion swap, a schema swap, a recycle with nothing to recycle (one
    /// transaction has nothing past its horizon), a reclaim of an aborted writer's pages, and an
    /// inserter's merge. Each arm's own effect is as without released pages.
    #[pg_test]
    fn released_survive_every_arm() {
        // a flush
        let rel = arms_fixture("ra1");
        let held = released(&rel, "ra1_idx", 3);
        insert("ra1", 1_000, 50, 256);
        flush_all("ra1_idx");
        assert_eq!(manifest_of("ra1_idx").segments.len(), 4, "the flush's segment");
        freed("flush", "ra1_idx", &held);

        // an exclusion swap
        let rel = arms_fixture("ra2");
        let held = released(&rel, "ra2_idx", 3);
        crate::test_helpers::exclusion_swap("ra2_idx", "ra2");
        assert!(manifest_of("ra2_idx").segments[0].excluded > 0, "the exclusion");
        freed("exclusion", "ra2_idx", &held);

        // a schema swap
        let rel = arms_fixture("ra3");
        let held = released(&rel, "ra3_idx", 3);
        let paths = |rel: &pgrx::PgRelation| crate::descriptor::read_descriptor(rel, &meta_of("ra3_idx")).paths.len();
        let was = paths(&rel);
        Spi::run("SELECT bitbm25.test_widen_paths('ra3_idx'::regclass, 2)").unwrap();
        assert_eq!(paths(&rel), was + 2, "the schema's two paths");
        freed("schema", "ra3_idx", &held);

        // a recycle
        let rel = arms_fixture("ra4");
        let held = released(&rel, "ra4_idx", 3);
        let g = generation("ra4_idx");
        Spi::run("SELECT bitbm25.test_recycle('ra4_idx'::regclass)").unwrap();
        assert_eq!(generation("ra4_idx"), g + 1, "published");
        freed("recycle", "ra4_idx", &held);

        // a reclaim: an aborted subtransaction's claim is freed with them
        let rel = arms_fixture("ra5");
        let held = released(&rel, "ra5_idx", 3);
        let dead = std::cell::RefCell::new(Vec::new());
        let aborted = crate::diag::catching::<()>(|| {
            dead.borrow_mut().extend(alloc::claim(&rel, 2).pages.pages());
            crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "an aborted writer").raise()
        });
        assert!(aborted.is_err());
        let dead = dead.into_inner();
        assert_eq!(dead.len(), 2);
        assert!(all_in_flight("ra5_idx").iter().any(|(_, p)| pages_of(p) == dead), "the aborted writer's claim is in flight");
        Spi::run("SELECT bitbm25.test_reclaim_in_flight('ra5_idx'::regclass)").unwrap();
        freed("reclaim", "ra5_idx", &held);
        let free = effective_free("ra5_idx");
        assert!(dead.iter().all(|p| free.contains(p)), "the aborted writer's pages are free too: {dead:?}");

        // the inserter's merge
        let rel = arms_fixture("ra6");
        let held = released(&rel, "ra6_idx", 3);
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        assert_eq!(manifest_of("ra6_idx").segments.len(), 1, "the merged segment");
        freed("merge", "ra6_idx", &held);
    }

    /// I2: a swap that would otherwise return early (a recycle with nothing past its horizon, a
    /// reclaim with no dead writer) still publishes for released pages: the generation rises and
    /// they are free. Called again, with nothing left, each publishes nothing.
    #[pg_test]
    fn released_survive_early_return() {
        let rel = arms_fixture("rr");
        let index = "rr_idx";
        let g0 = generation(index);
        Spi::run("SELECT bitbm25.test_recycle('rr_idx'::regclass); SELECT bitbm25.test_reclaim_in_flight('rr_idx'::regclass)").unwrap();
        assert_eq!(generation(index), g0, "nothing released, nothing to recycle or reclaim: nothing published");
        for arm in ["test_recycle", "test_reclaim_in_flight"] {
            let held = released(&rel, index, 3);
            let g = generation(index);
            Spi::run(&format!("SELECT bitbm25.{arm}('rr_idx'::regclass)")).unwrap();
            assert_eq!(generation(index), g + 1, "{arm}: published for the released pages alone");
            freed(arm, index, &held);
            Spi::run(&format!("SELECT bitbm25.{arm}('rr_idx'::regclass)")).unwrap();
            assert_eq!(generation(index), g + 1, "{arm}: a second call publishes nothing");
        }
    }

    /// M4, M9: `test_write_claimed` writes arbitrary bytes through a claim, a chain writer and a
    /// read-back, at the lengths where a page ends: 1, a page less a byte, a page, a page and a byte,
    /// 3 MB and 64 pages and a byte. Each takes max(1, ceil(len / CAPACITY)) pages, in one hold up to
    /// 64 pages and two beyond, from an empty free list (all extended), and reads back. Given back,
    /// the pages are in flight under `RELEASED_OWNER`, neither free nor live, and free after a swap.
    #[pg_test]
    fn writer_boundaries() {
        let c = CAPACITY as u64;
        for (k, (len, pages)) in [(1, 1u32), (c - 1, 1), (c, 1), (c + 1, 2), (3 << 20, (3u64 << 20).div_ceil(c) as u32), (64 * c + 1, 65)].into_iter().enumerate() {
            let t = format!("wb{k}");
            table(&t, SMALL);
            let index = format!("{t}_idx");
            assert!(effective_free(&index).is_empty(), "{t}: an empty free list");
            let (holds, total, extended, ok) = Spi::connect(|cx| {
                let r = cx.select(&format!("SELECT holds, total, extended, readback_ok FROM bitbm25.test_write_claimed('{index}'::regclass, {len})"), None, &[]).unwrap().first();
                (r.get::<i32>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap(), r.get::<bool>(4).unwrap().unwrap())
            });
            let what = format!("{len} bytes");
            assert_eq!((total, extended), (i64::from(pages), i64::from(pages)), "{what}: pages, all extended");
            assert_eq!(holds, if pages <= 64 { 1 } else { 2 }, "{what}: holds");
            assert!(ok, "{what}: read back");
            let held = pages_of(&in_flight(&index, 1));
            assert_eq!(held.len() as u32, pages, "{what}: in flight under RELEASED_OWNER");
            assert!(held.iter().all(|p| !effective_free(&index).contains(p)), "{what}: not free");
            assert!(manifest_of(&index).segments.is_empty(), "{what}: not live");
            Spi::run(&format!("SELECT bitbm25.test_recycle('{index}'::regclass)")).unwrap();
            assert!(held.iter().all(|p| effective_free(&index).contains(p)), "{what}: free after a swap");
            assert_eq!(in_flight(&index, 1), "", "{what}");
        }
    }

    // ---- the mappings of a published merge ----

    /// M2, R19: after a published inserter merge, this backend holds no mapping of any input (they
    /// serve no manifest now), and a query then maps the output: unverified, the remapping control.
    #[pg_test]
    fn merged_inputs_slots_dropped() {
        let rel = crate::insert_merge_tests::tests::segments("md", 3);
        let ids: Vec<u64> = manifest_of("md_idx").segments.iter().map(|e| e.chain.chain_id).collect();
        let state = |id: u64| Spi::get_one::<String>(&format!("SELECT state FROM bitbm25.test_mapping_state('md_idx'::regclass, {id})")).unwrap().unwrap();
        crate::insert_merge::attempt(&rel);
        let r = crate::insert_merge::last();
        assert_eq!(r.outcome, "merged", "{r:?}");
        assert_eq!(r.inputs, ids.iter().map(u64::to_string).collect::<Vec<_>>().join(","), "all three merged");
        for id in &ids {
            assert_eq!(state(*id), "absent", "input {id}'s mapping dropped");
        }
        let output = manifest_of("md_idx").segments[0].chain.chain_id;
        assert_eq!(state(output), "absent", "the output was never mapped by the attempt");
        Spi::run("SELECT bitbm25.test_search('md_idx'::regclass, 'x', 1)").unwrap();
        assert_eq!(state(output), "unverified", "a query maps the output");
        for id in &ids {
            assert_eq!(state(*id), "absent", "and still no input");
        }
        assert_eq!(in_flight("md_idx", 1), "");
    }

    // ---- the metapage filler (t/051's no-room and deferred-release cases) ----

    /// `test_fill_in_flight(idx, 16)` leaves the metapage 16 to 23 bytes: no claim fits and `release`
    /// has no room, the filler is one-page runs in this transaction's record, and no block is left
    /// unaccounted (the blocks between the filler's are free, so VACUUM's `ReclaimInFlight` frees
    /// exactly the filler once the transaction ends). A second call finds no room to fill, and a
    /// request under 16 bytes is refused.
    #[pg_test]
    fn fill_in_flight_leaves_room() {
        table("fi", &format!("{SMALL}, merge_on_insert = true"));
        insert("fi", 0, 600, 200);
        let rel = open_named("fi_idx");
        let room = || CAPACITY - crate::page::meta::encoded_len(&meta_of("fi_idx"));
        let before = room();
        assert!(before > 4000, "a fixture with a nearly empty metapage: {before} bytes of room");
        let fill = |leave: i32| pages_of(&Spi::get_one::<String>(&format!("SELECT bitbm25.test_fill_in_flight('fi_idx'::regclass, {leave})")).unwrap().unwrap());
        let filler = fill(16);
        assert!((16..24).contains(&room()), "room left {}", room());
        assert_eq!(filler.len(), (before - 8 - room()) / 8, "one 8-byte run each, in a record of this transaction's");
        let mine: Vec<u32> = all_in_flight("fi_idx").iter().flat_map(|(_, p)| pages_of(p)).collect();
        assert!(filler.iter().all(|p| mine.contains(p)), "the filler is in flight");
        assert!(filler.windows(2).all(|w| w[1] > w[0] + 1), "every filler page is its own run");
        let r = alloc::try_claim(&rel, 1, &|| false, &|_| true, Points::Generic, &|_| {}, TakeId::No);
        assert!(matches!(&r, Err(u) if u.why == alloc::NoClaim::Full), "no claim fits: {r:?}");
        let one = Claim { owner: alloc::owner(), pages: Runs::from_pages([filler[0]]), unused: Runs::default() };
        assert_eq!(alloc::release(&rel, &[one]), alloc::Released::Deferred, "release has no room either");
        let acc = Spi::get_one::<i64>("SELECT unaccounted FROM bitbm25.test_page_accounting('fi_idx'::regclass)").unwrap().unwrap();
        assert_eq!(acc, 0, "no block is left unaccounted");
        assert!(fill(16).is_empty(), "no room left to fill");
        let err = crate::diag::catching(|| fill(15)).expect_err("under 16 bytes is refused");
        assert!(err.contains("16 or more"), "{err}");
    }
}
