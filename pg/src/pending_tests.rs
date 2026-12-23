//! Tests of the pending list (Task 21): rows inserted after CREATE INDEX are searched like any
//! others. The cancelled read is in t/009_pending.pl (a timeout doesn't arm inside a pg_test).

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    const WS: &str = "whitespace case=fold accents=fold maxtoken=256";
    const QUERIES: [&str; 6] = ["t1", "t0 t1", "t3 OR t50", "[t7, t8] AND NOT t0", "ALL OF [t0 t2 t4]", "t299 OR t298"];

    /// Table t with an index, `built` corpus rows in it before the index and the rest inserted after.
    fn fill(built: usize, pending: usize) {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(built + pending, 23, 40);
        let insert = |from: usize, to: usize| {
            let values: Vec<String> = (from..to).map(|i| format!("({}, '{}')", i + 1, docs[i])).collect();
            for chunk in values.chunks(1000) {
                Spi::run(&format!("INSERT INTO t VALUES {}", chunk.join(","))).unwrap();
            }
        };
        insert(0, built);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', pending_analyzed = false)").unwrap();
        insert(built, built + pending);
    }

    fn id_of(r: &pgrx::spi::SpiHeapTupleData, at: usize) -> u64 {
        ((r.get::<i64>(at).unwrap().unwrap() as u64) << 16) | r.get::<i64>(at + 1).unwrap().unwrap() as u64
    }

    /// The oracle's answer for TIN text over the rows of t this transaction sees, with `dead`
    /// texts the index also holds (they count in the statistics and are never returned).
    fn oracle(text: &str, dead: &[&str]) -> Vec<(u64, f64)> {
        let rows: Vec<(u64, String)> = Spi::connect(|c| {
            c.select("SELECT (ctid::text::point)[0]::bigint, (ctid::text::point)[1]::bigint, body FROM t WHERE body IS NOT NULL", None, &[])
                .unwrap()
                .map(|r| (id_of(&r, 1), r.get::<String>(3).unwrap().unwrap()))
                .collect()
        });
        let mut refs: Vec<(u64, &str, bool)> = rows.iter().map(|(i, t)| (*i, t.as_str(), false)).collect();
        refs.extend(dead.iter().enumerate().map(|(i, t)| (u64::MAX - i as u64, *t, true)));
        let a: bitbm25::Analyzer = WS.parse().unwrap();
        bitbm25::oracle::score(&refs, &bitbm25::Query::parse_tin(&a, text).unwrap(), bitbm25::Params::default(), &a)
    }

    /// (packed ctid, score) rows of `sql`, whose columns are ctid and score.
    fn run(sql: &str) -> Vec<(u64, f32)> {
        Spi::connect(|c| {
            c.select(&format!("SELECT (x.ctid::text::point)[0]::bigint, (x.ctid::text::point)[1]::bigint, x.score FROM ({sql}) x"), None, &[])
                .unwrap()
                .map(|r| (id_of(&r, 1), r.get::<f32>(3).unwrap().unwrap_or(f32::NAN)))
                .collect()
        })
    }

    fn count(text: &str) -> i64 {
        Spi::get_one(&format!("SELECT count(*) FROM t WHERE body ==> '{text}'")).unwrap().unwrap()
    }

    /// Ordered, unordered and count results for `q` equal the oracle's.
    fn check(q: &str, dead: &[&str]) {
        let want = oracle(q, dead);
        // the ordered scan's order (ties by id), not a Sort's (ruling 23)
        Spi::run("SET enable_sort = off").unwrap();
        let top = run(&format!("SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> '{q}' ORDER BY bitbm25.score(ctid) DESC LIMIT 10"));
        bitbm25::oracle::check_ranking(&top, &want, 10).unwrap_or_else(|e| panic!("{q}: {e}"));
        let mut all: Vec<u64> = run(&format!("SELECT ctid, 0::real AS score FROM t WHERE body ==> '{q}'")).into_iter().map(|h| h.0).collect();
        let mut ids: Vec<u64> = want.iter().map(|w| w.0).collect();
        all.sort_unstable();
        ids.sort_unstable();
        assert_eq!(all, ids, "{q}");
        assert_eq!(count(q), want.len() as i64, "count {q}");
    }

    #[pg_test]
    fn inserted_rows_found() {
        fill(2_000, 500);
        for q in QUERIES {
            check(q, &[]);
        }
    }

    #[pg_test]
    fn pending_any_ctid_order() {
        Spi::run("CREATE TABLE t (id int, body text) WITH (fillfactor = 50)").unwrap();
        let docs = bitbm25::oracle::corpus(3_000, 29, 40);
        let values: Vec<String> = docs.iter().enumerate().map(|(i, d)| format!("({}, '{d}')", i + 1)).collect();
        Spi::run(&format!("INSERT INTO t VALUES {}", values[..2_000].join(","))).unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', pending_analyzed = false)").unwrap();
        Spi::run(&format!("INSERT INTO t VALUES {}", values[2_000..].join(","))).unwrap();
        // new versions of early rows land in their pages' free half: ctids below the inserts'
        Spi::run("UPDATE t SET body = body || ' t1 extra' WHERE id % 9 = 0 AND id <= 2000").unwrap();
        let ids: Vec<u64> = crate::pending::pending_rows(&crate::testing::open_named("t_idx")).into_iter().map(|r| r.tid).collect();
        assert!(ids.len() > 1_000 && !ids.is_sorted(), "the pending list holds ctids out of order");
        for q in QUERIES.into_iter().chain(["extra", "extra AND NOT t5"]) {
            assert_eq!(count(q), oracle(q, &[]).len() as i64, "{q}");
        }
    }

    #[pg_test]
    fn huge_document() {
        fill(1_000, 0);
        Spi::run("INSERT INTO t VALUES (0, repeat('filler ', 7000000) || ' needle')").unwrap();
        Spi::run("INSERT INTO t VALUES (-1, 'after the needle')").unwrap();
        assert_eq!(count("needle AND NOT after"), 1);
        assert_eq!(count("needle"), 2);
        let id: i32 = Spi::get_one("SELECT id FROM t WHERE body ==> 'filler'").unwrap().unwrap();
        assert_eq!(id, 0);
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    #[pg_test]
    fn empty_index_and_pending_only() {
        fill(0, 0);
        assert_eq!(count("t1"), 0);
        assert!(run("SELECT ctid, bitbm25.score(ctid) AS score FROM t WHERE body ==> 't1' ORDER BY 2 DESC LIMIT 5").is_empty());
        assert!(run("SELECT ctid, 0::real AS score FROM t WHERE body ==> 't1 OR t2'").is_empty());
        Spi::run("DROP TABLE t").unwrap();
        fill(0, 300);
        assert!(crate::testing::manifest_of("t_idx").segments.is_empty(), "every row is pending");
        for q in QUERIES {
            check(q, &[]);
        }
    }

    #[pg_test]
    fn aborted_insert_hidden() {
        fill(400, 100);
        Spi::run("DO $$ BEGIN INSERT INTO t VALUES (0, 't1 t1 t1 onlyaborted'); RAISE EXCEPTION 'undo'; EXCEPTION WHEN OTHERS THEN NULL; END $$").unwrap();
        assert_eq!(count("onlyaborted"), 0);
        assert!(run("SELECT ctid, 0::real AS score FROM t WHERE body ==> 'onlyaborted'").is_empty());
        // the index holds the aborted row, so t1's document frequency and N count it
        check("t1", &["t1 t1 t1 onlyaborted"]);
        check("t1 OR t2", &["t1 t1 t1 onlyaborted"]);
    }

    /// Text NULL and text that analyzes to nothing, inserted after the build (Review Focus 1).
    #[pg_test]
    fn pending_empty_and_null_rows() {
        fill(0, 0);
        Spi::run("INSERT INTO t VALUES (1, ''), (2, '!!!'), (3, NULL), (4, 'apple pie'), (5, 'apple')").unwrap();
        let p = crate::testing::meta_of("t_idx").pending;
        assert_eq!(p.rows, 4, "NULL is not indexed; empty texts are, and count toward N");
        check("apple", &[]);
        check("pie", &[]);
    }

    #[pg_test(error = "bitbm25 index t_idx: the pending list is corrupt")]
    fn verify_detects_pending_corruption() {
        fill(0, 200);
        let block = crate::testing::meta_of("t_idx").pending.head.block;
        Spi::run(&format!("SELECT bitbm25.test_corrupt('t_idx'::regclass, {block})")).unwrap();
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// A free list in a thousand pieces doesn't stop a long text: a claim is recorded in the
    /// metapage as runs of blocks, and takes new blocks when free ones would crowd it.
    #[pg_test]
    fn long_text_with_fragmented_free_list() {
        use crate::page::manifest::{structure_lock, swap, Delta};
        fill(100, 0);
        let idx = crate::testing::open_named("t_idx");
        // every other page of 2,400 new ones, freed as three dead writers' claims
        let lock = structure_lock(&idx, true);
        let dead = pg_sys::TransactionId::from(3u32); // long since committed
        for _ in 0..3 {
            crate::page::meta::update_meta(&idx, |m| {
                let pages: Vec<u32> = crate::page::alloc::extend(&idx, m, 800, 800).0.into_iter().step_by(2).collect();
                m.in_flight.push(crate::page::alloc::Claim { owner: dead, pages: crate::page::alloc::Runs::from_pages(pages), unused: Default::default() })
            });
            swap(&idx, Delta::ReclaimInFlight);
        }
        drop(lock);
        assert!(crate::testing::manifest_of("t_idx").free.len() >= 1_200);
        Spi::run("INSERT INTO t VALUES (0, repeat('filler ', 1400000) || ' needle')").unwrap(); // 1,204 pages
        assert_eq!(count("needle"), 1);
        Spi::run("INSERT INTO t VALUES (-1, 'another needle')").unwrap();
        assert_eq!(count("needle"), 2);
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    #[pg_test]
    fn flush_at_threshold() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        let docs = bitbm25::oracle::corpus(20_500, 31, 40);
        let insert = |from: usize, to: usize| {
            let values: Vec<String> = (from..to).map(|i| format!("({}, '{}')", i + 1, docs[i])).collect();
            Spi::run(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        };
        insert(0, 500);
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072, pending_analyzed = false)").unwrap();
        let segments = || crate::testing::manifest_of("t_idx").segments.len();
        let was = segments();
        let mut at = 500;
        while segments() == was {
            assert!(at < docs.len(), "20,000 rows never flushed");
            insert(at, at + 100);
            at += 100;
        }
        assert_eq!(segments(), was + 1, "a flush adds one segment");
        let p = crate::testing::meta_of("t_idx").pending;
        assert!(p.rows < 100 && p.bytes < 131072, "the pending list shrank to the rows after the flush: {p:?}");
        assert_eq!(crate::pending::pending_rows(&crate::testing::open_named("t_idx")).len() as u64, p.rows);
        let m = crate::testing::manifest_of("t_idx");
        assert_eq!(m.segments.iter().map(|s| s.rows).sum::<u64>() + p.rows, at as u64, "every row is in a segment or pending");
        assert!(!m.retired.is_empty(), "the flushed pending pages are retired");
        for q in QUERIES {
            check(q, &[]);
        }
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// A flush builds its segment as the index was built, whatever ALTER INDEX has set since
    /// (queries are refused until a REINDEX, but inserts and VACUUM go on): segments that differ
    /// in k1, b or analysis couldn't be merged.
    #[pg_test]
    fn flush_keeps_the_options_the_index_was_built_with() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("INSERT INTO t SELECT g, 'built wi-fi ' || g FROM generate_series(1, 50) g").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072, pending_analyzed = false)").unwrap();
        Spi::run("ALTER INDEX t_idx SET (k1 = 2.0, b = 0.5, tokenizer = 'unicode')").unwrap();
        Spi::run("INSERT INTO t VALUES (0, 'flushed wi-fi ' || repeat('pad ', 35000))").unwrap(); // 140 kB: flushes
        let parts = crate::testing::parts_of("t_idx");
        assert_eq!(parts.len(), 2, "the insert flushed");
        // the whitespace tokenizer keeps wi-fi whole; the unicode one would have split it
        let hits = bitbm25::Search::new(parts.clone(), bitbm25::Query::Term("wi-fi".into())).unwrap().count(&mut bitbm25::AllVisible).unwrap();
        assert_eq!(hits, 51);
        bitbm25::Merge::new(parts).unwrap_or_else(|e| panic!("VACUUM could not merge the segments: {e}"));
    }

    /// A flushed long text's own chain is retired with the pending pages before the new head.
    #[pg_test]
    fn flush_retires_overflow() {
        Spi::run("CREATE TABLE t (id int, body text)").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072, pending_analyzed = false)").unwrap();
        Spi::run("INSERT INTO t VALUES (1, 'small one')").unwrap();
        Spi::run("INSERT INTO t VALUES (2, repeat('long ', 40000) || 'needle')").unwrap(); // 200 kB: flushes
        let p = crate::testing::meta_of("t_idx").pending;
        assert_eq!((p.rows, p.bytes, p.head), (0, 0, p.tail), "{p:?}");
        let m = crate::testing::manifest_of("t_idx");
        assert_eq!(m.segments.iter().map(|s| s.rows).collect::<Vec<_>>(), [2]);
        let retired: usize = m.retired.iter().map(|r| r.pages.len()).sum();
        assert!(retired >= 200_000 / 8192, "the long text's {retired} pages are retired");
        assert!(crate::testing::meta_of("t_idx").in_flight.is_empty(), "nothing is left in flight");
        assert_eq!((count("needle"), count("small"), count("long OR one")), (1, 1, 2));
        Spi::run("INSERT INTO t VALUES (3, 'small two')").unwrap();
        assert_eq!(count("small"), 2);
        Spi::run("SELECT bitbm25.verify('t_idx'::regclass)").unwrap();
    }

    /// Pending pages come off the free list before the file grows.
    #[pg_test]
    fn pending_pages_reuse_free_pages() {
        fill(200, 0);
        let free: i64 = Spi::get_one("SELECT bitbm25.test_retire_chain('t_idx'::regclass)").unwrap().unwrap();
        // (one transaction: nothing retired is past its horizon yet, so free pages come from the
        // segment writer's unused claim)
        let before = crate::testing::manifest_of("t_idx").free;
        assert!(before.len() > 2 && free > 0);
        let size = |()| Spi::get_one::<i64>("SELECT pg_relation_size('t_idx')").unwrap().unwrap();
        let was = size(());
        Spi::run("INSERT INTO t SELECT g, repeat('word ', 300) FROM generate_series(1, 10) g").unwrap();
        let p = crate::testing::meta_of("t_idx").pending;
        assert!(before.contains(p.head.block) && before.contains(p.tail.block) && p.head.block != p.tail.block, "{p:?} of {before:?}");
        assert_eq!(size(()), was, "the file didn't grow");
        // a swap takes them off the free list; none is handed out twice
        Spi::run("SELECT bitbm25.test_retire_chain('t_idx'::regclass)").unwrap();
        let m = crate::testing::manifest_of("t_idx");
        assert!(!m.free.contains(p.head.block) && !m.free.contains(p.tail.block));
        assert!(crate::testing::meta_of("t_idx").in_flight.is_empty(), "nothing is left in flight");
        // (test_retire_chain's segments are filler, so the rows are read, not searched)
        assert_eq!(crate::pending::pending_rows(&crate::testing::open_named("t_idx")).len(), 10);
    }
}
