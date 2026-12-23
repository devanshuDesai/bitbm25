//! Tests of the tools the crash, replica and concurrent-build TAP cases read (write-path Task 10,
//! t/010 and t/020, review finding 10): `test_page_map`'s classification and its snapshot rule, and
//! the pause line a walk logs before it parks.

#[pgrx::pg_schema]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use pgrx::prelude::*;

    use crate::insert_merge_tests::tests::{insert, segments};
    use crate::page::alloc;
    use crate::page::stamp::Kind;
    use crate::test_helpers::{field, log_lines};
    use crate::testing::{manifest_of, meta_of, open_named};

    /// A row of `test_page_map`: block, state, chain id, in the file.
    type Row = (i64, String, i64, bool);

    fn map(index: &str) -> Vec<Row> {
        Spi::connect(|c| {
            c.select(&format!("SELECT block, state, chain_id, in_file FROM bitbm25.test_page_map('{index}'::regclass)"), None, &[])
                .unwrap()
                .map(|r| (r.get::<i64>(1).unwrap().unwrap(), r.get::<String>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap(), r.get::<bool>(4).unwrap().unwrap()))
                .collect()
        })
    }

    fn blocks(rows: &[Row], state: &str) -> BTreeSet<u32> {
        rows.iter().filter(|r| r.1 == state).map(|r| r.0 as u32).collect()
    }

    fn accounting(index: &str) -> (i64, i64, i64, i64, i64) {
        Spi::connect(|c| {
            let r = c.select(&format!("SELECT * FROM bitbm25.test_page_accounting('{index}'::regclass)"), None, &[]).unwrap().first();
            (r.get::<i64>(1).unwrap().unwrap(), r.get::<i64>(2).unwrap().unwrap(), r.get::<i64>(3).unwrap().unwrap(), r.get::<i64>(4).unwrap().unwrap(), r.get::<i64>(5).unwrap().unwrap())
        })
    }

    /// Every state `test_page_map` names, on one index, read against what the allocator and
    /// `test_page_accounting` say: live chains (with their chain ids), pending pages, retired
    /// chains after a merge, free pages by the allocator's own rule (the free list less a claim that
    /// took some of its pages), pages in flight and released, a block below `meta.blocks` that
    /// nobody owns, and the spare tail of a file extended past it.
    #[pg_test]
    fn page_map_names_every_state() {
        let rel = segments("pm", 4);
        insert("pm", 9000, 5, 256);
        let ids = Spi::get_one::<String>("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('pm_idx'::regclass) ORDER BY chain_id LIMIT 2) s").unwrap().unwrap();
        let merged = Spi::get_one::<String>(&format!("SELECT outcome FROM bitbm25.test_merge_run('pm_idx'::regclass, ARRAY[{ids}]::int8[], false, 1::int8 << 30, 1::int8 << 32)")).unwrap().unwrap();
        assert_eq!(merged, "merged");
        Spi::run("SELECT bitbm25.test_fragment_free('pm_idx'::regclass, 6)").unwrap();
        // a claim takes the first free pages: they stay in the manifest's free list until a swap
        let claimed = Spi::get_one::<String>("SELECT bitbm25.test_claim_private('pm_idx'::regclass, 3)").unwrap().unwrap();
        let given = alloc::claim(&rel, 2);
        let released = given.pages.pages().collect::<BTreeSet<u32>>();
        assert_eq!(alloc::release(&rel, &[given]), alloc::Released::Released);
        let before = meta_of("pm_idx").blocks;
        alloc::extend_by(&rel, 4, false);
        let rows = map("pm_idx");

        let meta = meta_of("pm_idx");
        let physical = unsafe { pg_sys::RelationGetNumberOfBlocksInFork(rel.as_ptr(), pg_sys::ForkNumber::MAIN_FORKNUM) };
        assert_eq!(meta.blocks, before);
        assert_eq!(rows.len() as u32, meta.blocks.max(physical), "every block of the file or the metapage's size, whichever is longer");
        assert!(rows.iter().enumerate().all(|(i, r)| r.0 == i as i64 && r.3 == (r.0 < physical as i64)), "in order, with in_file the file's length");
        assert_eq!(blocks(&rows, "live:meta"), BTreeSet::from([0]));
        let m = manifest_of("pm_idx");
        let segment_pages: BTreeSet<u32> = m.segments.iter().flat_map(|e| e.pages.pages()).collect();
        assert_eq!(blocks(&rows, "live:segment"), segment_pages);
        for e in &m.segments {
            assert!(e.pages.pages().all(|p| rows[p as usize].2 == e.chain.chain_id as i64), "a live segment's blocks carry its chain id");
        }
        assert!(!blocks(&rows, "live:manifest").is_empty() && !blocks(&rows, "live:schema").is_empty() && !blocks(&rows, "pending").is_empty());
        let retired: BTreeSet<u32> = m.retired.iter().flat_map(|r| r.pages.pages()).collect();
        assert_eq!(blocks(&rows, "retired"), retired);
        assert!(rows.iter().any(|r| r.1 == "retired" && r.2 == 0) && rows.iter().any(|r| r.1 == "retired" && r.2 > 0), "a retired manifest's chain id is 0, a retired segment's its own");
        let claimed: BTreeSet<u32> = claimed.split(',').map(|p| p.parse().unwrap()).collect();
        assert!(blocks(&rows, "in_flight").is_superset(&claimed), "the claim's pages, and any page this transaction claimed before");
        assert!(claimed.iter().all(|p| m.free.contains(*p)), "the claimed pages are still in the free list");
        assert_eq!(blocks(&rows, "released"), released);
        assert!(blocks(&rows, "free").is_disjoint(&claimed) && !blocks(&rows, "free").is_empty());
        assert_eq!(blocks(&rows, "free").len() + blocks(&rows, "in_flight").len() + released.len(), m.free.len(), "free is the free list less the claims");
        assert_eq!(blocks(&rows, "spare"), (meta.blocks..physical).collect::<BTreeSet<u32>>());
        assert_eq!(blocks(&rows, "spare").len(), 4);
        assert!(!blocks(&rows, "unaccounted").is_empty(), "test_fragment_free leaves the pages between unaccounted");
        let n = |s: &str| blocks(&rows, s).len() as i64;
        let live = n("live:meta") + n("live:manifest") + n("live:schema") + n("live:segment") + n("live:exclusion");
        let (reachable, free, retired_n, in_flight, unaccounted) = accounting("pm_idx");
        assert_eq!(reachable, live + n("pending"), "reachable");
        assert_eq!(retired_n, n("retired"), "retired");
        assert_eq!(in_flight, n("in_flight") + n("released"), "claimed and not reachable");
        assert_eq!(free, n("free") + n("spare"), "free");
        assert_eq!(unaccounted, n("unaccounted"), "unaccounted");
    }

    /// The snapshot rule (finding 10): a metapage or a file that changed while the map was taken is
    /// read again until it is the same before and after, and a writer that never pauses is an error
    /// rather than a mixed picture.
    #[pg_test]
    fn page_map_reads_again_until_still() {
        let rel = segments("pr", 2);
        let spare = |rows: &[crate::page::blocks::MapRow]| rows.iter().filter(|r| r.state == "spare").count();
        let mut rounds = 0;
        let rows = crate::page::blocks::page_map(&rel, &mut |_| rounds += 1).unwrap();
        assert_eq!((rounds, spare(&rows)), (1, 0), "nothing changed: one reading");
        let mut rounds = 0;
        let rows = crate::page::blocks::page_map(&rel, &mut |round| {
            rounds += 1;
            if round == 1 {
                alloc::extend_by(&rel, 1, false);
            }
        })
        .unwrap();
        assert_eq!((rounds, spare(&rows)), (2, 1), "the file grew under the first reading: it is read again, and shows the block");
        let mut rounds = 0;
        let rows = crate::page::blocks::page_map(&rel, &mut |_| {
            rounds += 1;
            alloc::claim(&rel, 1);
        });
        assert_eq!(rounds, 50, "a metapage that changes every time is read 50 times");
        assert!(rows.unwrap_err().contains("kept changing"));
    }

    /// The pause line (I12): a walk between its first page and its second logs the chain and the
    /// block it reads next, only for the chain `bitbm25.test_pause_chain` names, and in a parallel
    /// worker only when `test_pause_worker` names it. (Without injection points the point itself is
    /// nothing: the TAP cases park there.)
    #[pg_test]
    fn chain_pause_logs_the_next_block() {
        let rel = crate::insert_merge_tests::tests::segments("cp", 0);
        insert("cp", 1, 200, 1000);
        crate::test_helpers::flush_all("cp_idx");
        let m = manifest_of("cp_idx");
        let e = &m.segments[0];
        let pages: Vec<u32> = e.pages.pages().collect();
        assert!(pages.len() >= 3, "a segment of several pages: {pages:?}");
        let id = e.chain.chain_id;
        let read = || {
            let _ = crate::page::chain::read_chain(&rel, &e.chain, Kind::Segment, meta_of("cp_idx").blocks).unwrap();
        };
        let lines = log_lines("bitbm25 chain pause", || {
            Spi::run(&format!("SET bitbm25.test_pause_chain = {id}")).unwrap();
            read();
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!((field(&lines[0], "chain"), field(&lines[0], "next")), (id.to_string().as_str(), pages[1].to_string().as_str()));
        assert_eq!(field(&lines[0], "pid"), unsafe { pg_sys::MyProcPid }.to_string());
        assert!(log_lines("bitbm25 chain pause", || {
            Spi::run(&format!("SET bitbm25.test_pause_chain = {}", id + 1)).unwrap();
            read();
        })
        .is_empty(), "another chain's setting pauses nothing");
        assert!(log_lines("bitbm25 chain pause", || {
            Spi::run(&format!("SET bitbm25.test_pause_chain = {id}; SET bitbm25.test_pause_worker = 1")).unwrap();
            read();
        })
        .is_empty(), "a worker's pause is not the leader's");
        assert!(log_lines("bitbm25 chain pause", || {
            Spi::run("RESET bitbm25.test_pause_worker; RESET bitbm25.test_pause_chain").unwrap();
            read();
        })
        .is_empty(), "off by default");
        let _ = open_named("cp_idx");
    }
}
