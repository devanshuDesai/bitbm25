//! Unicode normalization in scratch bounded by a constant, whatever the text (fixes-fr6 C1).
//! unicode-normalization's iterators hold a run of nonstarters (combining marks) until a starter
//! ends it, to put the run in canonical order: 8 bytes a mark, and a word of marks is one run, so a
//! word held its whole length before the long-token policy could cut it. These give the crate's
//! strings and hold at most `RUN` marks at once: a longer run is put in order by reading it again
//! from the text, once for each combining class it holds. The crate's tables and per-character
//! lookups stay the source of truth; its iterators serve here only as the tests' oracle.

use unicode_normalization::char::{canonical_combining_class, compose, decompose_canonical, decompose_compatible, is_combining_mark};
use unicode_normalization::{is_nfc_quick, IsNormalized};

/// The marks of a run held in place; a longer run is read again from the text (`Run::end_long`).
/// No scalar decomposes to more than 3 nonstarters (`tests::run_premises`), and text in UAX #15's
/// Stream-Safe Text Format holds no run past 30, so such text is never read again.
const RUN: usize = 32;
const _: () = assert!(RUN >= 30, "RUN holds a stream-safe run");

/// Which normal form: NFC (canonical decomposition, composed) or NFKC (compatibility
/// decomposition, composed).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Form {
    Nfc,
    #[cfg_attr(not(any(test, feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko")), allow(dead_code))]
    Nfkc,
}

/// `chars`' canonical decomposition with its combining marks dropped, composed, appended to
/// `out`: the crate's `nfd().filter(|c| !is_combining_mark(*c)).nfc()`, holding nothing but
/// `out`. Every scalar of nonzero combining class is a combining mark (`nonstarters_are_marks`),
/// so canonical ordering moves only what the filter drops; what is left are starters, already
/// decomposed, which NFC composes pairwise from the left (`strip_marks_is_the_crates`).
#[inline]
pub(crate) fn strip_marks_into(chars: impl Iterator<Item = char>, out: &mut String) {
    let mut last: Option<char> = None;
    for c in chars {
        decompose_canonical(c, |d| {
            if is_combining_mark(d) {
                return;
            }
            last = match last.map(|l| (l, compose(l, d))) {
                Some((_, Some(r))) => Some(r),
                Some((l, None)) => {
                    out.push(l);
                    Some(d)
                }
                None => Some(d),
            };
        });
    }
    if let Some(l) = last {
        out.push(l);
    }
}

/// `text` in NFC, written over `out` (the crate's `nfc()`).
pub(crate) fn nfc_into(text: &str, out: &mut String) {
    out.clear();
    normalize(Form::Nfc, text, |c| out.push(c));
}

/// Whether `text` is in NFC (the crate's `is_nfc`, which composes a whole run where its quick
/// check can't tell): compared with its NFC form as that is made, nothing held.
pub(crate) fn is_nfc(text: &str) -> bool {
    match is_nfc_quick(text.chars()) {
        IsNormalized::Yes => true,
        IsNormalized::No => false,
        IsNormalized::Maybe => {
            let (mut chars, mut same) = (text.chars(), true);
            normalize(Form::Nfc, text, |c| same &= chars.next() == Some(c));
            same && chars.next().is_none()
        }
    }
}

/// Calls `f` with each character of `c`'s full decomposition under `form`, unordered.
#[inline]
fn decompose(form: Form, c: char, f: impl FnMut(char)) {
    match form {
        Form::Nfc => decompose_canonical(c, f),
        Form::Nfkc => decompose_compatible(c, f),
    }
}

/// Where a character of the decomposed text is: its scalar's byte offset in the text, and its
/// index in that scalar's decomposition.
type At = (usize, usize);

