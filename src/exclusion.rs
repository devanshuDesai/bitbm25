//! Rows a segment's searches leave out: deleted rows, or any filter of the host's. An exclusion is
//! made from the host's ids (`Segment::exclude`), so nothing about it depends on how the segment
//! orders its rows; inside, it is a bit per row.
//!
//! Bytes (`write_to`), little-endian: `b"BBEX"`, the format version (u32), the checksum that names
//! its segment (u32), rows rounded up to a multiple of 64 (u64), rows excluded (u64), a u64 word per
//! 64 rows, and a CRC32 of all of that.

use std::io::{self, Write};
use std::sync::Arc;

use crate::{bad_input, invalid, Segment};

const MAGIC: &[u8; 4] = b"BBEX";
pub(crate) const VERSION: u32 = 1;
const HEAD: usize = 4 + 4 + 4 + 8 + 8;

/// The rows of one segment that searches leave out. `Clone` (an `Arc` inside), `Send + Sync`.
#[derive(Clone, Debug)]
pub struct Exclusion {
    pub(crate) bits: Arc<[u64]>, // bit r: the segment's row r is excluded
    segment: u32,                // the segment's identity
    excluded: u64,
}

impl Exclusion {
    /// How many rows it excludes.
    pub fn excluded(&self) -> u64 {
        self.excluded
    }

    /// Writes its bytes, for `Segment::exclusion_from_bytes` to read back.
    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        let mut b = Vec::with_capacity(HEAD + self.bits.len() * 8 + 4);
        b.extend_from_slice(MAGIC);
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&self.segment.to_le_bytes());
        b.extend_from_slice(&((self.bits.len() as u64) * 64).to_le_bytes()); // rows, rounded up to whole words
        b.extend_from_slice(&self.excluded.to_le_bytes());
        self.bits.iter().for_each(|w| b.extend_from_slice(&w.to_le_bytes()));
        b.extend_from_slice(&crc32fast::hash(&b).to_le_bytes());
        out.write_all(&b)
    }

    /// Whether this is an exclusion of `idx`.
    pub(crate) fn belongs_to(&self, idx: &crate::Index) -> bool {
        self.segment == idx.identity() && self.bits.len() == idx.rows().div_ceil(64)
    }

    fn has(&self, row: usize) -> bool {
        self.bits[row >> 6] >> (row & 63) & 1 == 1
    }
}

impl Segment {
    /// A new exclusion of this segment: `base`'s rows, plus every other row whose id `dead` says
    /// true for. Calls `dead` once for each row `base` doesn't exclude, in no promised order (like
    /// `Vec::retain`). `base` must be this segment's (`InvalidInput` otherwise). If `dead` panics,
    /// the panic unwinds out and nothing changes.
    pub fn exclude(&self, base: Option<&Exclusion>, mut dead: impl FnMut(u64) -> bool) -> io::Result<Exclusion> {
        let idx = self.index();
        let words = idx.rows().div_ceil(64);
        if let Some(b) = base.filter(|b| b.segment != idx.identity() || b.bits.len() != words) {
            return Err(bad_input(format!("an exclusion of another segment ({:08x}) can't be a base for this one", b.segment)));
        }
        let mut bits = base.map_or_else(|| vec![0u64; words], |b| b.bits.to_vec());
        let mut excluded = base.map_or(0, |b| b.excluded);
        for row in 0..idx.rows() {
            let (w, bit) = (row >> 6, 1u64 << (row & 63));
            if bits[w] & bit == 0 && dead(idx.id(row)) {
                bits[w] |= bit;
                excluded += 1;
            }
        }
        Ok(Exclusion { bits: bits.into(), segment: idx.identity(), excluded })
    }

    /// The ids of the rows `ex` leaves in (all rows, for None), in no promised order.
    pub fn live_ids<'a>(&'a self, ex: Option<&'a Exclusion>) -> impl Iterator<Item = u64> + 'a {
        let idx = self.index();
        (0..idx.rows()).filter(move |&r| !ex.is_some_and(|e| e.has(r))).map(move |r| idx.id(r))
    }

    /// Reads an exclusion `Exclusion::write_to` wrote. Damaged bytes are `InvalidData`, and so are
    /// bytes of another segment's exclusion.
    pub fn exclusion_from_bytes(&self, b: &[u8]) -> io::Result<Exclusion> {
        let idx = self.index();
        if b.len() < HEAD + 4 || &b[..4] != MAGIC {
            return Err(invalid("not an exclusion"));
        }
        let (body, crc) = b.split_at(b.len() - 4);
        if crc32fast::hash(body).to_le_bytes() != crc {
            return Err(invalid("exclusion is corrupt (checksum mismatch)"));
        }
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let version = u32_at(4);
        if version != VERSION {
            return Err(invalid(format!("exclusion format version {version}; this build reads version {VERSION}")));
        }
        if u32_at(8) != idx.identity() {
            return Err(invalid("exclusion belongs to another segment"));
        }
        let words = idx.rows().div_ceil(64);
        if u64_at(12) != words as u64 * 64 || body.len() != HEAD + words * 8 {
            return Err(invalid("exclusion has the wrong size for its segment"));
        }
        let bits: Arc<[u64]> = body[HEAD..].as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
        let excluded = u64_at(20);
        let past_end = bits.last().map_or(0, |w| w & !(u64::MAX >> ((64 - idx.rows() % 64) % 64)));
        if bits.iter().map(|w| w.count_ones() as u64).sum::<u64>() != excluded || past_end != 0 {
            return Err(invalid("exclusion is corrupt (its count doesn't match its rows)"));
        }
        Ok(Exclusion { bits, segment: u32_at(8), excluded })
    }
}
