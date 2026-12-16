//! Tests of the measurement observers (write-path plan, W0m): `--features "pg_test measure"`.

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    use crate::page::stamp::{self, Kind};
    use crate::page::{page_data, Buf};
    use crate::testing::{meta_of, open_named};

    /// `measure_manifest_state(index)`: generation, segments, incarnation, head, tail.
    fn state(index: &str) -> Vec<i64> {
        Spi::connect(|c| {
            let r = c.select(&format!("SELECT generation, segments, incarnation, head, tail FROM bitbm25.measure_manifest_state('{index}'::regclass)"), None, &[]).unwrap().first();
            (1..=5).map(|i| r.get::<i64>(i).unwrap().unwrap()).collect()
        })
    }

    /// The list's pages from block `first` on, by their stamps' next links to the page with none:
    /// each page's stamp ordinal and the bytes of data below its `pd_lower`.
    fn list_pages(index: &str, first: pg_sys::BlockNumber) -> Vec<(i64, i64)> {
        let rel = open_named(index);
        let (mut pages, mut block) = (Vec::new(), first);
        loop {
            let b = Buf::read(rel.as_ptr(), block, pg_sys::BUFFER_LOCK_SHARE);
            // SAFETY: the locked page.
            let (s, len) = unsafe { (stamp::get(b.page()), page_data(b.page()).len()) };
            assert_eq!(s.kind, Kind::Pending as u8, "block {block} is a pending page");
            pages.push((i64::from(s.ordinal), len as i64));
            if s.next == pg_sys::InvalidBlockNumber {
                return pages;
            }
            assert!(pages.len() < 10_000, "the list ends");
            block = s.next;
        }
    }

    /// The metapage's incarnation as its encoded bytes give it (after the magic and the layout
    /// version), not as `read_meta` decodes it.
    fn raw_incarnation(index: &str) -> u64 {
        let rel = open_named(index);
        let b = Buf::read(rel.as_ptr(), 0, pg_sys::BUFFER_LOCK_SHARE);
        // SAFETY: the locked metapage.
        let data = unsafe { page_data(b.page()) };
        u64::from_le_bytes(data[8..16].try_into().unwrap())
    }

    /// `measure_manifest_state` names the capture a matched reference is identified by (R25), as
    /// head's does: the metapage's incarnation (its 64 bits as an int8) and generation, and the
    /// pending list's head and tail as `ordinal << 16 | offset`: the list's first page, and its
    /// last page's stamp and the end of its data. After flushes the head is where the last flush
    /// left it, on the list's first page.
    #[pg_test]
    fn manifest_state_names_the_capture() {
        Spi::run("CREATE TABLE ms (id int, body text); CREATE INDEX ms_idx ON ms USING bitbm25 (body) WITH (max_mutable_segment_size = 131072)").unwrap();
        let insert = |from: i64, to: i64| Spi::run(&format!("INSERT INTO ms SELECT g, 'w' || g || ' ' || repeat('fill ', 60) FROM generate_series({from}, {to}) g")).unwrap();
        let built = state("ms_idx");
        insert(1, 60);
        let (s, m) = (state("ms_idx"), meta_of("ms_idx"));
        let p = list_pages("ms_idx", m.pending.head.block);
        assert!(p.len() >= 2, "{p:?}");
        assert_eq!(s[0], built[0], "60 rows of some 300 bytes flush nothing at 128 kB");
        assert_eq!((s[0], s[2]), (m.generation as i64, raw_incarnation("ms_idx") as i64), "the metapage's generation and incarnation bits");
        let last = p[p.len() - 1];
        assert_eq!((s[3], s[4]), (p[0].0 << 16, last.0 << 16 | last.1), "a list never flushed: its head at the first page's start, its tail at the last's end");
        insert(61, 1000);
        let (s, m) = (state("ms_idx"), meta_of("ms_idx"));
        let p = list_pages("ms_idx", m.pending.head.block);
        assert!(s[0] > built[0] && s[1] > 0, "flushed: {s:?}");
        assert_eq!(s[2], raw_incarnation("ms_idx") as i64, "a flush keeps the incarnation");
        let last = p[p.len() - 1];
        assert!(s[3] >> 16 == p[0].0 && s[3] & 0xffff <= p[0].1, "the head on the list's first page: {s:?} {p:?}");
        assert_eq!(s[4], last.0 << 16 | last.1, "the tail at the last page's end");
    }
}
