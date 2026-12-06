//! Query-time synonyms: Solr-format rules applied to a query's words, giving TINQL that ORs each
//! matched run's alternatives (the analysis spec's "Synonyms"). No Postgres concepts here; the
//! host passes the field's search analyzer and whether the field has positions.

use std::collections::HashMap;
use std::io;
use std::ops::Range;

use crate::{Analyzer, Diagnostic};

/// How the runs of the words combine: `All` (juxtaposed, AND) or `Any` (one `[...]`, OR).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SynonymMode {
    All,
    Any,
}

/// Most comma-separated terms on one side of a rule (ParadeDB's limit), and `max_alternatives`'s
/// range.
const SIDE_TERMS: usize = 256;
const MAX_ALTERNATIVES: std::ops::RangeInclusive<usize> = 1..=4096;

fn error(id: &'static str, construct: String, values: Vec<(&'static str, String)>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, Diagnostic::Refused { id, construct, span: None, values })
}

/// One parsed rule: an equivalence group (`a, b, c`) or a directed rule (`x, y => p, q r`). Each
/// term is its text after unescaping and trimming.
#[derive(Debug, PartialEq)]
enum Rule {
    Same(Vec<String>),
    To(Vec<String>, Vec<String>),
}

/// A rule's terms, one side: split on unescaped commas, `\x` read as `x`, each term trimmed and
/// non-empty. `base` is the side's offset in the rule text, for errors.
fn side(text: &str, base: usize, rule: usize) -> io::Result<Vec<String>> {
    let bad = |at: usize, why: &str| {
        error(
            "synonym-rule-invalid",
            format!("synonym rule {rule} doesn't parse at byte {at}: {why}; expected `a, b, c` or `x, y => p, q r` (`\\,` for a comma in a term)"),
            vec![("rule", rule.to_string()), ("offset", at.to_string())],
        )
    };
    let (mut terms, mut term, mut start) = (Vec::new(), String::new(), base);
    let mut chars = text.char_indices();
    let finish = |term: &mut String, start: usize, terms: &mut Vec<String>| -> io::Result<()> {
        let t = term.trim();
        if t.is_empty() {
            return Err(bad(start, "an empty term"));
        }
        terms.push(t.to_string());
        term.clear();
        if terms.len() > SIDE_TERMS {
            return Err(bad(start, "more than 256 terms on one side"));
        }
        Ok(())
    };
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some((_, e)) => term.push(e),
                None => return Err(bad(base + i, "a backslash at the end")),
            },
            ',' => {
                finish(&mut term, start, &mut terms)?;
                start = base + i + 1;
            }
            c => term.push(c),
        }
    }
    finish(&mut term, start, &mut terms)?;
    Ok(terms)
}

/// The rule on one line (`None` for a blank line or a `#` comment). `rule` numbers rules from 1,
/// as SQL arrays count.
fn parse_line(line: &str, base: usize, rule: usize) -> io::Result<Option<Rule>> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return Ok(None);
    }
    // `=>` outside an escape splits a directed rule
    let (mut arrow, mut escaped) = (None, false);
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if line[i..].starts_with("=>") {
            if arrow.is_some() {
                return Err(error(
                    "synonym-rule-invalid",
                    format!("synonym rule {rule} doesn't parse at byte {}: a second `=>`", base + i),
                    vec![("rule", rule.to_string()), ("offset", (base + i).to_string())],
                ));
            }
            arrow = Some(i);
        }
    }
    Ok(Some(match arrow {
        None => Rule::Same(side(line, base, rule)?),
        Some(i) => Rule::To(side(&line[..i], base, rule)?, side(&line[i + 2..], base + i + 2, rule)?),
    }))
}

/// Every rule in `text`, one per line.
fn parse(text: &str, rule: usize) -> io::Result<Vec<Rule>> {
    let mut out = Vec::new();
    let mut at = 0;
    for line in text.split('\n') {
        out.extend(parse_line(line, at, rule)?);
        at += line.len() + 1;
    }
    Ok(out)
}

/// Whether `rule` parses (no analyzer needed): for a CHECK constraint on a table of rules.
pub fn check_synonym_rule(rule: &str) -> io::Result<()> {
    parse(rule, 1).map(drop)
}

/// What one left side's rules give: their distinct alternatives in rule order (at most
/// `MAX_ALTERNATIVES`'s end plus one, past which `overflow` is set: no call could take them), and
/// whether a rule lists the typed words.
#[derive(Default)]
struct Entry {
    alts: Vec<Alt>,
    seen: std::collections::HashSet<Vec<String>>,
    lists: bool,
    overflow: bool,
}

