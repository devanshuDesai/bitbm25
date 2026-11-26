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

    #[pg_test]
    fn chain_round_trip() {
        let idx = index();
        for n in [0usize, 1, 8191, 8192, 1_000_000] {
            let data = bytes(n);
            let mut w = ChainWriter::new(&idx, Kind::Segment, 100 + n as u64, WriteMode::Shared);
            w.write_all(&data).unwrap();
            let (r, crc, _claims) = w.finish().unwrap();
            assert_eq!((r.bytes, crc), (n as u64, crc32fast::hash(&data)));
            let back = read_chain(&idx, &r, Kind::Segment).unwrap();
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
        let seg = bitbm25::Segment::from_bytes(std::sync::Arc::new(read_chain(&idx, &r, Kind::Segment).unwrap())).unwrap();
        seg.verify().unwrap();
        assert_eq!(seg.info(), info);
    }

    #[pg_test]
    fn stamp_mismatch_detected() {
        let idx = index();
        let mut w = ChainWriter::new(&idx, Kind::Segment, 9, WriteMode::Shared);
        w.write_all(&bytes(30_000)).unwrap();
        let (r, _, claims) = w.finish().unwrap();
        let second = claims.iter().flat_map(|c| c.pages.iter().copied()).nth(1).unwrap();
        let mut s = read_stamp(&idx, second);
        s.chain_id = 12345;
        write_stamp_for_test(&idx, second, s);
        match read_chain(&idx, &r, Kind::Segment) {
            Err(ReadError::StampMismatch { block, .. }) => assert_eq!(block, second),
            other => panic!("expected a stamp mismatch, got {:?}", other.map(|b| b.as_ref().len())),
        }
    }

    #[pg_test]
    fn pd_lower_covers_data() {
        let idx = index();
        let mut w = ChainWriter::new(&idx, Kind::Exclusion, 11, WriteMode::Shared);
        w.write_all(&bytes(20_000)).unwrap();
        let (_, _, claims) = w.finish().unwrap();
        let used: Vec<u32> = claims.iter().flat_map(|c| c.pages.iter().copied()).take(3).collect();
        let sizes: Vec<usize> = used.iter().map(|&b| crate::page::chain::page_data_len(&idx, b)).collect();
        assert_eq!(sizes.iter().sum::<usize>(), 20_000, "pd_lower bounds exactly the data written");
        assert_eq!(read_stamp(&idx, 0).kind, Kind::Meta as u8);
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
}
