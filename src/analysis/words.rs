//! Word tokenizers with no dictionary: `simple`, `literal`, `regex`, `source_code` and
//! `chinese_compatible` (ParadeDB's, written from their documented behaviour).

use std::ops::Range;
use std::sync::Arc;

/// Maximal runs of alphanumeric characters (`char::is_alphanumeric`).
pub(crate) fn simple(text: &str, mut emit: impl FnMut(&str, Range<usize>)) {
    let mut start = None;
    for (i, c) in text.char_indices() {
        match (start, c.is_alphanumeric()) {
            (None, true) => start = Some(i),
            (Some(s), false) => {
                emit(&text[s..i], s..i);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        emit(&text[s..], s..text.len());
    }
}

/// The whole value as one token (none for an empty value).
pub(crate) fn literal(text: &str, mut emit: impl FnMut(&str, Range<usize>)) {
    if !text.is_empty() {
        emit(text, 0..text.len());
    }
}

/// A `regex=` pattern, compiled; equal when its source is.
#[derive(Clone, Debug)]
pub(crate) struct Pattern {
    pub(crate) source: String,
    pub(crate) re: Arc<regex_automata::meta::Regex>,
}

impl PartialEq for Pattern {
    fn eq(&self, o: &Self) -> bool {
        self.source == o.source
    }
}

impl Eq for Pattern {}

/// Longest pattern accepted, in bytes. The engine (the `regex` crate's) runs in time linear in
/// what it scans; the compiled program's size is capped.
pub(crate) const PATTERN_BYTES: usize = 4096;
/// Each search scans a window of this many bytes, so a value costs at most its length times this
/// whatever the pattern (an unbounded search per match can be quadratic: a pattern like
/// `.*[^A-Z]|[A-Z]` scans to the end of the text for every one-byte match). A match that reaches
/// a window's end is searched again from its start, so only a match longer than a window is cut.
pub(crate) const MATCH_BYTES: usize = 1024;

impl Pattern {
    pub(crate) fn new(source: &str) -> Result<Pattern, String> {
        if source.len() > PATTERN_BYTES {
            return Err(format!("a pattern longer than {PATTERN_BYTES} bytes"));
        }
        let re = crate::regexes::tokenizer(source).map_err(|e| match e.size_limit() {
            Some(_) => "a pattern that compiles too big".to_string(),
            None => format!("not a regular expression: {}", e.to_string().lines().last().unwrap_or("")),
        })?;
        Ok(Pattern { source: source.to_string(), re: Arc::new(re) })
    }
}

/// Every non-overlapping leftmost-first match of the pattern (cut at `MATCH_BYTES`); an empty
/// match is skipped and the scan resumes one character later.
pub(crate) fn regex(text: &str, p: &Pattern, mut emit: impl FnMut(&str, Range<usize>)) {
    let mut at = 0;
    while at <= text.len() {
        let mut end = (at + MATCH_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        // the window keeps the whole text as context for anchors and word boundaries
        let Some(m) = p.re.search(&regex_automata::Input::new(text).range(at..end)) else {
            if end == text.len() {
                break;
            }
            // nothing starts in this window's first half: the next window starts at its middle
            let mut next = (at + MATCH_BYTES / 2).max(at + 1);
            while !text.is_char_boundary(next) {
                next += 1;
            }
            at = next;
            continue;
        };
        if m.is_empty() {
            at = m.start() + text[m.start()..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if m.end() == end && end < text.len() && m.start() > at {
            at = m.start(); // it may go on past the window: search again from where it starts
            continue;
        }
        emit(&text[m.range()], m.range());
        at = m.end();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Upper,
    Lower,
    Digit,
    Other,
}

fn class(c: char) -> Class {
    if c.is_alphabetic() {
        if c.is_uppercase() { Class::Upper } else { Class::Lower }
    } else if c.is_numeric() {
        Class::Digit
    } else {
        Class::Other
    }
}

/// Identifier words: runs of letters and digits, split where the class (upper case, other
/// letters, digits) changes, except that one upper case letter followed by lower case starts a
/// word (`PigCaféFactory2` → `Pig Café Factory 2`, `HTTPServer` → `HTTP Server`).
pub(crate) fn source_code(text: &str, mut emit: impl FnMut(&str, Range<usize>)) {
    // the word being built starts at `start`; `last` is its last character and class; `lone`:
    // the word so far is one upper case letter
    let mut word: Option<(usize, (usize, char, Class), bool)> = None;
    for (i, c) in text.char_indices() {
        let k = class(c);
        word = match word {
            None if k == Class::Other => None,
            None => Some((i, (i, c, k), k == Class::Upper)),
            Some((s, (j, last, lk), lone)) => {
                let end = j + last.len_utf8();
                if k == Class::Other {
                    emit(&text[s..end], s..end);
                    None
                } else if lk == Class::Upper && k == Class::Lower {
                    if !lone {
                        emit(&text[s..j], s..j); // the last upper case letter starts the next word
                        Some((j, (i, c, k), false))
                    } else {
                        Some((s, (i, c, k), false))
                    }
                } else if lk == k {
                    Some((s, (i, c, k), false))
                } else {
                    emit(&text[s..end], s..end);
                    Some((i, (i, c, k), k == Class::Upper))
                }
            }
        };
    }
    if let Some((s, _, _)) = word {
        emit(&text[s..], s..text.len());
    }
}

/// ParadeDB's CJK ranges for `chinese_compatible`.
fn cjk(c: char) -> bool {
    matches!(c, '\u{4500}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{20000}'..='\u{2A6DF}' | '\u{2A700}'..='\u{2CEAF}')
}

/// Each alphanumeric CJK character alone; other alphanumeric runs whole; the rest dropped.
pub(crate) fn chinese_compatible(text: &str, mut emit: impl FnMut(&str, Range<usize>)) {
    let mut start = None;
    for (i, c) in text.char_indices() {
        let (alnum, single) = (c.is_alphanumeric(), c.is_alphanumeric() && cjk(c));
        if let Some(s) = start {
            if !alnum || single {
                emit(&text[s..i], s..i);
                start = None;
            }
        }
        if single {
            emit(&text[i..i + c.len_utf8()], i..i + c.len_utf8());
        } else if alnum && start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        emit(&text[s..], s..text.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// fixes-fr9: a `regex` tokenizer's tokens are the whole matches the `regex` crate finds, groups
    /// or none, over texts shorter than one window (`MATCH_BYTES`), ASCII and past it, where word
    /// boundaries stop the lazy DFA and another engine finds the match: the backtracker for a list of
    /// words, the PikeVM for words of letters with some of two (fixes-fr10).
    #[test]
    fn a_regex_tokenizer_takes_the_regex_crates_whole_matches() {
        let groups = format!(r"{}|\b\w{{5}}\b", "(a)".repeat(500));
        let long = format!(r"\b(?:{}|ก+|é)\b", (0..300).map(|i| format!("w{i}")).collect::<Vec<_>>().join("|"));
        let words = (0..200).map(|i| format!("{}{i}", ["foo", "w", "ab", "naïve"][i % 4])).collect::<Vec<_>>().join("|");
        let letters = ('a'..='z').map(String::from).collect::<Vec<_>>().join("|");
        let (words, letters) = (format!(r"(?i)\b(?:{words}|bar|café|b)\b"), format!(r"(?i)\b(?:{letters}|é|ü|ñ|ø|ch|th){{1,64}}\b"));
        let patterns = [words.as_str(), letters.as_str(), r"\w+", "(a)(b)?", r"\b(\w)(\w*)\b", "(?i)(FOO)|(bar)", r"(\d{4})-(\d{2})", "[^ ]+", r"\b\w+\b", r"é+|(b)|\p{Thai}+", groups.as_str(), long.as_str()];
        let texts = ["", "a", "foo bar baz", "ab a abb é éé b", "2026-12-23 w17 w299 w300", "ก กก กกกกก ภาษา", "naïve café wörd, straße; w12é", "aéa bก_1 --ก-- é"];
        for pattern in patterns {
            let ours = Pattern::new(pattern).unwrap();
            let theirs = regex::Regex::new(pattern).unwrap();
            for text in texts.iter().map(|t| t.to_string()).chain(texts.iter().map(|t| format!("{t} ").repeat(12))) {
                let mut got = Vec::new();
                regex(&text, &ours, |t, r| got.push((t.to_string(), r)));
                let want: Vec<(String, Range<usize>)> = theirs.find_iter(&text).filter(|m| !m.is_empty()).map(|m| (m.as_str().to_string(), m.range())).collect();
                assert_eq!(got, want, "{pattern:.30} on {text:.60?}");
            }
        }
    }
}