impl Entry {
    fn add(&mut self, alt: &Alt) {
        if self.seen.contains(&alt.terms) {
            return;
        }
        if self.alts.len() > *MAX_ALTERNATIVES.end() {
            self.overflow = true;
            return;
        }
        self.seen.insert(alt.terms.clone());
        self.alts.push(alt.clone());
    }
}

/// A term or the typed words as the analyzer sees them, and the text it came from.
#[derive(Clone)]
struct Alt {
    terms: Vec<String>,
    text: String,
}

/// `text`'s terms under `a`, or the reason a rule can't use it.
fn analyze(a: &Analyzer, without_stop: &Analyzer, text: &str, rule: usize) -> io::Result<Alt> {
    let terms = a.terms(text);
    let all = without_stop.terms(text);
    if terms.len() < all.len() || terms.is_empty() {
        let why = if all.is_empty() { "it has no word the analyzer keeps" } else { "the field's search analyzer drops a word of it (a stopword)" };
        return Err(error(
            "synonym-rule-invalid",
            format!("synonym rule {rule} uses {text:?}, but {why}: remove that word from the rule, or use a field whose search analyzer keeps it"),
            vec![("rule", rule.to_string()), ("word", text.to_string())],
        ));
    }
    Ok(Alt { terms, text: text.to_string() })
}