/// Calls `f` with each character of `text`'s decomposition under `form` from `from` up to `to`
/// (excluded), and its combining class.
fn each_between(form: Form, text: &str, from: At, to: At, mut f: impl FnMut(u8, char)) {
    for (i, c) in text[from.0..].char_indices() {
        let p = from.0 + i;
        if p > to.0 || (p == to.0 && to.1 == 0) {
            return;
        }
        let lo = if p == from.0 { from.1 } else { 0 };
        let hi = if p == to.0 { to.1 } else { usize::MAX };
        let mut j = 0;
        decompose(form, c, |m| {
            if (lo..hi).contains(&j) {
                f(canonical_combining_class(m), m);
            }
            j += 1;
        });
    }
}

/// The text read so far, past what is written: the last starter, while it may still compose with
/// what follows, and the run of marks after it.
struct Run {
    /// The starter the run's marks and the next starter may compose with (None before any, and
    /// once marks kept after it are written).
    starter: Option<char>,
    /// The run's first `n` marks and their classes, as read; `long` once more came.
    marks: [(u8, char); RUN],
    n: usize,
    long: bool,
    /// Where the run starts.
    from: At,
}

impl Run {
    /// A mark of class `cc` at `at`.
    #[inline]
    fn mark(&mut self, cc: u8, m: char, at: At) {
        if self.n == 0 && !self.long {
            self.from = at;
        }
        if self.n < RUN {
            self.marks[self.n] = (cc, m);
            self.n += 1;
        } else {
            self.long = true;
        }
    }

    /// The starter `s`, after `end`: composed with the starter before it where no kept mark
    /// stands between them, as NFC does.
    #[inline]
    fn starter(&mut self, s: char, emit: &mut impl FnMut(char)) {
        self.starter = match self.starter.map(|k| (k, compose(k, s))) {
            Some((_, Some(r))) => Some(r),
            Some((k, None)) => {
                emit(k);
                Some(s)
            }
            None => Some(s),
        };
    }

    /// The run ends at `end` (a starter, or the text's end): its marks in canonical order (by
    /// class, stably), each composed with the starter where NFC composes it (unblocked: no kept
    /// mark of its class or higher before it), and the starter written before the marks kept, if
    /// any. Held in place up to `RUN` marks; longer, read from `text` again.
    #[inline]
    fn end(&mut self, form: Form, text: &str, end: At, emit: &mut impl FnMut(char)) {
        if self.long {
            self.end_long(form, text, end, emit);
        } else if self.n > 0 {
            let run = &mut self.marks[..self.n];
            for i in 1..run.len() {
                let mut k = i;
                while k > 0 && run[k - 1].0 > run[k].0 {
                    run.swap(k - 1, k);
                    k -= 1;
                }
            }
            let (mut kept, mut last) = (0, None::<u8>);
            for i in 0..run.len() {
                let (cc, m) = run[i];
                if let Some(r) = self.starter.filter(|_| last.is_none_or(|l| l < cc)).and_then(|s| compose(s, m)) {
                    self.starter = Some(r);
                    continue;
                }
                run[kept] = (cc, m);
                kept += 1;
                last = Some(cc);
            }
            if kept > 0 {
                if let Some(s) = self.starter.take() {
                    emit(s);
                }
                run[..kept].iter().for_each(|&(_, m)| emit(m));
            }
        }
        (self.n, self.long) = (0, false);
    }

