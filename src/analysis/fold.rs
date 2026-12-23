//! Case folding (per character, as Lead: a final `Σ` becomes `σ`) and accent folding (canonical
//! decomposition, combining marks dropped, recomposed: `nf::strip_marks_into`).

use std::sync::OnceLock;

use super::nf::strip_marks_into;

/// `text` with case and/or accents folded, written over `out`.
#[inline]
pub(crate) fn fold_into(text: &str, case: bool, accent: bool, out: &mut String) {
    out.clear();
    if text.is_ascii() {
        out.push_str(text);
        if case {
            out.make_ascii_lowercase();
        }
        return;
    }
    fold_wide(text, case, accent, out);
}

/// `fold_into` of text that isn't all ASCII. Out of line, so a call on ASCII text saves only the
/// registers its own path needs: with the normalizer inlined here, every call paid for its
/// registers (fixes-fr6 phase 2g).
#[inline(never)]
fn fold_wide(text: &str, case: bool, accent: bool, out: &mut String) {
    match (case, accent) {
        (false, false) => out.push_str(text),
        (true, false) => out.extend(text.chars().flat_map(char::to_lowercase)),
        (false, true) => strip_marks_into(text.chars(), out),
        (true, true) => {
            if !latin1(text, out) {
                out.clear();
                strip_marks_into(text.chars().flat_map(char::to_lowercase), out);
            }
        }
    }
}

/// Both folds of `text` by a per-character table, if every character is Latin-1. Exact: folded
/// Latin-1 characters are base letters, which never compose with one another.
fn latin1(text: &str, out: &mut String) -> bool {
    static TABLE: OnceLock<[char; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        std::array::from_fn(|i| {
            let mut folded = String::new();
            strip_marks_into(char::from(i as u8).to_lowercase(), &mut folded);
            let mut folded = folded.chars();
            let first = folded.next().unwrap_or('\u{ffff}');
            if folded.next().is_some() { '\u{ffff}' } else { first }
        })
    });
    for c in text.chars() {
        match table.get(c as usize) {
            Some(&f) if f != '\u{ffff}' => out.push(f),
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::char::is_combining_mark;
    use unicode_normalization::UnicodeNormalization;

    #[test]
    fn latin1_table_is_the_general_fold() {
        let general = |t: &str| -> String { t.chars().flat_map(char::to_lowercase).nfd().filter(|c| !is_combining_mark(*c)).nfc().collect() };
        let all: String = (0u8..=255).map(char::from).collect();
        let mut out = String::new();
        fold_into(&all, true, true, &mut out);
        assert_eq!(out, general(&all));
        fold_into("ΟΔΟΣ", true, false, &mut out);
        assert_eq!(out, "οδοσ");
    }
}