/// TINQL for `words` with synonyms from `rules` (`None` entries are skipped), as
/// `bitbm25.expand_synonyms` returns it:
///
/// - every rule side and `words` are analyzed with `analyzer` (the field's search analyzer);
/// - at each word, the longest left side matching the words there wins, and every rule of that
///   length contributes (an equivalence group all its members, a directed rule its right side);
///   a length whose contributions are only the typed words is skipped for the next shorter one;
///   the typed words stay when a contributing rule lists them; rules don't chain;
/// - a matched run becomes `[alt ...]`, each alternative a quoted phrase of its original text,
///   deduplicated by analyzed form (the typed words first, then rule order) and sorted by it;
///   an unmatched word becomes a quoted phrase of itself, and a stopword is dropped;
/// - `All` juxtaposes the runs (AND), `Any` wraps them in one `[...]` (OR).
///
/// `interrupt` is asked every 4,096 steps (a rule loaded, a left-side length tried at a word);
/// when it says true the call fails with `interrupted`.
pub fn expand_synonyms(
    analyzer: &Analyzer,
    positions: bool,
    words: &str,
    rules: &[Option<&str>],
    mode: SynonymMode,
    max_alternatives: usize,
    interrupt: &dyn Fn() -> bool,
) -> io::Result<String> {
    let mut steps = 0u32;
    let mut stop = || {
        steps = steps.wrapping_add(1);
        steps % 4096 == 0 && interrupt()
    };
    let argument = |why: String, values: Vec<(&'static str, String)>| error("synonym-argument-invalid", why, values);
    if !MAX_ALTERNATIVES.contains(&max_alternatives) {
        return Err(argument(format!("max_alternatives is {max_alternatives}; it must be 1 to 4096"), vec![("max_alternatives", max_alternatives.to_string())]));
    }
    if analyzer.stacks() {
        return Err(argument(
            format!("the field's search analyzer ({analyzer}) puts several tokens at one position, where synonym runs are undefined: use a field whose search analyzer doesn't (for an autocomplete field, set search_tokenizer)"),
            vec![("analyzer", analyzer.to_string())],
        ));
    }
    let without_stop = analyzer.without_stop();
    // each left side's analyzed terms: what its rules give (distinct, in rule order), and whether
    // they list the typed words
    let mut by_left: HashMap<Vec<String>, Entry> = HashMap::new();
    let mut lengths: Vec<usize> = Vec::new(); // every left side's length
    for (i, text) in rules.iter().enumerate() {
        let Some(text) = text else { continue };
        for rule in parse(text, i + 1)? {
            if stop() {
                return Err(crate::interrupted());
            }
            let n = i + 1;
            let (lefts, rights, same) = match rule {
                Rule::Same(terms) => (terms.clone(), terms, true),
                Rule::To(lefts, rights) => (lefts, rights, false),
            };
            let lefts: Vec<Alt> = lefts.iter().map(|t| analyze(analyzer, &without_stop, t, n)).collect::<io::Result<_>>()?;
            let rights: Vec<Alt> = rights.iter().map(|t| analyze(analyzer, &without_stop, t, n)).collect::<io::Result<_>>()?;
            for left in lefts {
                if left.terms.len() > SIDE_TERMS {
                    return Err(error(
                        "synonym-rule-invalid",
                        format!("synonym rule {n}'s left side {:?} has {} words; a left side may have at most {SIDE_TERMS}", left.text, left.terms.len()),
                        vec![("rule", n.to_string()), ("word", left.text.clone())],
                    ));
                }
                lengths.push(left.terms.len());
                let lists = same || rights.iter().any(|r| r.terms == left.terms);
                let entry = by_left.entry(left.terms).or_default();
                for r in &rights {
                    entry.add(r);
                }
                entry.lists |= lists;
            }
        }
    }
    lengths.sort_unstable_by(|a, b| b.cmp(a));
    lengths.dedup();
    let (mut terms, mut tokens): (Vec<String>, Vec<Range<usize>>) = (Vec::new(), Vec::new());
    analyzer.for_each_token(words, |t, r, _| {
        terms.push(t.to_string());
        tokens.push(r);
    });
    let mut runs: Vec<String> = Vec::new();
    // unmatched tokens with nothing but non-space between them (`wi-fi`, `東京`) are one quoted
    // word, which TINQL reads as a phrase, as it reads the typed word
    let mut word: Option<Range<usize>> = None;
    let flush = |word: &mut Option<Range<usize>>, runs: &mut Vec<String>| {
        if let Some(w) = word.take() {
            runs.push(quote(&words[w]));
        }
    };
    let mut at = 0;
    while at < tokens.len() {
        if stop() {
            return Err(crate::interrupted());
        }
        let mut matched = None;
        // only the lengths some left side has, longest first; looked up by slice, nothing cloned
        for &len in lengths.iter().filter(|&&len| len <= tokens.len() - at) {
            if stop() {
                return Err(crate::interrupted());
            }
            let Some(entry) = by_left.get(&terms[at..at + len]) else { continue };
            let typed = Alt { terms: terms[at..at + len].to_vec(), text: words[tokens[at].start..tokens[at + len - 1].end].to_string() };
            // the typed words first (their text wins), then the rules' distinct alternatives
            let in_rules = entry.seen.contains(&typed.terms);
            let n = entry.alts.len() + (entry.lists && !in_rules) as usize;
            if n == 1 && in_rules {
                continue; // only the typed words: a no-op, try a shorter match
            }
            if entry.overflow || n > max_alternatives {
                let needed = if entry.overflow { format!("more than {}", MAX_ALTERNATIVES.end()) } else { n.to_string() };
                let hint = if entry.overflow {
                    "no max_alternatives allows that many: split the rules".to_string()
                } else {
                    format!("call again with max_alternatives => {n}")
                };
                return Err(error(
                    "synonym-too-many-alternatives",
                    format!("{:?} has {needed} synonym alternatives, more than max_alternatives ({max_alternatives}): {hint}", typed.text),
                    vec![("run", typed.text), ("needed", needed), ("max_alternatives", max_alternatives.to_string())],
                ));
            }
            let mut union: Vec<Alt> = Vec::with_capacity(n);
            if entry.lists {
                union.push(typed.clone());
            }
            union.extend(entry.alts.iter().filter(|a| !entry.lists || a.terms != typed.terms).cloned());
            matched = Some((len, typed.text, union));
            break;
        }
        let Some((len, _, mut union)) = matched else {
            let r = tokens[at].clone();
            if !r.is_empty() {
                match &mut word {
                    Some(w) if w.end <= r.start && !words[w.end..r.start].contains(char::is_whitespace) => w.end = r.end,
                    _ => {
                        flush(&mut word, &mut runs);
                        word = Some(r);
                    }
                }
            }
            at += 1;
            continue;
        };
        flush(&mut word, &mut runs);
        if !positions {
            if let Some(alt) = union.iter().find(|a| a.terms.len() > 1) {
                return Err(argument(
                    format!("the synonym alternative {:?} has several words, and the field has no positions to match it as a phrase: index the field with positions", alt.text),
                    vec![("alternative", alt.text.clone())],
                ));
            }
        }
        union.sort_by(|a, b| a.terms.cmp(&b.terms));
        let alts: Vec<String> = union.iter().map(|a| quote(&a.text)).collect();
        runs.push(format!("[{}]", alts.join(" ")));
        at += len;
    }
    flush(&mut word, &mut runs);
    Ok(match mode {
        SynonymMode::All => runs.join(" "),
        // no run: the empty query, as `All` gives (`[]` is a TINQL error)
        SynonymMode::Any if runs.is_empty() => String::new(),
        SynonymMode::Any => format!("[{}]", runs.join(" ")),
    })
}

/// `text` as a quoted TINQL phrase, `" \ _ [ ]` escaped.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '_' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}