    /// `end` for a run longer than `RUN`, read from `text` again: once for the classes it holds;
    /// once a class, ascending, to compose its leading marks with the starter (in canonical order
    /// a class's marks after the first that doesn't compose are blocked by it, and a lower
    /// class's never block a higher one); and, if any mark is kept, once a class to write those
    /// kept: 1 + 2 K reads for K classes, at most 55 (`tests::run_premises`). 256 flags and counts
    /// held, whatever the run's length.
    #[cold]
    #[inline(never)]
    fn end_long(&mut self, form: Form, text: &str, end: At, emit: &mut impl FnMut(char)) {
        let (mut present, mut len) = ([false; 256], 0usize);
        each_between(form, text, self.from, end, |cc, _| {
            present[cc as usize] = true;
            len += 1;
        });
        let mut composed = [0usize; 256];
        if let Some(mut s) = self.starter {
            for c in classes(&present) {
                let mut blocked = false;
                each_between(form, text, self.from, end, |cc, m| {
                    if cc != c || blocked {
                        return;
                    }
                    match compose(s, m) {
                        Some(r) => {
                            s = r;
                            composed[c as usize] += 1;
                        }
                        None => blocked = true,
                    }
                });
            }
            self.starter = Some(s);
        }
        if composed.iter().sum::<usize>() == len {
            return;
        }
        if let Some(s) = self.starter.take() {
            emit(s);
        }
        for c in classes(&present) {
            let mut skip = composed[c as usize];
            each_between(form, text, self.from, end, |cc, m| {
                if cc != c {
                    return;
                }
                if skip > 0 {
                    skip -= 1;
                } else {
                    emit(m);
                }
            });
        }
    }
}

/// The nonzero classes `present` flags, ascending.
fn classes(present: &[bool; 256]) -> impl Iterator<Item = u8> + '_ {
    (1..256usize).filter(|&c| present[c]).map(|c| c as u8)
}

