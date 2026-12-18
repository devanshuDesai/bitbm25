//! The long-token policy's cuts, at grapheme-cluster boundaries (as Lead's `long_tokens.rs`
//! behaves): never inside a cluster unless one cluster alone is longer than the limit, and then
//! at character boundaries.

use unicode_segmentation::UnicodeSegmentation;

/// The end of `term`'s longest whole-grapheme prefix of at most `max` bytes (0: none fits).
pub(crate) fn truncate_end(term: &str, max: usize) -> usize {
    let mut end = 0;
    for g in term.graphemes(true) {
        if end + g.len() > max {
            break;
        }
        end += g.len();
    }
    end
}

/// Calls `f` with each chunk of `term`, at most `max` bytes each: whole graphemes, packed
/// greedily; a chunk that would start with a grapheme longer than `max` takes as many of its
/// characters as fit, and the rest of that grapheme starts the next chunk. A character longer
/// than `max` (only below 4 bytes, which `maxtoken` never is) is a chunk alone.
pub(crate) fn split(term: &str, max: usize, mut f: impl FnMut(&str)) {
    let (mut start, mut end) = (0, 0); // the chunk being packed
    for (at, g) in term.grapheme_indices(true) {
        let mut unit = at..at + g.len();
        loop {
            if unit.end - start <= max {
                end = unit.end;
                break;
            }
            if end > start {
                f(&term[start..end]);
                start = end;
                continue;
            }
            // the chunk would start with a cluster longer than `max`: cut it at a character
            let mut cut = start + max;
            while !term.is_char_boundary(cut) {
                cut -= 1;
            }
            if cut == start {
                cut += term[start..].chars().next().map_or(1, char::len_utf8);
            }
            f(&term[start..cut]);
            (start, end) = (cut, cut);
            unit = cut..unit.end;
        }
    }
    if end > start {
        f(&term[start..end]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(term: &str, max: usize) -> Vec<String> {
        let mut out = Vec::new();
        split(term, max, |c| out.push(c.to_string()));
        out
    }

    #[test]
    fn cuts() {
        assert_eq!(chunks("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(chunks("abcd", 4), ["abcd"]);
        // e + three marks is one 7-byte cluster: cut at characters inside it
        let c = "e\u{301}\u{302}\u{303}";
        assert_eq!(chunks(c, 4), ["e\u{301}", "\u{302}\u{303}"]);
        assert_eq!(chunks(&format!("ab{c}"), 4), ["ab", "e\u{301}", "\u{302}\u{303}"]);
        assert_eq!(chunks(&format!("{c}x"), 7), [c, "x"]);
        assert_eq!(truncate_end("abcdefghij", 4), 4);
        assert_eq!(truncate_end(c, 4), 0);
        assert_eq!(truncate_end(&format!("ab{c}"), 7), 2);
        for max in 4..12 {
            let t = format!("{c}ab👩\u{200d}👩\u{200d}👧\u{200d}👦xyz{c}");
            assert_eq!(chunks(&t, max).concat(), t);
            assert!(chunks(&t, max).iter().all(|k| k.len() <= max && !k.is_empty()));
        }
    }

    /// Every max ends, below the parser's 4 too (B3: there a character wider than `max` was cut
    /// to nothing, forever): the chunks spell the term, none is empty, and only a character
    /// wider than `max` makes one longer, alone.
    #[test]
    fn every_max_ends() {
        let t = "e\u{301}\u{302}\u{303}ab👩\u{200d}👩\u{200d}👧\u{200d}👦xyzé";
        for max in 0..12 {
            let mut out: Vec<String> = Vec::new();
            split(t, max, |k| {
                assert!(out.len() < t.len(), "max {max}: more chunks than bytes, {:?}", &out[out.len() - 3..]);
                out.push(k.to_string());
            });
            assert_eq!(out.concat(), t, "max {max}");
            assert!(out.iter().all(|k| !k.is_empty() && (k.len() <= max || k.chars().count() == 1)), "max {max}: {out:?}");
        }
    }
}
