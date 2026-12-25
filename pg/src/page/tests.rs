//! Tests of page chains and the metapage (Task 13).

#[pgrx::pg_schema]
mod tests {
    use std::io::Write;

    use pgrx::prelude::*;
    use pgrx::PgRelation;

    use crate::page::chain::{read_chain, ChainWriter, ReadError, WriteMode};
    use crate::page::meta::{read_meta, update_meta};
    use crate::page::stamp::{read_stamp, write_stamp_for_test, Kind};

    fn index() -> PgRelation {
        Spi::run("CREATE TABLE t (body text); CREATE INDEX t_idx ON t USING bitbm25 (body);").unwrap();
        unsafe { PgRelation::open_with_name("t_idx").unwrap() }
    }

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(2654435761) >> 7) as u8).collect()
    }

    /// A claim is its transaction's, in parallel mode too once that has an id, as a parallel build's has
    /// when it publishes. One that has none yet can't be given one there, and claims as a VACUUM.
    #[pg_test]
    fn claims_in_parallel_mode_are_the_transactions() {
        use crate::page::alloc::{owner, VACUUM_OWNER};
        let parallel = || {
            // SAFETY: entered and left again, with no parallel context; `owner` raises nothing in it.
            unsafe {
                pg_sys::EnterParallelMode();
                let owner = owner();
                pg_sys::ExitParallelMode();
                owner
            }
        };
        assert_eq!(parallel(), VACUUM_OWNER);
        let own = owner();
        assert_ne!(own, VACUUM_OWNER);
        assert_eq!(parallel(), own);
    }

    #[pg_test]
    fn chain_round_trip() {
        let idx = index();
        for n in [0usize, 1, 8191, 8192, 1_000_000] {
            let data = bytes(n);
            let mut w = ChainWriter::new(&idx, Kind::Segment, 100 + n as u64, WriteMode::Shared);
            w.write_all(&data).unwrap();
            let (r, crc, _claims) = w.finish().unwrap();
            assert_eq!((r.bytes, crc), (n as u64, crc32fast::hash(&data)));
            let back = read_chain(&idx, &r, Kind::Segment, read_meta(&idx).blocks).unwrap();
            assert_eq!(back.as_ref(), &data[..], "{n} bytes");
            assert_eq!(back.as_ref().as_ptr() as usize % 8, 0, "8-aligned");
        }
    }

    #[pg_test]
    fn engine_bytes_through_chain() {
        let idx = index();
        let mut o = bitbm25::BuildOptions::default();
        o.analyzer = bitbm25::Analyzer::whitespace();
        let mut b = bitbm25::Builder::new(o).unwrap();
        for i in 0..5000u64 {
            b.add(i << 16 | 1, &format!("t{} t{} t{}", i % 7, i % 13, i % 101)).unwrap();
        }
        let mut w = ChainWriter::new(&idx, Kind::Segment, 7, WriteMode::Shared);
        let info = b.write_to(&mut w).unwrap();
        let (r, _, _) = w.finish().unwrap();
        let seg = bitbm25::Segment::from_bytes(std::sync::Arc::new(read_chain(&idx, &r, Kind::Segment, read_meta(&idx).blocks).unwrap())).unwrap();
        seg.verify().unwrap();
        assert_eq!(seg.info(), info);
    }

    #[pg_test]
    fn stamp_mismatch_detected() {
        let idx = index();
        let mut w = ChainWriter::new(&idx, Kind::Segment, 9, WriteMode::Shared);
        w.write_all(&bytes(30_000)).unwrap();
        let (r, _, claims) = w.finish().unwrap();
        let second = claims.iter().flat_map(|c| c.pages.pages()).nth(1).unwrap();
        let mut s = read_stamp(&idx, second).expect("a stamped page");
        s.chain_id = 12345;
        write_stamp_for_test(&idx, second, s);
        match read_chain(&idx, &r, Kind::Segment, read_meta(&idx).blocks) {
            Err(ReadError::Link { block, .. }) => assert_eq!(block, second),
            other => panic!("expected a stamp mismatch, got {:?}", other.map(|b| b.as_ref().len())),
        }
    }

    #[pg_test]
    fn pd_lower_covers_data() {
        let idx = index();
        let mut w = ChainWriter::new(&idx, Kind::Exclusion, 11, WriteMode::Shared);
        w.write_all(&bytes(20_000)).unwrap();
        let (_, _, claims) = w.finish().unwrap();
        let used: Vec<u32> = claims.iter().flat_map(|c| c.pages.pages()).take(3).collect();
        let sizes: Vec<usize> = used.iter().map(|&b| crate::page::chain::page_data_len(&idx, b)).collect();
        assert_eq!(sizes.iter().sum::<usize>(), 20_000, "pd_lower bounds exactly the data written");
        assert_eq!(read_stamp(&idx, 0).expect("a stamped page").kind, Kind::Meta as u8);
        assert!(crate::page::chain::page_data_len(&idx, 0) > 0, "the metapage's content is below pd_lower");
    }

    #[pg_test]
    fn meta_updates() {
        let idx = index();
        let before = read_meta(&idx);
        update_meta(&idx, |m| m.generation += 1);
        let after = read_meta(&idx);
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!(after.incarnation, before.incarnation);
    }

    // ---- Task 14: manifest, claims, free list ----

    use crate::cache::Publishable;
    use crate::page::alloc::{claim, Claim, Runs};
    use crate::page::manifest::{read_manifest, structure_lock, swap, Delta, Flushed, SegmentEntry};
    use crate::page::meta::PendingPos;

    /// A segment entry for a chain of `bytes` bytes written now, and the writer's claims.
    fn written(idx: &PgRelation, bytes_len: usize, rows: u64) -> (Publishable, Vec<Claim>) {
        let id = crate::page::meta::new_chain_id(idx);
        let mut w = ChainWriter::new(idx, Kind::Segment, id, WriteMode::Shared);
        w.write_all(&bytes(bytes_len)).unwrap();
        let (chain, crc, claims) = w.finish().unwrap();
        (Publishable::unchecked(SegmentEntry { chain, rows, format_version: 6, exclusion: None, excluded: 0, exclusion_crc: 0, header_crc: crc, pages: crate::page::alloc::written(&claims) }), claims)
    }

    #[pg_test]
    fn claims_never_collide() {
        let idx = index();
        let (a, b) = (claim(&idx, 10), claim(&idx, 10));
        let mut all: Vec<u32> = a.pages.pages().chain(b.pages.pages()).collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 20);
        assert!(!all.contains(&0), "the metapage is never claimed");
    }

    #[pg_test]
    fn swap_keeps_concurrent_additions() {
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 10_000, 5);
        swap(&idx, Delta::AddSegments { segs: vec![a.clone()], flushed: None, claims: ca });
        // a merge of A is prepared (its output written) while B is added
        let (merged, cm) = written(&idx, 9_000, 4);
        let (b, cb) = written(&idx, 3_000, 2);
        swap(&idx, Delta::AddSegments { segs: vec![b.clone()], flushed: None, claims: cb });
        swap(&idx, Delta::ReplaceSegments { inputs: vec![crate::page::manifest::MergeInput::of(&a)], output: Some(merged.clone()), claims: cm });
        let ids: Vec<u64> = read_manifest(&idx, &read_meta(&idx)).segments.iter().map(|s| s.chain.chain_id).collect();
        assert_eq!(ids, vec![merged.chain.chain_id, b.chain.chain_id], "the merge replaced A where it stood, and B stayed");
        let m = read_manifest(&idx, &read_meta(&idx));
        assert!(m.retired.iter().any(|r| r.pages.contains(a.chain.first)), "A's pages are retired");
        assert!(read_meta(&idx).in_flight.is_empty(), "every claim was published");
    }

    /// The manifest's segments as (chain id, exclusion chain id), and whether every claim was
    /// published (no in-flight record left).
    fn state(idx: &PgRelation) -> (Vec<(u64, Option<u64>)>, bool) {
        let meta = read_meta(idx);
        let m = read_manifest(idx, &meta);
        (m.segments.iter().map(|s| (s.chain.chain_id, s.exclusion.map(|c| c.chain_id))).collect(), meta.in_flight.is_empty())
    }

    /// An exclusion chain for `seg`, written, and its update replacing `replaces`.
    fn exclusion(idx: &PgRelation, seg: u64, replaces: Option<u64>) -> (crate::page::manifest::ExclusionUpdate, Claim) {
        let (chain, crc, claim) = crate::page::chain::write_exact(idx, Kind::Exclusion, &bytes(100), || ());
        (crate::page::manifest::ExclusionUpdate { segment: seg, replaces, chain, excluded: 1, crc }, claim)
    }

    /// R8: a merge's swap names each input's exclusion as its merger read it; a changed one
    /// refuses the whole swap, which publishes its claims unused (their pages free) and changes
    /// nothing else.
    #[pg_test]
    fn replace_segments_refuses_changed_exclusion() {
        use crate::page::manifest::MergeInput;
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 5_000, 3);
        let (b, cb) = written(&idx, 5_000, 3);
        swap(&idx, Delta::AddSegments { segs: vec![a.clone(), b.clone()], flushed: None, claims: [ca, cb].concat() });
        let read = vec![MergeInput::of(&a), MergeInput::of(&b)];
        // a bulk delete excludes a row of A after the merge read it
        let (u, cu) = exclusion(&idx, a.chain.chain_id, None);
        assert!(!swap(&idx, Delta::ReplaceExclusions { exclusions: vec![u], claims: vec![cu] }).refused);
        let before = state(&idx);
        let (merged, cm) = written(&idx, 9_000, 6);
        let out = merged.pages.clone();
        let s = swap(&idx, Delta::ReplaceSegments { inputs: read, output: Some(merged), claims: cm });
        assert!(s.refused, "A's exclusion changed since the merge read it");
        assert_eq!(state(&idx), (before.0, true), "nothing replaced; every claim published");
        let free = read_manifest(&idx, &read_meta(&idx)).free;
        assert!(out.pages().all(|p| free.contains(p)), "the output's pages are free again");
    }

    /// R8: a merge whose input left the manifest is refused.
    #[pg_test]
    fn replace_segments_refuses_missing_input() {
        use crate::page::manifest::MergeInput;
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 5_000, 3);
        let (b, cb) = written(&idx, 5_000, 3);
        swap(&idx, Delta::AddSegments { segs: vec![a.clone(), b.clone()], flushed: None, claims: [ca, cb].concat() });
        let (c, cc) = written(&idx, 4_000, 3);
        assert!(!swap(&idx, Delta::ReplaceSegments { inputs: vec![MergeInput::of(&b)], output: Some(c.clone()), claims: cc }).refused);
        let before = state(&idx);
        let (merged, cm) = written(&idx, 9_000, 6);
        let s = swap(&idx, Delta::ReplaceSegments { inputs: vec![MergeInput::of(&a), MergeInput::of(&b)], output: Some(merged), claims: cm });
        assert!(s.refused, "B was replaced since");
        assert_eq!(state(&idx), (before.0, true));
    }

    /// R8: exclusions for a segment that left the manifest are refused, all of them.
    #[pg_test]
    fn replace_exclusions_refuses_missing_segment() {
        use crate::page::manifest::MergeInput;
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 5_000, 3);
        let (b, cb) = written(&idx, 5_000, 3);
        swap(&idx, Delta::AddSegments { segs: vec![a.clone(), b.clone()], flushed: None, claims: [ca, cb].concat() });
        let (ua, cua) = exclusion(&idx, a.chain.chain_id, None);
        let (ub, cub) = exclusion(&idx, b.chain.chain_id, None);
        let (c, cc) = written(&idx, 4_000, 3);
        assert!(!swap(&idx, Delta::ReplaceSegments { inputs: vec![MergeInput::of(&b)], output: Some(c), claims: cc }).refused);
        let before = state(&idx);
        let s = swap(&idx, Delta::ReplaceExclusions { exclusions: vec![ua, ub], claims: vec![cua, cub] });
        assert!(s.refused, "B left the manifest");
        assert_eq!(state(&idx), (before.0, true), "A's exclusion isn't published either");
    }

    /// R8: an exclusion update names the exclusion it replaces; another one there refuses it.
    #[pg_test]
    fn replace_exclusions_refuses_changed_exclusion() {
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 5_000, 3);
        swap(&idx, Delta::AddSegments { segs: vec![a.clone()], flushed: None, claims: ca });
        let (first, c1) = exclusion(&idx, a.chain.chain_id, None);
        let first_id = first.chain.chain_id;
        assert!(!swap(&idx, Delta::ReplaceExclusions { exclusions: vec![first], claims: vec![c1] }).refused);
        // a second delete that read A with no exclusion
        let (stale, c2) = exclusion(&idx, a.chain.chain_id, None);
        let s = swap(&idx, Delta::ReplaceExclusions { exclusions: vec![stale], claims: vec![c2] });
        assert!(s.refused);
        assert_eq!(state(&idx), (vec![(a.chain.chain_id, Some(first_id))], true));
        // one that read the first exclusion replaces it
        let (next, c3) = exclusion(&idx, a.chain.chain_id, Some(first_id));
        assert!(!swap(&idx, Delta::ReplaceExclusions { exclusions: vec![next], claims: vec![c3] }).refused);
    }

    /// Blocks the file was extended by, when an error came before they were recorded, are the
    /// next ones handed out: none is lost.
    #[pg_test]
    fn blocks_extended_before_an_error_are_reused() {
        use crate::page::alloc::{claim, Claim, Runs};
        let idx = index();
        // a metapage with no room for one more claim
        crate::page::meta::update_meta(&idx, |m| {
            let mut owner = 1_000u32;
            while crate::page::meta::bytes_of(m).len() + 16 <= crate::page::CAPACITY {
                m.in_flight.push(Claim { owner: pg_sys::TransactionId::from(owner), pages: Runs::from_pages([owner]), unused: Runs::default() });
                owner += 2;
            }
        });
        let size = || unsafe { pg_sys::RelationGetNumberOfBlocksInFork(idx.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) };
        let before = size();
        let failed = pgrx::PgTryBuilder::new(|| {
            claim(&idx, 5);
            false
        })
        .catch_others(|_| true)
        .execute();
        assert!(failed && size() == before, "a claim the metapage has no room for is refused before the file grows");
        crate::page::meta::update_meta(&idx, |m| m.in_flight.clear());
        // five blocks a crash left past the recorded size
        for _ in 0..5 {
            // SAFETY: P_NEW extends the relation by a zeroed block.
            unsafe {
                let buf = pg_sys::ReadBufferExtended(idx.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM, pg_sys::InvalidBlockNumber, pg_sys::ReadBufferMode::RBM_NORMAL, std::ptr::null_mut());
                pg_sys::ReleaseBuffer(buf);
            }
        }
        let c = claim(&idx, 7);
        assert_eq!(c.pages.pages().collect::<Vec<_>>(), (before..before + 7).collect::<Vec<_>>(), "the five blocks left behind come first");
        assert_eq!(size(), before + 7);
    }

    #[pg_test]
    fn swap_never_moves_tail() {
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let tail = PendingPos { block: 77, ordinal: 9, offset: 5 };
        crate::page::meta::update_meta(&idx, |m| (m.pending.tail, m.pending.rows, m.pending.bytes) = (tail, 10, 100));
        let (a, ca) = written(&idx, 100, 1);
        let head = PendingPos { block: 70, ordinal: 2, offset: 1 };
        let flushed = Flushed { head, rows: 3, bytes: 30, pages: vec![], overflow: vec![] };
        swap(&idx, Delta::AddSegments { segs: vec![a], flushed: Some(flushed), claims: ca });
        let m = read_meta(&idx);
        assert_eq!((m.pending.head, m.pending.tail, m.pending.rows, m.pending.bytes), (head, tail, 7, 70));
    }

    #[pg_test]
    fn unused_claimed_pages_become_free() {
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 100, 1); // one page used of 64 claimed
        let claimed: usize = ca.iter().map(|c| c.pages.len()).sum();
        swap(&idx, Delta::AddSegments { segs: vec![a], flushed: None, claims: ca });
        let m = read_manifest(&idx, &read_meta(&idx));
        assert_eq!(m.free.len(), claimed - 1, "all but the segment's page are free (the manifest claims its own)");
        let again = claim(&idx, 5);
        assert!(again.pages.pages().all(|p| m.free.contains(p)), "claims take free pages first");
    }

    #[pg_test]
    fn reclaim_in_flight() {
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let mut lost = claim(&idx, 3);
        lost.owner = pg_sys::TransactionId::from(3); // a transaction that is long over
        crate::page::meta::update_meta(&idx, |m| {
            m.in_flight.clear();
            m.in_flight.push(lost.clone());
        });
        swap(&idx, Delta::ReclaimInFlight);
        let m = read_manifest(&idx, &read_meta(&idx));
        assert!(lost.pages.pages().all(|p| m.free.contains(p)));
        assert!(read_meta(&idx).in_flight.is_empty());
    }

    /// How many runs of blocks the metapage's in-flight list holds.
    fn in_flight_runs(idx: &PgRelation) -> usize {
        read_meta(idx).in_flight.iter().map(|c| c.pages.runs().len()).sum()
    }

    /// A claim of these pages by a writer that is long gone.
    fn dead_claim(owner: u32, pages: Vec<u32>) -> Claim {
        Claim { owner: pg_sys::TransactionId::from(owner), pages: Runs::from_pages(pages), unused: Runs::default() }
    }

    /// A merge writes for a long time while inserts extend the file for the pending list, so
    /// each of its claims is a run of its own in the metapage, which holds about a thousand. A
    /// chain claims in steps that grow with it, and stays within a few dozen runs at any length.
    #[pg_test]
    fn a_long_chain_claims_in_growing_steps() {
        let idx = index();
        let mut w = ChainWriter::new(&idx, Kind::Segment, crate::page::meta::new_chain_id(&idx), WriteMode::Shared);
        let page = bytes(crate::page::CAPACITY);
        for _ in 0..4096 {
            w.write_all(&page).unwrap();
            // (a pending page's block, as an insert takes one)
            update_meta(&idx, |m| {
                crate::page::alloc::extend(&idx, m, 1, 1);
            });
        }
        let runs = in_flight_runs(&idx);
        assert!(runs <= 24, "a chain of 4,096 pages is recorded as {runs} runs");
        let (chain, _, claims) = w.finish().unwrap();
        assert_eq!(chain.pages, 4096);
        assert!(claims.iter().map(|c| c.pages.len()).sum::<usize>() < 4096 * 5 / 4 + 64, "and claims at most a quarter more than it writes");
    }

    /// After a failover (or a crash, or a restore) the file can be shorter than the blocks the
    /// metapage has handed out: extending it isn't in the WAL. New blocks come after every block
    /// handed out, not from the shorter file's end, where they would have two owners.
    #[pg_test]
    fn blocks_past_the_end_of_the_file_are_not_handed_out_twice() {
        let idx = index();
        let size = || unsafe { pg_sys::RelationGetNumberOfBlocksInFork(idx.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) };
        let end = size();
        // ten blocks a writer that is gone had claimed, which the file doesn't have
        update_meta(&idx, |m| {
            m.in_flight.push(dead_claim(3, (end..end + 10).collect()));
            m.blocks = end + 10;
        });
        let c = crate::page::alloc::claim(&idx, 4);
        let got: Vec<u32> = c.pages.pages().collect();
        assert_eq!(got, (end + 10..end + 14).collect::<Vec<_>>(), "new blocks come after every block handed out");
        assert_eq!(size(), end + 14);
    }

    /// With the metapage too full for a writer's claim, the swap that frees dead writers' claims
    /// still goes through: it is the way out.
    #[pg_test]
    fn a_full_metapage_can_still_be_reclaimed() {
        let idx = index();
        let lock = structure_lock(&idx, true).unwrap();
        let refused = |n: u32| {
            pgrx::PgTryBuilder::new(|| {
                claim(&idx, n);
                false
            })
            .catch_others(|_| true)
            .execute()
        };
        // dead writers' claims, each page a run, until a live writer's claim is refused (pages
        // the file has: a run past the metapage's `blocks` is corrupt)
        let base = update_meta(&idx, |m| crate::page::alloc::extend(&idx, m, 4000, 4000).0)[0];
        let mut at = base;
        while !refused(1) {
            update_meta(&idx, |m| {
                m.in_flight.retain(|c| c.owner != pg_sys::TransactionId::from(3u32));
                m.in_flight.push(dead_claim(3, (base..at + 20).step_by(2).collect()));
            });
            at += 20;
            assert!(at + 20 <= base + 4000, "the metapage never filled");
        }
        swap(&idx, Delta::ReclaimInFlight);
        assert!(read_meta(&idx).in_flight.iter().all(|c| c.owner != pg_sys::TransactionId::from(3u32)), "the dead claim is gone");
        assert!(!refused(8), "and writers can claim again");
        drop(lock);
    }

    /// A large build claims thousands of pages in one transaction: its claims are one in-flight
    /// record (one run, the file being extended in order), not one record per claim.
    #[pg_test]
    fn many_claims_fit_the_metapage() {
        let idx = index();
        let _lock = structure_lock(&idx, true).unwrap();
        let claims: Vec<crate::page::alloc::Claim> = (0..1000).map(|_| claim(&idx, 1)).collect();
        assert_eq!(read_meta(&idx).in_flight.len(), 1, "one transaction's claims are one record");
        let (a, mut ca) = written(&idx, 100, 1);
        ca.extend(claims.into_iter().map(|c| crate::page::alloc::Claim { unused: c.pages.clone(), ..c }));
        swap(&idx, Delta::AddSegments { segs: vec![a], flushed: None, claims: ca });
        assert!(read_meta(&idx).in_flight.is_empty(), "publishing removes the published pages");
    }

    // ---- the swap trace (measure builds; write-path R18, I7, RC-I19) ----

    /// The pages `text` names (`first-last` runs, comma-separated).
    fn pages_in(text: &str) -> Vec<u32> {
        text.split(',').filter(|r| !r.is_empty()).flat_map(|r| {
            let (a, b) = r.split_once('-').expect("a run");
            a.parse::<u32>().unwrap()..=b.parse::<u32>().unwrap()
        }).collect()
    }

    /// `bitbm25.trace_swaps`: one `swap` line per publishing swap of every kind, with the segments
    /// it added and removed as the manifest it wrote has them (a refused swap shows none, and
    /// `refused=1`), each preceded by its `manifest claim` line naming the generation it writes,
    /// the pages of the manifest chain and the record that claimed them. A recycle that finds
    /// nothing to free publishes nothing and logs nothing.
    #[pg_test]
    fn trace_names_every_kind() {
        use crate::page::manifest::{chain_pages, MergeInput};
        use crate::test_helpers::{field, log_lines, lsn};
        let idx = index();
        let oid = idx.oid().to_u32().to_string();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let _lock = structure_lock(&idx, true).unwrap();
        let (a, ca) = written(&idx, 5_000, 3);
        let (b, cb) = written(&idx, 5_000, 3);
        let (c, cc) = written(&idx, 4_000, 3);
        let (merged, cm) = written(&idx, 9_000, 6);
        let (x, cx) = exclusion(&idx, a.chain.chain_id, None);
        let (stale, cs) = exclusion(&idx, a.chain.chain_id, None);
        let (late, cl) = written(&idx, 3_000, 2);
        let read = |idx: &PgRelation| -> Vec<MergeInput> { read_manifest(idx, &read_meta(idx)).segments.iter().map(MergeInput::of).collect() };
        let first = read_meta(&idx).generation;
        // what each swap should log: (kind, segments before, added, removed, refused)
        let mut want: Vec<(&'static str, usize, usize, usize, u8)> = Vec::new();
        let mut step = |want_line: (&'static str, usize, usize, usize, u8), f: &dyn Fn()| {
            f();
            want.push(want_line);
        };
        let lines = log_lines("bitbm25 ", || {
            step(("add", 0, 2, 0, 0), &|| {
                swap(&idx, Delta::AddSegments { segs: vec![a.clone(), b.clone()], flushed: None, claims: [ca.clone(), cb.clone()].concat() });
            });
            step(("exclusions", 2, 0, 0, 0), &|| {
                assert!(!swap(&idx, Delta::ReplaceExclusions { exclusions: vec![x.clone()], claims: vec![cx.clone()] }).refused);
            });
            step(("exclusions", 2, 0, 0, 1), &|| {
                assert!(swap(&idx, Delta::ReplaceExclusions { exclusions: vec![stale.clone()], claims: vec![cs.clone()] }).refused);
            });
            // a merge that read A before its exclusion: refused, nothing added or removed
            step(("merge", 2, 0, 0, 1), &|| {
                let inputs = vec![MergeInput::of(&a), MergeInput::of(&b)];
                assert!(swap(&idx, Delta::ReplaceSegments { inputs, output: Some(merged.clone()), claims: cm.clone() }).refused);
            });
            step(("add", 2, 1, 0, 0), &|| {
                swap(&idx, Delta::AddSegments { segs: vec![c.clone()], flushed: None, claims: cc.clone() });
            });
            // the merge of the first two, with a row of A excluded as it read them
            step(("merge", 3, 1, 2, 0), &|| {
                let inputs: Vec<MergeInput> = read(&idx).into_iter().take(2).collect();
                assert!(!swap(&idx, Delta::ReplaceSegments { inputs, output: Some(late.clone()), claims: cl.clone() }).refused);
            });
            // a merge whose inputs held no row any more: no output
            step(("merge", 2, 0, 1, 0), &|| {
                let inputs: Vec<MergeInput> = read(&idx).into_iter().skip(1).collect();
                assert!(!swap(&idx, Delta::ReplaceSegments { inputs, output: None, claims: Vec::new() }).refused);
            });
            step(("reclaim", 1, 0, 0, 0), &|| {
                let mut lost = claim(&idx, 3);
                lost.owner = pg_sys::TransactionId::from(3);
                update_meta(&idx, |m| {
                    m.in_flight.clear();
                    m.in_flight.push(lost.clone());
                });
                swap(&idx, Delta::ReclaimInFlight);
            });
            // nothing retired is past its horizon yet, and nothing was released: no swap
            swap(&idx, Delta::Recycle);
            swap(&idx, Delta::ReclaimInFlight);
            step(("recycle", 1, 0, 0, 0), &|| {
                let given = claim(&idx, 2);
                assert_eq!(crate::page::alloc::release(&idx, &[given]), crate::page::alloc::Released::Released);
                swap(&idx, Delta::Recycle);
            });
            step(("schema", 1, 0, 0, 0), &|| {
                let d = crate::descriptor::read_descriptor(&idx, &read_meta(&idx));
                crate::descriptor::publish(&idx, &_lock, &d);
            });
        });
        let swaps: Vec<&String> = lines.iter().filter(|l| l.starts_with("bitbm25 swap:")).collect();
        let claims: Vec<&String> = lines.iter().filter(|l| l.starts_with("bitbm25 manifest claim:")).collect();
        assert_eq!((swaps.len(), claims.len()), (want.len(), want.len()), "one swap line and one manifest claim line per publishing swap: {lines:#?}");
        let meta = read_meta(&idx);
        let mut last = 0;
        for (i, ((l, claim_line), (kind, before, added, removed, refused))) in swaps.iter().zip(&claims).zip(&want).enumerate() {
            let got = (field(l, "kind"), field(l, "before"), field(l, "added"), field(l, "removed"), field(l, "refused"));
            assert_eq!(got, (*kind, before.to_string().as_str(), added.to_string().as_str(), removed.to_string().as_str(), refused.to_string().as_str()), "swap {i}: {l}");
            assert_eq!((field(l, "index"), field(l, "who"), field(l, "op"), field(l, "incarnation")), (oid.as_str(), "other", "0", meta.incarnation.to_string().as_str()), "{l}");
            let generation = first + 1 + i as u64;
            assert_eq!(field(l, "generation"), generation.to_string(), "every publishing swap, a refused one too, advances the generation once: {l}");
            // the claim line comes first, names the generation being written and the record that
            // claimed the manifest's pages, which stays inside the swap's record
            assert_eq!((field(claim_line, "index"), field(claim_line, "generation"), field(claim_line, "incarnation")), (oid.as_str(), generation.to_string().as_str(), meta.incarnation.to_string().as_str()), "{claim_line}");
            assert_eq!(field(claim_line, "lsn"), field(l, "manifest_claim_lsn"), "{claim_line} / {l}");
            assert!(lsn(field(l, "manifest_claim_lsn")) > last && lsn(field(l, "lsn")) > lsn(field(l, "manifest_claim_lsn")), "{claim_line} / {l}");
            last = lsn(field(l, "lsn"));
            assert_eq!((field(claim_line, "holds"), field(claim_line, "free_scans"), field(claim_line, "pre_extended")), ("1", "1", "0"), "{claim_line}");
            assert!(lines.iter().position(|x| x == *claim_line) < lines.iter().position(|x| x == *l), "the claim is logged before the swap: {lines:#?}");
        }
        // the last claim line names the pages the published manifest chain is written on
        let pages = chain_pages(&idx, &meta.manifest, Kind::Manifest, meta.blocks);
        assert_eq!(pages_in(field(claims[claims.len() - 1], "pages")), pages, "{}", claims[claims.len() - 1]);
        // off: nothing
        Spi::run("SET bitbm25.trace_swaps = off").unwrap();
        assert!(log_lines("bitbm25 ", || {
            swap(&idx, Delta::ReclaimInFlight);
            let given = claim(&idx, 1);
            crate::page::alloc::release(&idx, &[given]);
            swap(&idx, Delta::Recycle);
        })
        .is_empty());
    }

    /// A swap's retired chains have their horizon in the metapage, the id read as it published them,
    /// and the next swap writes it beside them. Once a build without that field has written the
    /// metapage, no horizon counts: the next swap gives every chain the id read then, and VACUUM's
    /// recycling publishes them though it frees nothing, once.
    #[pg_test]
    fn retired_chains_take_their_publications_id() {
        use crate::page::manifest::AT_PUBLICATION;
        let idx = index();
        let _lock = structure_lock(&idx, true);
        // SAFETY: a plain read of the transaction counter.
        let next = || unsafe { pg_sys::ReadNextFullTransactionId() }.value;
        // the ids a swap can have read: the tests beside this one move the server's counter too
        let during = |f: &dyn Fn()| {
            let from = next();
            f();
            from..=next()
        };
        let state = || {
            let meta = read_meta(&idx);
            let horizons: Vec<u64> = read_manifest(&idx, &meta).retired.iter().map(|r| r.horizon).collect();
            (meta.generation, meta.retired_at, horizons)
        };
        // a subtransaction with an id of its own: the counter moves on
        Spi::run("CREATE TEMP TABLE ids (i int)").unwrap();
        let advance = || Spi::run("DO $$ BEGIN INSERT INTO ids VALUES (1); EXCEPTION WHEN division_by_zero THEN NULL; END $$").unwrap();
        let add = |bytes: usize| {
            let (a, c) = written(&idx, bytes, 1);
            swap(&idx, Delta::AddSegments { segs: vec![a], flushed: None, claims: c });
        };
        let retired = state().2.len(); // by CREATE INDEX, whose last swap published the descriptor
        advance();
        let ids = during(&|| add(100)); // each swap retires the manifest before its own
        let first = state().1.unwrap();
        assert!(ids.contains(&first), "{first} of {ids:?}");
        assert_eq!(state().2[retired..], [AT_PUBLICATION]);
        advance();
        let ids = during(&|| add(200));
        assert!(*ids.start() > first, "the counter moved on");
        let before = state();
        assert!(ids.contains(&before.1.unwrap()), "{:?} of {ids:?}", before.1);
        assert_eq!(before.2[retired..], [first, AT_PUBLICATION], "the first swap's id is beside its chain now");
        swap(&idx, Delta::Recycle);
        assert_eq!(state(), before, "nothing to free, nothing published");
        update_meta(&idx, |m| m.retired_at = None);
        advance();
        let ids = during(&|| {
            swap(&idx, Delta::Recycle);
        });
        let after = state();
        assert_eq!((after.0, after.2.last()), (before.0 + 1, Some(&AT_PUBLICATION)), "after an older build's write VACUUM's recycling publishes");
        assert!(ids.contains(&after.1.unwrap()), "{:?} of {ids:?}", after.1);
        let given = after.2[0];
        assert!(ids.contains(&given), "{given} of {ids:?}");
        assert_eq!(after.2[..after.2.len() - 1], vec![given; before.2.len()], "and every chain has the id read then");
        swap(&idx, Delta::Recycle);
        assert_eq!(state().0, before.0 + 1, "once");
    }

    /// A claim over 64 pages logs one `claim` line per hold, after its record and before the
    /// extension that may follow: the pages the hold recorded and the record's end (what t/010
    /// judges each hold's durability by). The last hold's end is the claim's own (`Claimed.lsn`).
    /// A claim of at most 64 pages is one hold and logs none.
    #[pg_test]
    fn trace_claim_holds() {
        use crate::test_helpers::{field, log_lines, lsn};
        let idx = index();
        let oid = idx.oid().to_u32().to_string();
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        assert!(log_lines("bitbm25 claim:", || drop(claim(&idx, 64))).is_empty(), "one hold of at most 64 pages");
        let mut done = None;
        let lines = log_lines("bitbm25 claim:", || done = Some(crate::page::alloc::claim_full(&idx, 200)));
        let done = done.unwrap();
        assert_eq!(lines.len() as u32, done.stats.holds, "one line per hold: {lines:#?}");
        assert!(done.stats.holds >= 2, "an empty file: a first hold that records none, then those that record what was extended: {:?}", done.stats);
        let mut pages = Vec::new();
        let mut last = 0;
        for (k, l) in lines.iter().enumerate() {
            assert_eq!((field(l, "index"), field(l, "hold")), (oid.as_str(), (k + 1).to_string().as_str()), "{l}");
            assert!(lsn(field(l, "lsn")) > last, "each hold's record ends after the one before: {lines:#?}");
            last = lsn(field(l, "lsn"));
            pages.extend(pages_in(field(l, "pages")));
        }
        pages.sort_unstable();
        assert_eq!(pages, done.claim.pages.pages().collect::<Vec<_>>(), "the holds' pages are the claim's");
        assert_eq!(last, done.lsn, "the claim's own end is its last hold's");
        Spi::run("SET bitbm25.trace_swaps = off").unwrap();
        assert!(log_lines("bitbm25 claim:", || drop(crate::page::alloc::claim_full(&idx, 100))).is_empty());
    }

    /// `test_claim_private` logs its claim: the owner's transaction id, its pages and the record's
    /// end, before it returns.
    #[pg_test]
    fn trace_claim_private_line() {
        use crate::test_helpers::{field, log_lines, lsn};
        let idx = index();
        let oid = idx.oid().to_u32().to_string();
        assert!(log_lines("bitbm25 claim:", || drop(Spi::get_one::<String>(&format!("SELECT bitbm25.test_claim_private({oid}::oid, 5)")))).is_empty(), "trace off");
        Spi::run("SET bitbm25.trace_swaps = on").unwrap();
        let mut got = String::new();
        let lines = log_lines("bitbm25 claim:", || got = Spi::get_one::<String>(&format!("SELECT bitbm25.test_claim_private({oid}::oid, 40)")).unwrap().unwrap());
        assert_eq!(lines.len(), 1, "{lines:#?}");
        let owner: String = Spi::get_one("SELECT pg_current_xact_id()::xid::text").unwrap().unwrap();
        assert_eq!((field(&lines[0], "index"), field(&lines[0], "owner")), (oid.as_str(), owner.as_str()), "{}", lines[0]);
        assert_eq!(pages_in(field(&lines[0], "pages")), got.split(',').map(|p| p.parse::<u32>().unwrap()).collect::<Vec<_>>(), "{}", lines[0]);
        assert!(lsn(field(&lines[0], "lsn")) > 0);
    }
}