/// `text` in `form` (the crate's `nfc()` or `nfkc()`), each character given to `emit` in order,
/// holding at most `RUN` marks at once.
pub(crate) fn normalize(form: Form, text: &str, mut emit: impl FnMut(char)) {
    let mut run = Run { starter: None, marks: [(0, '\0'); RUN], n: 0, long: false, from: (0, 0) };
    for (p, c) in text.char_indices() {
        let mut j = 0;
        decompose(form, c, |x| {
            match canonical_combining_class(x) {
                0 => {
                    run.end(form, text, (p, j), &mut emit);
                    run.starter(x, &mut emit);
                }
                cc => run.mark(cc, x, (p, j)),
            }
            j += 1;
        });
    }
    run.end(form, text, (text.len(), 0), &mut emit);
    if let Some(s) = run.starter {
        emit(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::UnicodeNormalization;

    fn scalars() -> impl Iterator<Item = char> {
        (0..=0x10FFFFu32).filter_map(char::from_u32)
    }

    /// `strip_marks_into`'s premise, over every scalar: a nonzero combining class is a mark's.
    #[test]
    fn nonstarters_are_marks() {
        let bad: Vec<String> = scalars().filter(|&c| canonical_combining_class(c) != 0 && !is_combining_mark(c)).map(|c| format!("U+{:04X}", c as u32)).collect();
        assert!(bad.is_empty(), "nonstarters that are not combining marks: {bad:?}");
    }

    /// The premises `RUN` and `Run::end_long` rest on, over every scalar from the crate's own
    /// lookups (as `fr6-tools/nf_premises.py` scans them from its tables.rs:
    /// `.superpowers/sdd/fixes/logs/fr6-p2d-nf-premises.log`): no scalar's canonical or
    /// compatibility decomposition holds more than 3 nonstarters, under `RUN`, and 55 combining
    /// classes are nonzero, so a run longer than `RUN` is read at most 1 + 2 x 55 times.
    #[test]
    fn run_premises() {
        let (mut classes, mut most) = ([false; 256], 0);
        for c in scalars() {
            classes[usize::from(canonical_combining_class(c))] = true;
            for form in [Form::Nfc, Form::Nfkc] {
                let mut n = 0;
                decompose(form, c, |d| n += usize::from(canonical_combining_class(d) != 0));
                most = most.max(n);
            }
        }
        let nonzero = classes[1..].iter().filter(|&&c| c).count();
        assert_eq!(nonzero, 55, "nonzero combining classes");
        assert!(most <= 3, "a scalar decomposes to {most} nonstarters, past the scanned 3 (RUN is at least 30)");
    }

    /// Strings built to reach every branch: starters that compose and don't, Hangul syllables and
    /// jamo, two-part vowels, marks of many classes in short runs and in runs past `RUN` (after a
    /// starter, at the start, all composing, none), scalars that decompose to marks alone or to a
    /// starter and marks, and compatibility forms.
    fn samples() -> Vec<String> {
        let pool: Vec<char> = "aeiouAEIOUnNcCzZ ἀωΩ\u{1FAF}\u{1F82}éǖÅ\u{212B}\u{2126}\u{1FEF}\u{1FED}가각\u{1100}\u{1161}\u{11A8}\u{0B47}\u{0B3E}\u{0B57}\u{0B4B}\u{0DD9}\u{0DCA}ﬁ\u{FDFA}\u{2474}\u{FF61}\u{3392}\u{FC5E}\u{0F77}\u{0344}\u{0F73}\u{0F75}\u{0F81}\u{0F71}\u{0F72}\u{0300}\u{0301}\u{0302}\u{0303}\u{0308}\u{0313}\u{0314}\u{0316}\u{0323}\u{0327}\u{0328}\u{0334}\u{0338}\u{0342}\u{0345}\u{05B0}\u{05BC}\u{0E38}\u{302A}\u{302E}\u{3099}\u{1D165}\u{1D16E}\u{093C}".chars().collect();
        let marks: Vec<char> = pool.iter().copied().filter(|&c| canonical_combining_class(c) != 0).collect();
        let mut r = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: usize| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            (r % n as u64) as usize
        };
        let mut out = Vec::new();
        for i in 0..4000 {
            let mut s = String::new();
            for _ in 0..1 + next(40) {
                if next(6) == 0 {
                    // a run of marks drawn from a few classes, often past `RUN`
                    let len = [3, RUN - 1, RUN, RUN + 1, 2 * RUN + 5, 200][next(6)];
                    let (base, few) = (next(marks.len()), 1 + next(4));
                    (0..len).for_each(|_| s.push(marks[(base + next(few)) % marks.len()]));
                } else {
                    s.push(pool[next(pool.len())]);
                }
            }
            if i % 7 == 0 {
                s.insert(0, marks[next(marks.len())]);
            }
            out.push(s);
        }
        out.extend([format!("a{}", "\u{301}".repeat(500)), "\u{344}".repeat(300), "e\u{301}\u{316}\u{334}\u{5B0}\u{345}".repeat(40), "\u{1100}\u{1161}\u{11A8}".repeat(50), format!("o\u{308}\u{304}{}", "\u{323}".repeat(40)), String::new()]);
        out
    }

    #[test]
    fn normalize_is_the_crates() {
        for s in samples() {
            let (mut nfc, mut nfkc) = (String::new(), String::new());
            normalize(Form::Nfc, &s, |c| nfc.push(c));
            normalize(Form::Nfkc, &s, |c| nfkc.push(c));
            let want: String = s.nfc().collect();
            assert_eq!(nfc, want, "NFC of {}", s.escape_unicode());
            assert_eq!(nfkc, s.nfkc().collect::<String>(), "NFKC of {}", s.escape_unicode());
            assert_eq!(is_nfc(&s), unicode_normalization::is_nfc(&s), "is_nfc of {}", s.escape_unicode());
            assert!(is_nfc(&want), "is_nfc of the NFC of {}", s.escape_unicode());
        }
    }

    #[test]
    fn strip_marks_is_the_crates() {
        for s in samples() {
            let mut got = String::new();
            strip_marks_into(s.chars(), &mut got);
            assert_eq!(got, s.nfd().filter(|c| !is_combining_mark(*c)).nfc().collect::<String>(), "{}", s.escape_unicode());
            let mut lower = String::new();
            strip_marks_into(s.chars().flat_map(char::to_lowercase), &mut lower);
            assert_eq!(lower, s.chars().flat_map(char::to_lowercase).nfd().filter(|c| !is_combining_mark(*c)).nfc().collect::<String>(), "{}", s.escape_unicode());
        }
    }
}
