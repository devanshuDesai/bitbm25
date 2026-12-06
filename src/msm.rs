//! `AT LEAST min OF kids` on the general path (query-shape spec, "`src/msm.rs`"): which rows of a
//! word at least `min` kids match, and which blocks can't hold such a row.

/// Whether a block can hold a row matching `AT LEAST min` of the kids: `present[k]` is kid k's own
/// may-match test in the block (for a kid that needs a term); `free` counts the kids that need no
/// term (they may match anywhere). A row matches only if `min` kids do, and a kid needing a term
/// matches only in a block holding one, so any other block holds no match.
pub(crate) fn block_may_match(present: &[bool], free: u32, min: u32) -> bool {
    present.iter().filter(|&&p| p).count() as u64 + free as u64 >= min as u64
}

/// The rows of a 64-row word where at least `min` of `masks` are set: a bit-sliced counter (one
/// ripple adder of ⌈log2(len+1)⌉ bits per mask), then one compare against `min` per lane.
/// `min == 0` → `!0`; `min > masks.len()` → 0.
pub(crate) fn rows(masks: &[u64], min: u32) -> u64 {
    if min == 0 {
        return !0;
    }
    if min as usize > masks.len() {
        return 0;
    }
    let bits = (usize::BITS - masks.len().leading_zeros()) as usize; // enough for len
    let mut c = [0u64; usize::BITS as usize];
    for &m in masks {
        let mut carry = m;
        for slice in c[..bits].iter_mut() {
            if carry == 0 {
                break;
            }
            let next = *slice & carry;
            *slice ^= carry;
            carry = next;
        }
    }
    // count >= min, lane by lane, from the top bit down
    let (mut gt, mut eq) = (0u64, !0u64);
    for (j, &slice) in c[..bits].iter().enumerate().rev() {
        if (min >> j) & 1 == 1 {
            eq &= slice;
        } else {
            gt |= eq & slice;
            eq &= !slice;
        }
    }
    gt | eq
}

/// Whether every row an `AT LEAST min` node matches holds a term: `min` > the kids needing none.
pub(crate) fn needs_term(kids_need: &[bool], min: u32) -> bool {
    min as usize > kids_need.iter().filter(|&&n| !n).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_equals_counting() {
        let mut x = 7u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let len = (next() % 71) as usize;
            let min = (next() % (len as u64 + 2)) as u32;
            let density = next() % 3;
            let masks: Vec<u64> = (0..len)
                .map(|_| {
                    let mut m = 0u64;
                    for b in 0..64 {
                        let r = next() % 64;
                        let set = match density {
                            0 => r == 0,
                            1 => r < 32,
                            _ => r != 0,
                        };
                        m |= (set as u64) << b;
                    }
                    m
                })
                .collect();
            let want = (0..64).filter(|&b| masks.iter().filter(|&&m| m >> b & 1 == 1).count() >= min as usize).fold(0u64, |w, b| w | 1 << b);
            assert_eq!(rows(&masks, min), want, "len {len} min {min}");
        }
        assert_eq!(rows(&[0b1011, 0b0110, 0b1100], 2), 0b1110);
        assert_eq!(rows(&[], 1), 0);
        let x = 0x8000_0000_0000_0001;
        assert_eq!(rows(&[x], 1), x);
        assert_eq!(rows(&[!0; 64], 64), !0);
        assert_eq!(rows(&[0b1, 0b1], 0), !0);
    }

    #[test]
    fn block_may_match_cases() {
        assert!(!block_may_match(&[true, false, false], 0, 2));
        assert!(block_may_match(&[true, true, false], 0, 2));
        assert!(block_may_match(&[true, false, false], 1, 2));
        assert!(block_may_match(&[], 0, 0));
        assert!(!block_may_match(&[false], 0, 1));
    }

    #[test]
    fn needs_term_cases() {
        assert!(needs_term(&[true, true], 1));
        assert!(!needs_term(&[true, false], 1));
        assert!(needs_term(&[true, false], 2));
        assert!(!needs_term(&[false, false], 2));
        assert!(!needs_term(&[true], 0));
    }
}
