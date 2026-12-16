//! TINQL, TIN's query language (`Query::parse_tin_field`, `Query::parse_tin_leaf`): every construct,
//! boosts (`^N`, negative too), a whole query's constant score (`(q)^=c`) and `AT LEAST n[%] OF`
//! included (piece 3, query shape).
//!
//! Text is lexed into tokens with their byte spans, parsed by recursive descent into a syntax tree
//! (the grammar of `docs/superpowers/specs/2026-12-03-query-language-design.md`, "Syntax"), then
//! lowered against the field's analyzers into a `Query`: booleans as before, positional constructs
//! as `Query::Span`, patterns, ranges, `MATCHES` and `*` inside `Query::Unscored`. Every error
//! carries a stable id and the span of the query text it is about.

use std::io;
use std::ops::Range;

pub(crate) mod outline;

use crate::span::{PosFilter, Span};
use crate::{Analyzer, Diagnostic, PositionGaps, Query, TextValue, Weighting};

/// Deepest nesting of parentheses, lists, phrase slots and proximity chains: deeper is refused
/// rather than risk the stack.
const MAX_DEPTH: usize = 60;

/// The largest boost factor either way (TIN's range is 0 to 10000; negative ones are ParadeDB's).
const MAX_BOOST: f32 = 10_000.0;

/// Options a host passes with TINQL text (`Query::parse_tin_field`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TinqlOptions {
    /// Fuzzy terms count a swap of neighbours as one edit (ParadeDB's `transposition_cost_one`)
    /// rather than two (TIN's).
    pub fuzzy_transpositions: bool,
    /// The longest term the field's index analyzer keeps, in bytes (its `maxtoken=` setting), if it
    /// cuts longer ones: a pattern literal longer than this can match no stored term whole.
    pub index_max_token: Option<usize>,
    /// Whether the field stores positions: without them, tokens at one position (a stacking
    /// analyzer's) are the AND of their terms; with them, they must share a position.
    pub positions: bool,
}

impl TinqlOptions {
    /// The options a field's settings imply: its index analyzer's longest term and its positions
    /// flag (fuzzy transpositions off, TIN's).
    pub fn for_field(field: &crate::FieldSpec) -> TinqlOptions {
        TinqlOptions { fuzzy_transpositions: false, index_max_token: field.analyzer.max_token(), positions: field.positions }
    }
}

fn err(id: &'static str, msg: impl Into<String>, span: Range<usize>) -> io::Error {
    crate::refused(io::ErrorKind::InvalidInput, id, msg, Some(span))
}

fn syntax(msg: impl Into<String>, span: Range<usize>) -> io::Error {
    err("tinql-syntax-error", msg, span)
}

#[allow(dead_code)] // no construct is refused so since query shape; kept for the next one
fn unsupported(what: &str, span: Range<usize>) -> io::Error {
    err("tinql-unsupported-construct", format!("{what} not supported in this version (piece 3, scoring controls, adds it)"), span)
}

/// TINQL for a field: `^=c` is refused anywhere (`tinql-constant-not-whole-query`).
pub(crate) fn parse(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<Query> {
    parse_with(analyzer, gaps, text, opts, false).map(|(q, _)| q)
}

/// TINQL for one leaf: a `(q)^=c` around the whole text scores the leaf `c` (its weighting).
pub(crate) fn parse_leaf(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<(Query, Weighting)> {
    parse_with(analyzer, gaps, text, opts, true)
}

fn parse_with(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions, leaf: bool) -> io::Result<(Query, Weighting)> {
    let toks = Lexer { text, at: 0, depth: 0 }.tokens(false)?;
    let mut p = Parser { toks, at: 0, end: text.len(), depth: 0 };
    let ast = if p.toks.is_empty() { None } else { Some(p.or(true)?) };
    if let Some(t) = p.toks.get(p.at) {
        return Err(syntax(format!("unexpected {} in query", t.what()), t.span.clone()));
    }
    // a constant around the whole text (parentheses add no node) is the leaf's weighting
    let (ast, weighting) = match ast {
        Some(Ast::Constant { inner, c, .. }) if leaf => (Some(*inner), Weighting::Constant(c)),
        a => (a, Weighting::Bm25),
    };
    let low = Lower { search: analyzer, literal: Default::default(), gaps, opts, patterns: Default::default() };
    let q = match ast {
        None => Query::Or(vec![]),
        Some(ast) => low.boolean(&ast)?.unwrap_or(Query::Or(vec![])),
    };
    if let Err(e) = q.check() {
        q.dispose(); // a tree too deep to check is too deep to drop by recursion
        return Err(e);
    }
    Ok((q, weighting))
}

/// Most span combinations one `AT LEAST` inside a span may lower to.
const MAX_AT_LEAST_COMBINATIONS: u64 = 64;

/// The kids an `AT LEAST` needs: n for `Count(n)`; ceil(p · len / 100) for `Percent(p)`.
fn at_least_min(t: Threshold, len: usize) -> u64 {
    match t {
        Threshold::Count(n) => n as u64,
        Threshold::Percent(p) => (p as u64 * len as u64).div_ceil(100),
    }
}

/// C(n, k), saturating at `u128::MAX` (only past 10^30 for any list a query text can hold).
fn binomial(n: u64, k: u64) -> u128 {
    let k = k.min(n - k);
    let mut c: u128 = 1;
    for i in 0..k {
        c = match c.checked_mul((n - i) as u128) {
            Some(x) => x / (i as u128 + 1),
            None => return u128::MAX,
        };
    }
    c
}

/// `s` with `f` applied to every slot's query and every `AllAt` member.
fn map_slots(s: Span, f: &dyn Fn(Query) -> Query) -> Span {
    let m = |k: Box<Span>| Box::new(map_slots(*k, f));
    let all = |ks: Vec<Span>| ks.into_iter().map(|k| map_slots(k, f)).collect();
    match s {
        Span::Slot(q) => Span::Slot(f(q)),
        Span::AllAt(qs) => Span::AllAt(qs.into_iter().map(f).collect()),
        Span::Whole | Span::Empty => s,
        Span::Or(ks) => Span::Or(all(ks)),
        Span::Ordered(ks) => Span::Ordered(all(ks)),
        Span::Unordered(ks) => Span::Unordered(all(ks)),
        Span::Gaps { lo, hi, inner } => Span::Gaps { lo, hi, inner: m(inner) },
        Span::MaxWidth(n, k) => Span::MaxWidth(n, m(k)),
        Span::Window(w, k) => Span::Window(w, m(k)),
        Span::Containing(a, b) => Span::Containing(m(a), m(b)),
        Span::ContainedBy(a, b) => Span::ContainedBy(m(a), m(b)),
        Span::NotContaining(a, b) => Span::NotContaining(m(a), m(b)),
        Span::NotContainedBy(a, b) => Span::NotContainedBy(m(a), m(b)),
        Span::Overlapping(a, b) => Span::Overlapping(m(a), m(b)),
        Span::NonOverlapping(a, b) => Span::NonOverlapping(m(a), m(b)),
        Span::Before(a, b) => Span::Before(m(a), m(b)),
        Span::After(a, b) => Span::After(m(a), m(b)),
    }
}

/// `s` with every slot's query (and `AllAt` member) boosted by `w` (ruling 8): a boost on a span
/// operand weighs each of its slots, as the additive rule weighs a boost over a phrase.
fn boost_slots(s: Span, w: f32) -> Span {
    map_slots(s, &|q| Query::Boost(Box::new(q), w))
}

/// `s` with every slot's query (and `AllAt` member) unscored, `src` the item it copies (ruling 9).
fn unscored_slots(s: Span, src: Range<usize>) -> Span {
    map_slots(s, &|q| Query::Unscored { inner: Box::new(q), src: Some(src.clone()) })
}

// ---------------------------------------------------------------------------------------------
// Lexing

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kw {
    And,
    Or,
    Not,
    To,
    In,
    Within,
    Then,
    Near,
    All,
    At,
    Matches,
    Contains,
    Encloses,
    Enclosed,
    Overlapping,
    Before,
    After,
}

const RESERVED: [(&str, Kw); 17] = [
    ("AND", Kw::And),
    ("OR", Kw::Or),
    ("NOT", Kw::Not),
    ("TO", Kw::To),
    ("IN", Kw::In),
    ("WITHIN", Kw::Within),
    ("THEN", Kw::Then),
    ("NEAR", Kw::Near),
    ("ALL", Kw::All),
    ("AT", Kw::At),
    ("MATCHES", Kw::Matches),
    ("CONTAINS", Kw::Contains),
    ("ENCLOSES", Kw::Encloses),
    ("ENCLOSED", Kw::Enclosed),
    ("OVERLAPPING", Kw::Overlapping),
    ("BEFORE", Kw::Before),
    ("AFTER", Kw::After),
];

/// A word outside phrases: its text with `\*` and `\?` resolved, where its unescaped wildcards
/// are in that text, and a fuzzy suffix `~N` or `~P:N` as (locked prefix, distance).
#[derive(Clone, Debug, PartialEq)]
struct Word {
    text: String,
    wild: Vec<usize>,
    fuzzy: Option<(u32, u32)>,
    /// As written, where escapes make it differ from `text` (`raw()` reads it).
    raw: Option<String>,
}

impl Word {
    /// The word as written (keywords and numbers are read from it).
    fn raw(&self) -> &str {
        self.raw.as_deref().unwrap_or(&self.text)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum PPart {
    /// Words, each with its text (escapes resolved) and span.
    Words(Vec<(String, Range<usize>)>),
    /// `_`s: that many positions.
    Gap(u32),
    /// `[...]`: its tokens, lexed as a list's.
    Slot(Vec<Tok>, Range<usize>),
    /// A slot's items, parsed (at the depth the phrase stands at).
    Items(Vec<Ast>),
}

#[derive(Clone, Debug, PartialEq)]
enum T {
    Open,
    Close,
    LBr,
    RBr,
    Comma, // a separator comma in a list
    /// `^N` or `^=c` touching what it boosts: the factor, whether it is a constant score, and the
    /// number as written.
    Boost { factor: f32, constant: bool, text: String },
    Kw(Kw),
    Prox { then: bool, n: u32 },
    Word(Word),
    Star, // a lone unescaped `*`
    Phrase { parts: Vec<PPart>, slop: Option<u32> },
    Regex(String),
}

#[derive(Clone, Debug, PartialEq)]
struct Tok {
    t: T,
    span: Range<usize>,
}

impl Tok {
    fn what(&self) -> String {
        match &self.t {
            T::Open => "'('".into(),
            T::Close => "')'".into(),
            T::LBr => "'['".into(),
            T::RBr => "']'".into(),
            T::Comma => "','".into(),
            T::Boost { constant: false, text, .. } => format!("'^{text}'"),
            T::Boost { constant: true, text, .. } => format!("'^={text}'"),
            T::Kw(k) => RESERVED.iter().find(|r| r.1 == *k).map_or("keyword", |r| r.0).into(),
            T::Prox { then: true, n } => format!("THEN/{n}"),
            T::Prox { then: false, n } => format!("NEAR/{n}"),
            T::Word(w) => format!("{:?}", w.raw()),
            T::Star => "'*'".into(),
            T::Phrase { .. } => "a phrase".into(),
            T::Regex(_) => "a regex".into(),
        }
    }
}

/// Characters that end a word outside phrases.
fn breaks(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '"' | '~' | '^')
}

/// A u32 from ASCII digits.
fn number(s: &str, span: Range<usize>) -> io::Result<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(syntax(format!("expected a number, found {s:?}"), span));
    }
    s.parse().map_err(|_| err("tinql-number-out-of-range", format!("{s} is past the largest number, {}", u32::MAX), span))
}

struct Lexer<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

impl Lexer<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.at..].chars().next()
    }

    fn peek2(&self) -> Option<char> {
        self.text[self.at..].chars().nth(1)
    }

    fn bump(&mut self) -> char {
        let c = self.peek().expect("a character");
        self.at += c.len_utf8();
        c
    }

    /// Tokens up to the end of the text, or (`slot`) up to the `]` closing a phrase slot, which
    /// is consumed. Inside a slot the text is lexed as a list's items.
    fn tokens(&mut self, slot: bool) -> io::Result<Vec<Tok>> {
        let mut out: Vec<Tok> = Vec::new();
        // open brackets: true for `[`, false for `(`; a slot starts inside a list
        let mut stack: Vec<bool> = if slot { vec![true] } else { Vec::new() };
        loop {
            while self.peek().is_some_and(char::is_whitespace) {
                self.bump();
            }
            let start = self.at;
            let Some(c) = self.peek() else {
                if slot {
                    return Err(syntax("unbalanced '[' in a phrase", start..start));
                }
                return Ok(out);
            };
            let one = |t: T| Tok { t, span: start..start + c.len_utf8() };
            match c {
                '(' => {
                    self.bump();
                    stack.push(false);
                    out.push(one(T::Open));
                }
                ')' => {
                    self.bump();
                    stack.pop();
                    out.push(one(T::Close));
                }
                '[' => {
                    self.bump();
                    stack.push(true);
                    out.push(one(T::LBr));
                }
                ']' => {
                    self.bump();
                    stack.pop();
                    if slot && stack.is_empty() {
                        return Ok(out);
                    }
                    out.push(one(T::RBr));
                }
                '"' if slot => return Err(syntax("a phrase slot can't hold a phrase", start..start + 1)),
                '"' => out.push(self.phrase()?),
                '~' => return Err(syntax("'~' must follow a term or a phrase directly", start..start + 1)),
                '^' => {
                    // only where it touches what it boosts: a word, `*`, `)`, `]` or a phrase
                    let touches = out.last().is_some_and(|t| t.span.end == start && matches!(t.t, T::Word(_) | T::Star | T::Close | T::RBr | T::Phrase { .. }));
                    if !touches {
                        return Err(syntax("'^' (a boost) must touch the term, phrase, list or parentheses it boosts", start..start + 1));
                    }
                    out.push(self.boost(start, stack.last() == Some(&true))?);
                }
                ',' if stack.last() == Some(&true) => {
                    self.bump();
                    out.push(one(T::Comma));
                }
                _ => {
                    let list = stack.last() == Some(&true);
                    let tok = self.word(list, slot)?;
                    let matches = matches!(tok.t, T::Kw(Kw::Matches));
                    out.push(tok);
                    if matches {
                        out.push(self.regex()?);
                    }
                    continue;
                }
            }
        }
    }

    /// A boost at `start`: `^` or `^=`, then `-?digits(.digits)?([eE][+-]?digits)?` touching it,
    /// read as `f32` (round to nearest), finite and at most `MAX_BOOST` either way. What follows
    /// must end the operand (a space, `)`, `]`, a list's comma, or the end).
    fn boost(&mut self, start: usize, list: bool) -> io::Result<Tok> {
        self.at = start + 1;
        let constant = self.peek() == Some('=');
        self.at += constant as usize;
        let from = self.at;
        let rest = &self.text[from..];
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        let minus = rest.starts_with('-') as usize;
        let mut n = digits(&rest[minus..]);
        if n > 0 {
            n += minus;
            if rest[n..].starts_with('.') && digits(&rest[n + 1..]) > 0 {
                n += 1 + digits(&rest[n + 1..]);
            }
            if rest[n..].starts_with(['e', 'E']) {
                let sign = rest[n + 1..].starts_with(['+', '-']) as usize;
                let d = digits(&rest[n + 1 + sign..]);
                if d > 0 {
                    n += 1 + sign + d;
                }
            }
        }
        if n == 0 {
            return Err(syntax("'^' must be followed by a number with no space: ^2, ^0.5, ^-1, or ^=c for a constant score", start..from));
        }
        self.at = from + n;
        let span = start..self.at;
        if self.peek().is_some_and(|c| !c.is_whitespace() && !matches!(c, ')' | ']') && !(c == ',' && list)) {
            return Err(syntax("a boost ends its operand: put a space or an operator after it", span.start..self.at + 1));
        }
        let text = rest[..n].to_string();
        let factor: f32 = text.parse().expect("a number by the grammar above");
        if !factor.is_finite() || factor.abs() > MAX_BOOST {
            let e = Diagnostic::Refused { id: "tinql-boost-out-of-range", construct: format!("a boost must be finite and between -10000 and 10000, not {text}"), span: Some(span), values: vec![("factor", text)] };
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
        }
        Ok(Tok { t: T::Boost { factor, constant, text }, span })
    }

    /// A word, keyword, `THEN/N`, `NEAR/N` or lone `*`, with any fuzzy suffix.
    fn word(&mut self, list: bool, slot: bool) -> io::Result<Tok> {
        let (start, all) = (self.at, self.text);
        // the text with `\*` and `\?` resolved: None while it is the text as written (a keyword,
        // read from the text, then costs no copy)
        let (mut resolved, mut wild): (Option<String>, Vec<usize>) = (None, Vec::new());
        while let Some(c) = self.peek() {
            if breaks(c) {
                break;
            }
            if c == ',' && list {
                // a comma between two digits is part of a number; else it separates items
                let before = self.text[..self.at].chars().next_back().is_some_and(|b| b.is_ascii_digit());
                let after = self.peek2().is_some_and(|a| a.is_ascii_digit());
                if !(before && after && self.at > start) {
                    break;
                }
            }
            let at = self.at;
            self.bump();
            match c {
                '\\' if matches!(self.peek(), Some('*' | '?')) => {
                    let t = resolved.get_or_insert_with(|| all[start..at].to_string());
                    t.push(self.bump());
                }
                '\\' if slot && self.peek() == Some('"') => return Err(syntax("a phrase slot can't hold a quote", self.at - 1..self.at + 1)),
                '*' | '?' => {
                    wild.push(resolved.as_ref().map_or(at - start, String::len));
                    if let Some(t) = &mut resolved {
                        t.push(c);
                    }
                }
                c => {
                    if let Some(t) = &mut resolved {
                        t.push(c);
                    }
                }
            }
        }
        let raw = &all[start..self.at];
        let span = start..self.at;
        if raw == "*" {
            return Ok(Tok { t: T::Star, span });
        }
        // keywords end at `/` or `\`: `THEN/3` and `NEAR/3` are single tokens
        for (prefix, then) in [("THEN/", true), ("NEAR/", false)] {
            if let Some(n) = raw.strip_prefix(prefix) {
                return Ok(Tok { t: T::Prox { then, n: number(n, span.clone())? }, span });
            }
        }
        if let Some(&(name, kw)) = RESERVED.iter().find(|(name, _)| raw == *name || raw.strip_prefix(name).is_some_and(|r| r.starts_with(['/', '\\']))) {
            if raw != name {
                self.at = start + name.len(); // the rest is lexed again, as a word of its own
            }
            if self.peek() == Some('~') {
                return Err(syntax(format!("{name} is a keyword: quote it to search for it"), start..start + name.len()));
            }
            return Ok(Tok { t: T::Kw(kw), span: start..start + name.len() });
        }
        if raw.is_empty() {
            return Err(syntax(format!("unexpected {:?}", self.peek().unwrap_or(' ')), start..start + 1));
        }
        let mut fuzzy = None;
        if self.peek() == Some('~') {
            let tilde = self.at;
            self.bump();
            let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
            let a = digits(&self.text[self.at..]);
            if a == 0 {
                return Err(syntax("a fuzzy term needs a distance: word~N or word~P:N", tilde..self.at));
            }
            let first = number(&self.text[self.at..self.at + a], self.at..self.at + a)?;
            self.at += a;
            fuzzy = Some((1, first));
            if self.peek() == Some(':') && self.peek2().is_some_and(|c| c.is_ascii_digit()) {
                self.bump();
                let b = digits(&self.text[self.at..]);
                let second = number(&self.text[self.at..self.at + b], self.at..self.at + b)?;
                self.at += b;
                fuzzy = Some((first, second));
            }
            if self.peek().is_some_and(|c| !breaks(c) && c != ',') {
                return Err(syntax("a fuzzy suffix ends the word", tilde..self.at));
            }
        }
        let (text, raw) = match resolved {
            Some(text) => (text, Some(raw.to_string())),
            None => (raw.to_string(), None),
        };
        Ok(Tok { t: T::Word(Word { text, wild, fuzzy, raw }), span: start..self.at })
    }

    /// `MATCHES`'s regex: to the next unescaped whitespace, or an unescaped `)` or `]` that
    /// closes nothing opened inside it. `\ ` is a space; other escapes pass to the regex.
    fn regex(&mut self) -> io::Result<Tok> {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
        let start = self.at;
        let (mut re, mut groups, mut class) = (String::new(), 0usize, 0usize);
        while let Some(c) = self.peek() {
            match c {
                c if c.is_whitespace() => break,
                ')' if class == 0 && groups == 0 => break,
                ']' if class == 0 => break,
                _ => {}
            }
            self.bump();
            match c {
                '\\' => match self.peek() {
                    Some(' ') => {
                        self.bump();
                        re.push(' ');
                    }
                    Some(n) => {
                        self.bump();
                        re.push('\\');
                        re.push(n);
                    }
                    None => re.push('\\'),
                },
                '(' if class == 0 => {
                    groups += 1;
                    re.push(c);
                }
                ')' if class == 0 => {
                    groups -= 1;
                    re.push(c);
                }
                '[' => {
                    class += 1;
                    re.push(c);
                }
                ']' => {
                    class -= 1;
                    re.push(c);
                }
                c => re.push(c),
            }
        }
        if re.is_empty() {
            return Err(syntax("MATCHES needs a regex after it", start..start));
        }
        Ok(Tok { t: T::Regex(re), span: start..self.at })
    }

    /// A phrase: from its `"` to the closing one, with a touching `~N`.
    fn phrase(&mut self) -> io::Result<Tok> {
        let start = self.at;
        self.bump(); // the opening quote
        let mut parts: Vec<PPart> = Vec::new();
        let mut words: Vec<(String, Range<usize>)> = Vec::new();
        let mut word: Option<(String, usize, bool)> = None; // text, start, holds only unescaped `_`s
        let end_word = |word: &mut Option<(String, usize, bool)>, words: &mut Vec<(String, Range<usize>)>, parts: &mut Vec<PPart>, at: usize| {
            if let Some((w, from, gap)) = word.take() {
                if gap {
                    if !words.is_empty() {
                        parts.push(PPart::Words(std::mem::take(words)));
                    }
                    parts.push(PPart::Gap(u32::try_from(w.len()).unwrap_or(u32::MAX)));
                } else {
                    words.push((w, from..at));
                }
            }
        };
        loop {
            let at = self.at;
            let Some(c) = self.peek() else {
                return Err(syntax("unbalanced '\"' in query", start..start + 1));
            };
            match c {
                '"' => {
                    end_word(&mut word, &mut words, &mut parts, at);
                    self.bump();
                    break;
                }
                c if c.is_whitespace() => {
                    end_word(&mut word, &mut words, &mut parts, at);
                    self.bump();
                }
                '[' => {
                    end_word(&mut word, &mut words, &mut parts, at);
                    if !words.is_empty() {
                        parts.push(PPart::Words(std::mem::take(&mut words)));
                    }
                    self.bump();
                    self.depth += 1;
                    if self.depth > MAX_DEPTH {
                        return Err(err("query-too-deep", format!("query nested deeper than {MAX_DEPTH}"), at..at + 1));
                    }
                    let toks = self.tokens(true)?;
                    self.depth -= 1;
                    if toks.iter().all(|t| t.t == T::Comma) {
                        return Err(err("tinql-empty", "empty [ ] in a phrase: put a word inside, or remove it", at..self.at));
                    }
                    parts.push(PPart::Slot(toks, at..self.at));
                }
                ']' => return Err(syntax("unbalanced ']' in a phrase", at..at + 1)),
                _ => {
                    self.bump();
                    let (ch, literal) = match c {
                        '\\' => match self.peek() {
                            Some(_) => (self.bump(), true),
                            None => ('\\', true),
                        },
                        c => (c, false),
                    };
                    let w = word.get_or_insert_with(|| (String::new(), at, true));
                    w.0.push(ch);
                    w.2 &= ch == '_' && !literal;
                }
            }
        }
        if !words.is_empty() {
            parts.push(PPart::Words(words));
        }
        if parts.is_empty() {
            return Err(err("tinql-empty", "empty phrase \"\": put a word inside, or remove it", start..self.at));
        }
        let mut slop = None;
        if self.peek() == Some('~') {
            let tilde = self.at;
            self.bump();
            let n = self.text[self.at..].bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return Err(syntax("a phrase's slop is a number: \"...\"~N", tilde..self.at));
            }
            slop = Some(number(&self.text[self.at..self.at + n], self.at..self.at + n)?);
            self.at += n;
        }
        if self.peek().is_some_and(|c| !c.is_whitespace() && !matches!(c, ')' | ']' | '^' | '(' | '[')) {
            return Err(syntax("a phrase must be followed by a space or an operator", self.at..self.at + 1));
        }
        Ok(Tok { t: T::Phrase { parts, slop }, span: start..self.at })
    }
}

// ---------------------------------------------------------------------------------------------
// Parsing

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rel {
    Encloses,
    EnclosedBy,
    Overlapping,
    Before,
    After,
}

#[derive(Clone, Debug, PartialEq)]
enum Bound {
    Open,
    Term(Word, Range<usize>),
}

#[derive(Clone, Debug, PartialEq)]
enum Ast {
    Or(Vec<Ast>),
    And(Vec<Ast>),
    AndNot(Box<Ast>, Vec<Ast>),
    List { all: bool, items: Vec<Ast> },
    Word(Word, Range<usize>),
    /// `at` spans the phrase token, its quotes and slop included.
    Phrase { parts: Vec<PPart>, slop: Option<u32>, at: Range<usize> },
    Matches(String, Range<usize>),
    Star(Range<usize>),
    Range(Bound, Bound, Range<usize>),
    Prox { then: bool, n: u32, l: Box<Ast>, r: Box<Ast> },
    Within(u32, Box<Ast>),
    Rel { op: Rel, not: bool, l: Box<Ast>, r: Box<Ast> },
    In(PosFilter, Box<Ast>),
    /// `x^N`: `at` spans the operand and its suffix.
    Boost { inner: Box<Ast>, factor: f32, at: Range<usize> },
    /// `x^=c`: a constant score, only around the whole query.
    Constant { inner: Box<Ast>, c: f32, at: Range<usize> },
    /// `AT LEAST n[%] OF [..]`: each item with its span; `at` spans the construct.
    AtLeast { t: Threshold, items: Vec<(Ast, Range<usize>)>, at: Range<usize> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Threshold {
    Count(u32),
    Percent(u32),
}

struct Parser {
    toks: Vec<Tok>,
    at: usize,
    end: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&T> {
        self.toks.get(self.at).map(|t| &t.t)
    }

    fn peek_at(&self, k: usize) -> Option<&T> {
        self.toks.get(self.at + k).map(|t| &t.t)
    }

    fn span(&self) -> Range<usize> {
        self.toks.get(self.at).map_or(self.end..self.end, |t| t.span.clone())
    }

    /// Consumes the next token, moving its value out (its span stays): the parser reads a token's
    /// value only before it moves past it.
    fn take(&mut self) -> T {
        let t = std::mem::replace(&mut self.toks[self.at].t, T::Comma);
        self.at += 1;
        t
    }

    fn bad(&self, msg: impl Into<String>) -> io::Error {
        let found = self.toks.get(self.at).map_or("the end of the query".to_string(), Tok::what);
        syntax(format!("{}, found {found}", msg.into()), self.span())
    }

    fn kw(&self, k: Kw) -> bool {
        self.peek() == Some(&T::Kw(k))
    }

    /// Whether the token `k` ahead is the contextual keyword `name` (a word written so).
    fn word_is(&self, k: usize, name: &str) -> bool {
        matches!(self.peek_at(k), Some(T::Word(w)) if w.raw() == name)
    }

    fn deeper(&mut self) -> io::Result<()> {
        self.depth += 1;
        match self.depth > MAX_DEPTH {
            true => Err(err("query-too-deep", format!("query nested deeper than {MAX_DEPTH}"), self.span())),
            false => Ok(()),
        }
    }

    /// or := and ("OR" and)*; `juxt`: whether juxtaposition means AND (not inside lists).
    fn or(&mut self, juxt: bool) -> io::Result<Ast> {
        let first = self.and(juxt)?;
        if !self.kw(Kw::Or) {
            return Ok(first);
        }
        let mut kids = vec![first];
        while self.kw(Kw::Or) {
            self.at += 1;
            kids.push(self.and(juxt)?);
        }
        Ok(Ast::Or(kids))
    }

    fn operand_next(&self) -> bool {
        matches!(self.peek(), Some(T::Open | T::LBr | T::Word(_) | T::Star | T::Phrase { .. } | T::Kw(Kw::All | Kw::At | Kw::Matches | Kw::Contains | Kw::Not)))
    }

    /// and := andnot (("AND" | juxtaposition) andnot)*
    fn and(&mut self, juxt: bool) -> io::Result<Ast> {
        let mut first = Some(self.and_not()?);
        let mut kids = Vec::new(); // made at the second operand
        loop {
            if self.kw(Kw::And) && self.peek_at(1) != Some(&T::Kw(Kw::Not)) {
                self.at += 1;
            } else if juxt && self.operand_next() {
                if matches!(self.peek(), Some(T::Word(w)) if w.raw().starts_with(':')) {
                    return Err(self.bad("a term starting with ':' needs an operator (AND, OR) before it"));
                }
            } else {
                break;
            }
            let next = self.and_not()?;
            kids.extend(first.take());
            kids.push(next);
        }
        Ok(match first {
            Some(f) => f,
            None => Ast::And(kids),
        })
    }

    /// andnot := posexpr ("AND" "NOT" posexpr)*
    fn and_not(&mut self) -> io::Result<Ast> {
        let first = self.pos_expr()?;
        let mut nots = Vec::new();
        while self.kw(Kw::And) && self.peek_at(1) == Some(&T::Kw(Kw::Not)) {
            self.at += 2;
            nots.push(self.pos_expr()?);
        }
        Ok(if nots.is_empty() { first } else { Ast::AndNot(Box::new(first), nots) })
    }

    fn num(&mut self) -> io::Result<u32> {
        match self.peek() {
            Some(T::Word(w)) if w.fuzzy.is_none() && w.wild.is_empty() => {
                let n = number(w.raw(), self.span())?;
                self.at += 1;
                Ok(n)
            }
            _ => Err(self.bad("expected a number")),
        }
    }

    /// A number written with a touching `%`.
    fn pct(&mut self) -> io::Result<u32> {
        match self.peek() {
            Some(T::Word(w)) if w.raw().ends_with('%') && w.fuzzy.is_none() => {
                let span = self.span();
                let n = number(&w.raw()[..w.raw().len() - 1], span.start..span.end - 1)?;
                self.at += 1;
                Ok(n)
            }
            _ => Err(self.bad("expected a percentage, written N% with no space")),
        }
    }

    /// posexpr := relexpr ["IN" posfilter]
    fn pos_expr(&mut self) -> io::Result<Ast> {
        let e = self.rel_expr()?;
        if !self.kw(Kw::In) {
            return Ok(e);
        }
        self.at += 1;
        let f = if self.word_is(0, "FIRST") || self.word_is(0, "LAST") {
            let first = self.word_is(0, "FIRST");
            self.at += 1;
            if matches!(self.peek(), Some(T::Word(w)) if w.raw().ends_with('%')) {
                let p = self.pct()?;
                if first { PosFilter::FirstPct(p) } else { PosFilter::LastPct(p) }
            } else {
                let n = self.num()?;
                if !self.word_is(0, "WORDS") {
                    return Err(self.bad("expected WORDS (or a percentage written N%)"));
                }
                self.at += 1;
                if first { PosFilter::FirstWords(n) } else { PosFilter::LastWords(n) }
            }
        } else if self.word_is(0, "MIDDLE") {
            self.at += 1;
            PosFilter::MiddlePct(self.pct()?)
        } else if self.word_is(0, "WORDS") {
            self.at += 1;
            let a = self.num()?;
            if !self.kw(Kw::To) {
                return Err(self.bad("expected TO in IN WORDS a TO b"));
            }
            self.at += 1;
            PosFilter::Words(a, self.num()?)
        } else {
            return Err(self.bad("expected FIRST, LAST, MIDDLE or WORDS after IN"));
        };
        Ok(Ast::In(f, Box::new(e)))
    }

    /// A relation operator, if one is next.
    fn rel_op(&mut self) -> io::Result<Option<(Rel, bool)>> {
        let not = self.kw(Kw::Not) && matches!(self.peek_at(1), Some(T::Kw(Kw::Encloses | Kw::Enclosed | Kw::Overlapping)));
        let k = not as usize;
        let op = match self.peek_at(k) {
            Some(T::Kw(Kw::Encloses)) => Rel::Encloses,
            Some(T::Kw(Kw::Enclosed)) => Rel::EnclosedBy,
            Some(T::Kw(Kw::Overlapping)) => Rel::Overlapping,
            Some(T::Kw(Kw::Before)) => Rel::Before,
            Some(T::Kw(Kw::After)) => Rel::After,
            _ => return Ok(None),
        };
        self.at += k + 1;
        if op == Rel::EnclosedBy {
            if !self.word_is(0, "BY") {
                return Err(self.bad("expected BY after ENCLOSED"));
            }
            self.at += 1;
        }
        Ok(Some((op, not)))
    }

    /// relexpr := spanexpr [relop spanexpr]
    fn rel_expr(&mut self) -> io::Result<Ast> {
        let l = self.span_expr()?;
        let Some((op, not)) = self.rel_op()? else { return Ok(l) };
        let r = self.span_expr()?;
        let at = self.at;
        if self.rel_op()?.is_some() {
            self.at = at;
            return Err(self.bad("one relation per level: put the first in parentheses"));
        }
        Ok(Ast::Rel { op, not, l: Box::new(l), r: Box::new(r) })
    }

    /// spanexpr := atomexpr (("THEN/" N | "NEAR/" N) atomexpr)*, grouping left.
    fn span_expr(&mut self) -> io::Result<Ast> {
        let mut l = self.atom_expr()?;
        let depth = self.depth;
        while let Some(&T::Prox { then, n }) = self.peek() {
            self.deeper()?; // each link nests the chain one level
            self.at += 1;
            let r = self.atom_expr()?;
            l = Ast::Prox { then, n, l: Box::new(l), r: Box::new(r) };
        }
        if matches!(self.peek(), Some(T::Kw(Kw::Then | Kw::Near))) {
            return Err(self.bad("THEN and NEAR need a distance written with no space: THEN/N, NEAR/N"));
        }
        self.depth = depth;
        Ok(l)
    }

    /// atomexpr := primary ["WITHIN" N]
    fn atom_expr(&mut self) -> io::Result<Ast> {
        let b = self.primary()?;
        if !self.kw(Kw::Within) {
            return Ok(b);
        }
        self.at += 1;
        Ok(Ast::Within(self.num()?, Box::new(b)))
    }

    /// primary := base [boost]: a boost binds tighter than WITHIN.
    fn primary(&mut self) -> io::Result<Ast> {
        let start = self.span().start;
        let b = self.base()?;
        let Some(&T::Boost { factor, constant, .. }) = self.peek() else { return Ok(b) };
        let at = start..self.toks[self.at].span.end;
        self.at += 1;
        Ok(match constant {
            false => Ast::Boost { inner: Box::new(b), factor, at },
            true => Ast::Constant { inner: Box::new(b), c: factor, at },
        })
    }

    fn base(&mut self) -> io::Result<Ast> {
        let span = self.span();
        match self.peek() {
            Some(T::Open) => {
                self.at += 1;
                self.deeper()?;
                if self.peek() == Some(&T::Close) {
                    return Err(self.bad("empty parentheses: put a term inside"));
                }
                let q = self.or(true)?;
                if self.peek() != Some(&T::Close) {
                    return Err(self.bad("expected ')'"));
                }
                self.at += 1;
                self.depth -= 1;
                Ok(q)
            }
            Some(T::LBr) => self.list(false),
            Some(T::Kw(Kw::All)) if self.word_is(1, "OF") => {
                self.at += 2;
                if self.peek() != Some(&T::LBr) {
                    return Err(self.bad("ALL OF needs a [list] after it"));
                }
                self.list(true)
            }
            Some(T::Kw(Kw::At)) if self.word_is(1, "LEAST") => {
                self.at += 2;
                let t = match self.peek() {
                    Some(T::Word(w)) if w.raw().ends_with('%') => Threshold::Percent(self.pct()?),
                    _ => Threshold::Count(self.num()?),
                };
                if !self.word_is(0, "OF") {
                    return Err(self.bad("expected OF in AT LEAST n OF [..]"));
                }
                self.at += 1;
                if self.peek() != Some(&T::LBr) {
                    return Err(self.bad("AT LEAST n OF needs a [list] after it"));
                }
                let items = self.items()?;
                Ok(Ast::AtLeast { t, items, at: span.start..self.toks[self.at - 1].span.end })
            }
            Some(T::Phrase { .. }) => {
                let T::Phrase { parts, slop } = self.take() else { unreachable!("a phrase") };
                // each slot's items, parsed one level deeper than the phrase
                let parts = parts
                    .into_iter()
                    .map(|p| match p {
                        PPart::Slot(toks, at) => {
                            self.deeper()?;
                            let items = slot_items(&toks, at.end, self.depth);
                            self.depth -= 1;
                            Ok(PPart::Items(items?))
                        }
                        p => Ok(p),
                    })
                    .collect::<io::Result<Vec<PPart>>>()?;
                Ok(Ast::Phrase { parts, slop, at: span })
            }
            Some(T::Kw(Kw::Matches)) => {
                self.at += 1;
                match self.peek() {
                    Some(T::Regex(_)) => {
                        let span = self.span();
                        let T::Regex(re) = self.take() else { unreachable!("a regex") };
                        Ok(Ast::Matches(re, span))
                    }
                    _ => Err(self.bad("MATCHES needs a regex")),
                }
            }
            Some(T::Kw(Kw::Contains)) => {
                self.at += 1;
                match self.peek() {
                    Some(T::Word(_) | T::Star) => self.word(),
                    _ => Err(self.bad("CONTAINS needs a term after it")),
                }
            }
            Some(T::Word(_) | T::Star) => self.word(),
            Some(T::Kw(Kw::Not)) => Err(self.bad("NOT is only allowed as AND NOT, or in NOT ENCLOSES, NOT ENCLOSED BY and NOT OVERLAPPING")),
            Some(T::Kw(Kw::Then | Kw::Near)) => Err(self.bad("THEN and NEAR need a distance written with no space (THEN/N, NEAR/N) and a term on each side")),
            _ => Err(self.bad("expected a term")),
        }
    }

    /// A word, `*`, or a range `bound TO bound`.
    fn word(&mut self) -> io::Result<Ast> {
        let span = self.span();
        let first = self.take();
        if !self.kw(Kw::To) {
            return Ok(match first {
                T::Star => Ast::Star(span),
                T::Word(w) => Ast::Word(w, span),
                _ => unreachable!("called on a word or a star"),
            });
        }
        self.at += 1;
        let bound = |t: Option<Tok>| -> io::Result<Bound> {
            match t {
                Some(Tok { t: T::Star, .. }) => Ok(Bound::Open),
                Some(Tok { t: T::Word(w), span }) if !w.wild.is_empty() => Err(err("tinql-wildcard-in-range", format!("a range's bounds are plain terms, not the pattern {:?}", w.raw()), span)),
                Some(Tok { t: T::Word(w), span }) if w.fuzzy.is_some() => Err(syntax("a range's bounds are plain terms, not fuzzy ones", span)),
                Some(Tok { t: T::Word(w), span }) => Ok(Bound::Term(w, span)),
                t => Err(syntax("a range is bound TO bound, each a term or *", t.map_or(span.end..span.end, |t| t.span))),
            }
        };
        let lo = bound(Some(Tok { t: first, span: span.clone() }))?;
        let hi_tok = self.toks.get(self.at).cloned();
        let end = hi_tok.as_ref().map_or(self.end, |t| t.span.end);
        let hi = bound(hi_tok)?;
        self.at += 1;
        Ok(Ast::Range(lo, hi, span.start..end))
    }

    /// list := "[" item* "]", items separated by whitespace or separator commas, each item
    /// or/and/andnot without juxtaposition.
    fn list(&mut self, all: bool) -> io::Result<Ast> {
        Ok(Ast::List { all, items: self.items()?.into_iter().map(|(a, _)| a).collect() })
    }

    /// A list's items, each with its span.
    fn items(&mut self) -> io::Result<Vec<(Ast, Range<usize>)>> {
        let open = self.span();
        self.at += 1; // `[`
        self.deeper()?;
        let mut items = Vec::new();
        loop {
            match self.peek() {
                Some(T::Comma) => self.at += 1,
                Some(T::RBr) => {
                    self.at += 1;
                    break;
                }
                None => return Err(syntax("unbalanced '['", open)),
                _ => {
                    let start = self.span().start;
                    let item = self.or(false)?;
                    items.push((item, start..self.toks[self.at - 1].span.end));
                }
            }
        }
        self.depth -= 1;
        if items.is_empty() {
            return Err(err("tinql-empty", "empty [ ]: put a word inside, or remove it", open.start..self.toks[self.at - 1].span.end));
        }
        Ok(items)
    }
}

/// A phrase slot's items, parsed from its tokens as a list's.
fn slot_items(toks: &[Tok], end: usize, depth: usize) -> io::Result<Vec<Ast>> {
    let mut p = Parser { toks: toks.to_vec(), at: 0, end, depth };
    let mut items = Vec::new();
    while p.at < p.toks.len() {
        match p.peek() {
            Some(T::Comma) => p.at += 1,
            _ => items.push(p.or(false)?),
        }
    }
    Ok(items)
}

// ---------------------------------------------------------------------------------------------
// Lowering

struct Lower<'a> {
    search: &'a Analyzer,
    /// `search.literal()`, made on first use: only patterns, fuzzy terms and ranges read it.
    literal: std::cell::OnceCell<Analyzer>,
    gaps: PositionGaps,
    opts: &'a TinqlOptions,
    patterns: std::cell::Cell<usize>, // lowered so far: refused past the limit before compiling more
}

/// One element of a phrase: a term (from analysis), or anything else as a span.
#[derive(Clone, Debug)]
enum Elem {
    Term(String),
    Other(Span),
}

impl Elem {
    fn span(self) -> Span {
        match self {
            Elem::Term(t) => Span::Slot(Query::Term(t)),
            Elem::Other(s) => s,
        }
    }
}

fn not_whole(at: &Range<usize>) -> io::Error {
    err("tinql-constant-not-whole-query", "a constant score ^=c must enclose the whole query", at.clone())
}

fn unscored(q: Query, src: &Range<usize>) -> Query {
    Query::Unscored { inner: Box::new(q), src: Some(src.clone()) }
}

/// A span with no positional part, as the plain query it is (so it needs no positions). On a
/// field without positions (`positions` false), tokens at one position (`AllAt`) are the AND of
/// their terms, so the query and its matcher carry the field's setting.
fn plain(s: &Span, positions: bool) -> Option<Query> {
    match s {
        Span::Slot(q) => Some(q.clone()),
        Span::Empty => Some(Query::Or(vec![])),
        Span::AllAt(qs) if !positions => Some(Query::And(qs.clone())),
        Span::Or(ks) => ks.iter().map(|k| plain(k, positions)).collect::<Option<Vec<_>>>().map(Query::Or),
        _ => None,
    }
}

/// None for no parts, the part itself for one, `kind` of them for more.
fn one_or<X>(mut kids: Vec<X>, kind: fn(Vec<X>) -> X) -> Option<X> {
    match kids.len() {
        0 => None,
        1 => kids.pop(),
        _ => Some(kind(kids)),
    }
}

/// `one_or` of the parts that are there.
fn join<X>(kids: Vec<Option<X>>, kind: fn(Vec<X>) -> X) -> Option<X> {
    let mut kids: Vec<X> = kids.into_iter().flatten().collect();
    match kids.len() {
        0 => None,
        1 => kids.pop(),
        _ => Some(kind(kids)),
    }
}

impl Lower<'_> {
    fn literal(&self) -> &Analyzer {
        self.literal.get_or_init(|| self.search.literal())
    }

    /// Counts one more pattern at `span`, refusing past the query's limit.
    fn pattern_at(&self, span: &Range<usize>) -> io::Result<()> {
        self.patterns.set(self.patterns.get() + 1);
        match self.patterns.get() > crate::query::MAX_PATTERNS {
            true => Err(err("query-too-many-patterns", format!("a query may hold {} patterns (wildcards, fuzzy terms, ranges, MATCHES)", crate::query::MAX_PATTERNS), span.clone())),
            false => Ok(()),
        }
    }

    /// The query of `a` in boolean context; None where it dropped out (only stopwords).
    fn boolean(&self, a: &Ast) -> io::Result<Option<Query>> {
        let all = |items: &[Ast]| items.iter().map(|i| self.boolean(i)).collect::<io::Result<Vec<Option<Query>>>>();
        Ok(match a {
            Ast::Or(items) | Ast::List { all: false, items } => {
                let mut kids = Vec::with_capacity(items.len());
                for i in items {
                    kids.extend(self.boolean(i)?);
                }
                one_or(kids, Query::Or)
            }
            Ast::And(items) | Ast::List { all: true, items } => {
                // flatten nested ANDs, their NOTs with them (the AND has a positive part either way)
                let mut flat = Vec::with_capacity(items.len());
                for i in items {
                    match self.boolean(i)? {
                        Some(Query::And(qs)) => flat.extend(qs),
                        Some(q) => flat.push(q),
                        None => {}
                    }
                }
                one_or(flat, Query::And)
            }
            Ast::AndNot(pos, nots) => {
                let nots: Vec<Query> = all(nots)?.into_iter().flatten().map(|q| Query::Not(Box::new(q))).collect();
                match self.boolean(pos)? {
                    None if nots.is_empty() => None,
                    None => Some(Query::Or(vec![])), // nothing positive left to exclude from
                    Some(p) if nots.is_empty() => Some(p),
                    Some(p) => Some(Query::And(std::iter::once(p).chain(nots).collect())),
                }
            }
            Ast::Star(span) => Some(unscored(Query::AnyTerm, span)),
            Ast::Boost { inner, factor, .. } => self.boolean(inner)?.map(|q| Query::Boost(Box::new(q), *factor)),
            Ast::Constant { at, .. } => return Err(not_whole(at)),
            Ast::AtLeast { t, items, .. } => self.at_least(*t, items)?,
            _ => {
                let Some(s) = self.span(a, false)? else { return Ok(None) };
                // a phrase of plain consecutive words keeps the phrase path
                if let Span::Gaps { lo: 0, hi: 0, inner } = &s {
                    if let Span::Ordered(ks) = &**inner {
                        let terms: Option<Vec<String>> = ks.iter().map(|k| match k {
                            Span::Slot(Query::Term(t)) => Some(t.clone()),
                            _ => None,
                        }).collect();
                        if let Some(terms) = terms {
                            return Ok(Some(Query::Phrase(terms)));
                        }
                    }
                }
                Some(match s {
                    Span::Slot(q) => q, // `plain`'s answer, taken rather than cloned
                    s => plain(&s, self.opts.positions).unwrap_or_else(|| Query::Span(Box::new(s))),
                })
            }
        })
    }

    /// The span of `a`; None where it dropped out. `left`: a relation's left operand, the one
    /// place `*` may stand in a span.
    fn span(&self, a: &Ast, left: bool) -> io::Result<Option<Span>> {
        let all = |items: &[Ast]| items.iter().map(|i| self.span(i, false)).collect::<io::Result<Vec<Option<Span>>>>();
        let b = Box::new;
        Ok(match a {
            Ast::Or(items) | Ast::List { all: false, items } => join(all(items)?, Span::Or),
            Ast::And(items) | Ast::List { all: true, items } => join(all(items)?, Span::Unordered),
            Ast::AndNot(pos, nots) => {
                let mut s = match self.span(pos, false)? {
                    None if nots.is_empty() => return Ok(None),
                    None => Span::Empty,
                    Some(s) => s,
                };
                for n in all(nots)?.into_iter().flatten() {
                    s = Span::NotContaining(b(s), b(n));
                }
                Some(s)
            }
            Ast::Star(_) if left => Some(Span::Whole),
            Ast::Star(span) => return Err(err("tinql-match-all-in-span", "* matches documents, not positions: put a term, phrase or list here; to exclude documents use * AND NOT x", span.clone())),
            Ast::Word(w, span) => self.word(w, span)?,
            Ast::Phrase { parts, slop, .. } => Some(self.phrase(parts, *slop)?),
            Ast::Matches(re, span) => {
                self.pattern_at(span)?;
                let q = Query::Regex(re.clone());
                if let Err(e) = q.pattern() {
                    return Err(err("tinql-bad-regex", format!("MATCHES {re}: {e}"), span.clone()));
                }
                Some(Span::Slot(unscored(q, span)))
            }
            Ast::Range(lo, hi, span) => {
                self.pattern_at(span)?;
                let bound = |x: &Bound| -> io::Result<Option<String>> {
                    let Bound::Term(w, at) = x else { return Ok(None) };
                    let terms = self.literal().terms(&w.text);
                    match <[String; 1]>::try_from(terms) {
                        Ok([t]) => {
                            self.check_literal(&t, at)?;
                            Ok(Some(t))
                        }
                        Err(terms) => Err(err("tinql-bad-range-bound", format!("a range bound must be one term after analysis; {:?} became {terms:?}: pick one of those, or use MATCHES with a regex over whole terms", w.raw()), at.clone())),
                    }
                };
                Some(Span::Slot(unscored(Query::Range { lower: bound(lo)?, upper: bound(hi)? }, span)))
            }
            Ast::Prox { then, n, l, r } => match (self.span(l, false)?, self.span(r, false)?) {
                (Some(l), Some(r)) => {
                    let inner = if *then { Span::Ordered(vec![l, r]) } else { Span::Unordered(vec![l, r]) };
                    Some(Span::Gaps { lo: 0, hi: *n, inner: b(inner) })
                }
                (l, r) => l.or(r),
            },
            Ast::Boost { inner, factor, .. } => self.span(inner, left)?.map(|s| boost_slots(s, *factor)),
            Ast::Constant { at, .. } => return Err(not_whole(at)),
            Ast::AtLeast { t, items, at } => self.at_least_span(*t, items, at)?,
            Ast::Within(n, x) => self.span(x, false)?.map(|s| Span::MaxWidth(*n, b(s))),
            Ast::In(f, x) => self.span(x, false)?.map(|s| Span::Window(*f, b(s))),
            Ast::Rel { op, not, l, r } => {
                let (l, r) = (self.span(l, true)?, self.span(r, false)?);
                // a side that dropped out (stopwords alone): a positive relation holds both sides
                // like an AND, so the other side stands; a negated one with no left side has
                // nothing to exclude from, as `AND NOT` with nothing positive
                let (l, r) = match (l, r) {
                    (None, r) if *not => return Ok(r.map(|_| Span::Empty)),
                    (None, r) => return Ok(r),
                    (Some(l), None) => return Ok(Some(l)),
                    (Some(l), Some(r)) => (l, r),
                };
                let (l, r) = (b(l), b(r));
                Some(match (op, not) {
                    (Rel::Encloses, false) => Span::Containing(l, r),
                    (Rel::Encloses, true) => Span::NotContaining(l, r),
                    (Rel::EnclosedBy, false) => Span::ContainedBy(l, r),
                    (Rel::EnclosedBy, true) => Span::NotContainedBy(l, r),
                    (Rel::Overlapping, false) => Span::Overlapping(l, r),
                    (Rel::Overlapping, true) => Span::NonOverlapping(l, r),
                    (Rel::Before, _) => Span::Before(l, r),
                    (Rel::After, _) => Span::After(l, r),
                })
            }
        })
    }

    /// Whether `a` analyzes to no token at all (stopwords, punctuation, a discarded long token,
    /// commas): such an `AT LEAST` item drops out before counting, as in every TINQL list.
    fn tokenless(&self, a: &Ast) -> bool {
        let all = |v: &[Ast]| v.iter().all(|a| self.tokenless(a));
        match a {
            Ast::Word(w, _) if w.fuzzy.is_some() || !w.wild.is_empty() => self.literal().terms(&w.text).is_empty(),
            Ast::Word(w, _) => self.terms_of(&w.text).is_empty(),
            Ast::Phrase { parts, .. } => parts.iter().all(|p| match p {
                PPart::Words(ws) => ws.iter().all(|w| self.terms_of(&w.0).is_empty()),
                PPart::Items(items) => all(items),
                PPart::Gap(_) | PPart::Slot(..) => true,
            }),
            Ast::Or(v) | Ast::And(v) | Ast::List { items: v, .. } => all(v),
            Ast::AndNot(p, nots) => self.tokenless(p) && all(nots),
            Ast::AtLeast { items, .. } => items.iter().all(|(a, _)| self.tokenless(a)),
            Ast::Boost { inner, .. } | Ast::Constant { inner, .. } | Ast::Within(_, inner) | Ast::In(_, inner) => self.tokenless(inner),
            Ast::Prox { l, r, .. } | Ast::Rel { l, r, .. } => self.tokenless(l) && self.tokenless(r),
            Ast::Star(_) | Ast::Matches(..) | Ast::Range(..) => false,
        }
    }

    /// `AT LEAST` in boolean context: items that analyze to no token drop out before counting
    /// (lead decision 2); one that has tokens but matches nothing counts, then leaves the kids.
    /// No item left: the node drops out (as a list of stopwords does).
    fn at_least(&self, t: Threshold, items: &[(Ast, Range<usize>)]) -> io::Result<Option<Query>> {
        let (mut kids, mut len) = (Vec::new(), 0usize);
        for (a, _) in items {
            match self.boolean(a)? {
                None => {}
                Some(Query::Or(v)) if v.is_empty() => len += !self.tokenless(a) as usize,
                Some(q) => {
                    len += 1;
                    kids.push(q);
                }
            }
        }
        if len == 0 {
            return Ok(None);
        }
        let min = at_least_min(t, len);
        let n = kids.len() as u64;
        Ok(Some(match min {
            0 => Query::AtLeast { min: 0, kids },
            // matches nothing, while its kids still score where another branch accepts the row
            m if m > n => Query::AtLeast { min: u32::try_from(m).unwrap_or(u32::MAX), kids },
            1 => join(kids.into_iter().map(Some).collect(), Query::Or).expect("a kid"),
            m if m == n => join(kids.into_iter().map(Some).collect(), Query::And).expect("a kid"),
            m => Query::AtLeast { min: m as u32, kids },
        }))
    }

    /// `AT LEAST` in a span (Lead's `at_least_query`): the `Or` of the `Unordered` of every
    /// `min`-combination of the kids, in lexicographic order; each item's copies after its first
    /// unscored (ruling 9), so it weighs once. At most `MAX_AT_LEAST_COMBINATIONS`, and the copies'
    /// patterns count toward the query's.
    fn at_least_span(&self, t: Threshold, items: &[(Ast, Range<usize>)], at: &Range<usize>) -> io::Result<Option<Span>> {
        let (mut kids, mut len) = (Vec::new(), 0usize);
        for (a, src) in items {
            match self.span(a, false)? {
                None => {}
                Some(Span::Empty) => len += !self.tokenless(a) as usize,
                Some(s) => {
                    len += 1;
                    kids.push((s, src.clone()));
                }
            }
        }
        if len == 0 {
            return Ok(None);
        }
        let (min, n) = (at_least_min(t, len), kids.len() as u64);
        if min == 0 || min > n {
            return Ok(Some(Span::Empty));
        }
        let joined = |kind: fn(Vec<Span>) -> Span, kids: Vec<(Span, Range<usize>)>| join(kids.into_iter().map(|k| Some(k.0)).collect(), kind);
        if min == 1 {
            return Ok(joined(Span::Or, kids));
        }
        if min == n {
            return Ok(joined(Span::Unordered, kids));
        }
        let c = binomial(n, min);
        let shown = |c: u128| if c == u128::MAX { "> 10^30".to_string() } else { c.to_string() };
        let wide = |msg: String, values: Vec<(&'static str, String)>| {
            io::Error::new(io::ErrorKind::InvalidInput, Diagnostic::Refused { id: "tinql-at-least-too-wide", construct: msg, span: Some(at.clone()), values })
        };
        if c > MAX_AT_LEAST_COMBINATIONS as u128 {
            return Err(wide(format!("AT LEAST {min} OF {len} items needs {} span combinations here, at most {MAX_AT_LEAST_COMBINATIONS}", shown(c)), vec![("combinations", shown(c))]));
        }
        // each item stands in C(n - 1, min - 1) combinations: its copies' patterns, counted first
        let copies = binomial(n - 1, min - 1) - 1;
        let extra: u128 = kids.iter().map(|(s, _)| s.slot_queries().iter().map(|q| q.pattern_count()).sum::<usize>() as u128 * copies).sum();
        let total = self.patterns.get() as u128 + extra;
        if total > crate::query::MAX_PATTERNS as u128 {
            let msg = format!("AT LEAST {min} OF {len} items copies its patterns into {c} span combinations, {total} patterns in all; a query may hold {}", crate::query::MAX_PATTERNS);
            return Err(wide(msg, vec![("combinations", c.to_string()), ("patterns", total.to_string())]));
        }
        self.patterns.set(total as usize);
        // the combinations in lexicographic order of item index
        let (k, mut idx, mut seen) = (min as usize, (0..min as usize).collect::<Vec<usize>>(), vec![false; kids.len()]);
        let mut alts = Vec::with_capacity(c as usize);
        loop {
            let members = idx.iter().map(|&i| match std::mem::replace(&mut seen[i], true) {
                false => kids[i].0.clone(),
                true => unscored_slots(kids[i].0.clone(), kids[i].1.clone()),
            });
            alts.push(Span::Unordered(members.collect()));
            // the next combination: bump the last index that can move, reset those after it
            let Some(j) = (0..k).rev().find(|&j| idx[j] < kids.len() - k + j) else { break };
            idx[j] += 1;
            for m in j + 1..k {
                idx[m] = idx[m - 1] + 1;
            }
        }
        Ok(Some(Span::Or(alts)))
    }

    /// A pattern, fuzzy or range literal longer than the index's longest term can match no term.
    fn check_literal(&self, t: &str, span: &Range<usize>) -> io::Result<()> {
        match self.opts.index_max_token {
            Some(max) if t.len() > max => Err(err("tinql-literal-split", format!("the literal {t:?} is {} bytes; the index cuts terms at {max}: shorten it below that", t.len()), span.clone())),
            _ => Ok(()),
        }
    }

    /// A word outside phrases.
    fn word(&self, w: &Word, span: &Range<usize>) -> io::Result<Option<Span>> {
        if !w.wild.is_empty() && w.fuzzy.is_some() {
            return Err(syntax("a term is a wildcard pattern or fuzzy, not both", span.clone()));
        }
        if let Some((prefix, distance)) = w.fuzzy {
            self.pattern_at(span)?;
            let terms = self.literal().terms(&w.text);
            let Some((last, rest)) = terms.split_last() else { return Ok(Some(Span::Empty)) };
            for t in &terms {
                self.check_literal(t, span)?;
            }
            let fuzzy = Query::Fuzzy { term: last.clone(), distance, prefix, transpositions: self.opts.fuzzy_transpositions };
            let last = Elem::Other(Span::Slot(Query::Or(vec![Query::Term(last.clone()), unscored(fuzzy, span)])));
            let elems: Vec<(u32, Elem)> = rest.iter().map(|t| (0, Elem::Term(t.clone()))).chain([(0, last)]).collect();
            return Ok(Some(chain(elems, None)));
        }
        if !w.wild.is_empty() {
            return self.pattern(w, span).map(Some);
        }
        // (`placed`, its first term apart: a word of one term, the usual, is its slot, as
        // `chain(elements(..))` makes it, with no list built)
        let (mut first, mut terms) = (None, Vec::new());
        crate::analyzer::try_field_tokens(self.search, self.gaps, TextValue::One(&w.text), |t, p| match first {
            None => first = Some((t.to_string(), p)),
            Some(_) => terms.push((t.to_string(), p)),
        })?;
        let Some(first) = first else {
            // nothing but stopwords: drops out; anything else: matches nothing
            return Ok(match self.search.without_stop().terms(&w.text).is_empty() {
                true => Some(Span::Empty),
                false => None,
            });
        };
        if terms.is_empty() {
            return Ok(Some(Span::Slot(Query::Term(first.0))));
        }
        terms.insert(0, first);
        Ok(Some(chain(elements(&terms), None)))
    }

    /// `text`'s terms placed as the index places them, by the search analyzer; refused where the
    /// positions pass the builder's limit (`row-positions-over-limit`, I21).
    fn placed(&self, text: &str) -> io::Result<Vec<(String, u32)>> {
        let mut out = Vec::new();
        crate::analyzer::try_field_tokens(self.search, self.gaps, TextValue::One(text), |t, p| out.push((t.to_string(), p)))?;
        Ok(out)
    }

    /// `text`'s terms by the search analyzer, unplaced (`field_terms`: nothing to refuse).
    fn terms_of(&self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        crate::analyzer::field_terms(self.search, self.gaps, TextValue::One(text), |t| out.push(t.to_string()));
        out
    }

    /// A wildcard word: its text analyzed with the literal analyzer, wildcards taken out first and
    /// given back to the token each touches. A single token is a pattern; several, a phrase whose
    /// tokens with wildcards are pattern slots.
    fn pattern(&self, w: &Word, span: &Range<usize>) -> io::Result<Span> {
        // the text without its wildcards, and where each was in it
        let (mut stripped, mut at) = (String::new(), Vec::new());
        let mut from = 0;
        for &o in &w.wild {
            stripped.push_str(&w.text[from..o]);
            at.push((stripped.len(), w.text.as_bytes()[o]));
            from = o + 1;
        }
        stripped.push_str(&w.text[from..]);
        let mut tokens: Vec<(String, Range<usize>, Vec<(usize, u8)>)> = Vec::new();
        self.literal().for_each_token(&stripped, |t, r, _| tokens.push((t.to_string(), r, Vec::new())));
        for &(o, c) in &at {
            // inside a token, else at its end, else at its start
            let k = tokens.iter().position(|t| t.1.start < o && o < t.1.end).or_else(|| tokens.iter().position(|t| t.1.end == o)).or_else(|| tokens.iter().position(|t| t.1.start == o));
            match k {
                Some(k) => tokens[k].2.push((o, c)),
                // a wildcard touching no word (`foo-*-bar`) names no term: nothing matches
                None => return Ok(Span::Empty),
            }
        }
        if tokens.is_empty() {
            return Ok(Span::Empty); // `@*`: no literal, no term
        }
        let mut elems = Vec::new();
        for (term, r, wild) in tokens {
            self.check_literal(&term, span)?;
            if wild.is_empty() {
                elems.push((0, Elem::Term(term)));
                continue;
            }
            self.pattern_at(span)?;
            // the literal pieces between wildcards, folded as terms are
            let (mut pieces, mut cut) = (Vec::new(), r.start);
            for &(o, c) in &wild {
                pieces.push((self.literal().normalize(&stripped[cut..o]), Some(c)));
                cut = o;
            }
            pieces.push((self.literal().normalize(&stripped[cut..r.end]), None));
            let q = match pieces.as_slice() {
                [(lit, Some(b'*')), (end, None)] if end.is_empty() && !lit.is_empty() => Query::Prefix(lit.clone()),
                _ => {
                    let mut re = String::from("(?s)");
                    for (lit, c) in &pieces {
                        re += &regex_syntax::escape(lit);
                        re += match c {
                            Some(b'*') => ".*",
                            Some(_) => ".",
                            None => "",
                        };
                    }
                    let q = Query::Regex(re);
                    if let Err(e) = q.pattern() {
                        return Err(err("tinql-bad-regex", format!("the pattern {:?} is too large: {e}", w.raw()), span.clone()));
                    }
                    q
                }
            };
            elems.push((0, Elem::Other(Span::Slot(unscored(q, span)))));
        }
        Ok(chain(elems, None))
    }

    /// A phrase: its runs of words analyzed as one text each, its gaps and slots, its slop.
    fn phrase(&self, parts: &[PPart], slop: Option<u32>) -> io::Result<Span> {
        let mut elems: Vec<(u32, Elem)> = Vec::new();
        let mut gap = 0u32; // `_`s since the last element
        for part in parts {
            match part {
                PPart::Gap(n) => gap = gap.saturating_add(*n),
                PPart::Words(words) => {
                    let run: Vec<&str> = words.iter().map(|w| w.0.as_str()).collect();
                    let mut last: Option<u32> = None;
                    for (pos, group) in groups(&self.placed(&run.join(" "))?) {
                        let g = last.map_or(gap, |l| pos - l - 1);
                        elems.push((if elems.is_empty() { 0 } else { g }, element(group)));
                        last = Some(pos);
                    }
                    if last.is_some() {
                        gap = 0;
                    }
                }
                PPart::Slot(..) => unreachable!("the parser parses a phrase's slots"),
                PPart::Items(items) => {
                    let alts: Vec<Option<Span>> = items.iter().map(|i| self.span(i, false)).collect::<io::Result<_>>()?;
                    // a slot of stopwords alone drops out of the phrase (any `_` before it stands)
                    if let Some(s) = join(alts, Span::Or) {
                        elems.push((if elems.is_empty() { 0 } else { gap }, Elem::Other(s)));
                        gap = 0;
                    }
                }
            }
        }
        Ok(chain(elems, slop))
    }
}

/// Placed terms grouped by position (equal positions are one element), in order.
fn groups(placed: &[(String, u32)]) -> Vec<(u32, Vec<String>)> {
    let mut out: Vec<(u32, Vec<String>)> = Vec::new();
    for (t, p) in placed {
        match out.last_mut() {
            Some((q, ts)) if q == p => ts.push(t.clone()),
            _ => out.push((*p, vec![t.clone()])),
        }
    }
    out
}

/// One position's terms as a phrase element: a term, or all of them there (`AllAt`).
fn element(mut group: Vec<String>) -> Elem {
    match group.len() {
        1 => Elem::Term(group.pop().expect("one")),
        _ => Elem::Other(Span::AllAt(group.into_iter().map(Query::Term).collect())),
    }
}

/// A word's placed terms as phrase elements with their pinned gaps.
fn elements(placed: &[(String, u32)]) -> Vec<(u32, Elem)> {
    let mut last: Option<u32> = None;
    groups(placed)
        .into_iter()
        .map(|(pos, group)| {
            let g = last.map_or(0, |l| pos - l - 1);
            last = Some(pos);
            (g, element(group))
        })
        .collect()
}

/// Phrase elements, each with its pinned gap from the one before (the first's is ignored), as a
/// span. Without slop the gaps are pinned where they stand, left-nested; with slop `n` the phrase
/// is flat and its gaps a floor on one shared budget: `Gaps(G, G + n, Ordered(..))`.
fn chain(elems: Vec<(u32, Elem)>, slop: Option<u32>) -> Span {
    let mut it = elems.into_iter();
    let Some((_, first)) = it.next() else { return Span::Empty };
    let rest: Vec<(u32, Elem)> = it.collect();
    if rest.is_empty() {
        return first.span();
    }
    if let Some(n) = slop {
        let floor = rest.iter().fold(0u32, |g, (k, _)| g.saturating_add(*k));
        let kids = std::iter::once(first.span()).chain(rest.into_iter().map(|(_, e)| e.span())).collect();
        return Span::Gaps { lo: floor, hi: floor.saturating_add(n), inner: Box::new(Span::Ordered(kids)) };
    }
    let (mut kids, mut level): (Vec<Span>, Option<u32>) = (vec![first.span()], None);
    for (g, e) in rest {
        match level {
            None => {
                level = Some(g);
                kids.push(e.span());
            }
            Some(0) if g == 0 => kids.push(e.span()),
            Some(h) => {
                let node = Span::Gaps { lo: h, hi: h, inner: Box::new(Span::Ordered(std::mem::take(&mut kids))) };
                kids = vec![node, e.span()];
                level = Some(g);
            }
        }
    }
    let h = level.expect("two elements or more");
    Span::Gaps { lo: h, hi: h, inner: Box::new(Span::Ordered(kids)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Diagnostic;
    use Query::{And, AnyTerm, Fuzzy, Not, Or, Phrase, Prefix, Regex, Term, Unscored};

    fn ws() -> Analyzer {
        Analyzer::whitespace()
    }
    fn tin(text: &str) -> Query {
        parse(&ws(), PositionGaps::Collapse, text, &TinqlOptions::default()).unwrap_or_else(|e| panic!("{text:?}: {e}"))
    }
    fn with(a: &Analyzer, gaps: PositionGaps, text: &str) -> Query {
        parse(a, gaps, text, &TinqlOptions::default()).unwrap_or_else(|e| panic!("{text:?}: {e}"))
    }
    /// The id and span of the error `text` gives.
    fn refusal(text: &str) -> (&'static str, Range<usize>) {
        refusal_with(&ws(), text)
    }
    fn refusal_with(a: &Analyzer, text: &str) -> (&'static str, Range<usize>) {
        let e = parse(a, PositionGaps::Collapse, text, &TinqlOptions { index_max_token: Some(16), ..Default::default() }).expect_err(text);
        match crate::diagnostic(&e) {
            Some(Diagnostic::Refused { id, span, .. }) => (id, span.clone().unwrap_or(0..0)),
            _ => panic!("{text}: no id on {e}"),
        }
    }
    fn t(s: &str) -> Query {
        Term(s.into())
    }
    fn sl(s: &str) -> Span {
        Span::Slot(t(s))
    }
    fn sp(s: Span) -> Query {
        Query::Span(Box::new(s))
    }
    fn g(lo: u32, hi: u32, s: Span) -> Span {
        Span::Gaps { lo, hi, inner: Box::new(s) }
    }
    fn o(ks: Vec<Span>) -> Span {
        Span::Ordered(ks)
    }
    fn un(q: Query, at: Range<usize>) -> Query {
        Unscored { inner: Box::new(q), src: Some(at) }
    }

    #[test]
    fn precedence_table() {
        assert_eq!(tin("a OR b c"), Or(vec![t("a"), And(vec![t("b"), t("c")])]));
        assert_eq!(tin("a b AND NOT c"), And(vec![t("a"), t("b"), Not(Box::new(t("c")))]));
        assert_eq!(tin("a AND b OR c AND NOT d"), Or(vec![And(vec![t("a"), t("b")]), And(vec![t("c"), Not(Box::new(t("d")))])]));
        assert_eq!(tin("a THEN/1 b NEAR/2 c"), sp(g(0, 2, Span::Unordered(vec![g(0, 1, o(vec![sl("a"), sl("b")])), sl("c")]))));
        assert_eq!(tin("a NEAR/2 b WITHIN 3"), sp(g(0, 2, Span::Unordered(vec![sl("a"), Span::MaxWidth(3, Box::new(sl("b")))]))));
        assert_eq!(tin("a NEAR/1 b IN FIRST 3 WORDS"), sp(Span::Window(PosFilter::FirstWords(3), Box::new(g(0, 1, Span::Unordered(vec![sl("a"), sl("b")]))))));
        assert_eq!(tin("a ENCLOSES b OR c"), Or(vec![sp(Span::Containing(Box::new(sl("a")), Box::new(sl("b")))), t("c")]));
        assert_eq!(tin("[a OR b AND c]"), Or(vec![t("a"), And(vec![t("b"), t("c")])]));
        assert_eq!(tin("[a b]"), Or(vec![t("a"), t("b")]));
        assert_eq!(tin("ALL OF [a b]"), And(vec![t("a"), t("b")]));
        assert_eq!(tin("CONTAINS a"), t("a"));
    }

    #[test]
    fn keywords_and_terms() {
        for w in ["ANDROID", "THENSOME", "INSIDE", "OVERLAPS", "CONTAINING", "and", "near", "FIRST", "WORDS", "BY", "OF", "LEAST"] {
            assert_eq!(tin(w), t(w), "{w}");
        }
        assert_eq!(tin("\"AND\""), t("AND"));
        assert_eq!(tin("a AND(b)"), And(vec![t("a"), t("b")]));
        assert_eq!(refusal("a THEN /3 b").0, "tinql-syntax-error");
        assert_eq!(refusal("a THEN/x b").0, "tinql-syntax-error");
        assert_eq!(refusal("a NEAR b"), ("tinql-syntax-error", 2..6));
        assert_eq!(refusal("a THEN b").0, "tinql-syntax-error");
    }

    #[test]
    fn lists_and_commas() {
        assert_eq!(tin("[a,b]"), tin("[a b]"));
        assert_eq!(tin("[47,000 48,000]"), Or(vec![t("47,000"), t("48,000")]));
        assert_eq!(tin("[t1 , t2]"), Or(vec![t("t1"), t("t2")]));
        assert_eq!(tin("[a,,b]"), Or(vec![t("a"), t("b")]));
        assert_eq!(tin("1,000"), t("1,000"));
        assert_eq!(tin("a,b"), t("a,b"));
        assert_eq!(refusal("[]"), ("tinql-empty", 0..2));
        assert_eq!(refusal("a [ ]").0, "tinql-empty");
    }

    #[test]
    fn escapes() {
        assert_eq!(tin(r"t1\*"), t("t1*"));
        assert_eq!(tin(r"t\?1"), t("t?1"));
        assert_eq!(tin(r"foo\bar"), t(r"foo\bar"));
        assert_eq!(tin(r#""a\"b c""#), Phrase(vec!["a\"b".into(), "c".into()]));
        assert_eq!(tin(r#""t1\x t2""#), Phrase(vec!["t1x".into(), "t2".into()]));
        assert_eq!(tin(r#""a\_b \[c\] \\""#), Phrase(vec!["a_b".into(), "[c]".into(), "\\".into()]));
        assert_eq!(refusal(r#""[a\"b] c""#).0, "tinql-syntax-error");
    }

    #[test]
    fn matches_lexing() {
        let re = |r: &str, at: Range<usize>| un(Regex(r.into()), at);
        assert_eq!(tin("MATCHES colou?r"), re("colou?r", 8..15));
        assert_eq!(tin("MATCHES (a|b)c"), re("(a|b)c", 8..14));
        assert_eq!(tin("(MATCHES ab)"), re("ab", 9..11));
        assert_eq!(tin("MATCHES [a]b"), re("[a]b", 8..12));
        assert_eq!(tin("[MATCHES a]"), re("a", 9..10));
        assert_eq!(tin(r"MATCHES a\ b"), re("a b", 8..12));
        assert_eq!(tin("MATCHES T1"), re("T1", 8..10)); // not folded
        assert_eq!(refusal("MATCHES (").0, "tinql-bad-regex");
        assert_eq!(refusal("MATCHES").0, "tinql-syntax-error");
    }

    /// The syntax tree of `text`, printed compactly: words as written (a fuzzy one with `~N`),
    /// phrases with their slots, boosts and constants with their factors.
    fn ast(text: &str) -> io::Result<String> {
        fn list(v: &[Ast]) -> String {
            v.iter().map(show).collect::<Vec<_>>().join(", ")
        }
        fn show(a: &Ast) -> String {
            match a {
                Ast::Or(v) => format!("Or({})", list(v)),
                Ast::And(v) => format!("And({})", list(v)),
                Ast::AndNot(p, n) => format!("AndNot({}, [{}])", show(p), list(n)),
                Ast::List { all, items } => format!("{}[{}]", if *all { "All" } else { "" }, list(items)),
                Ast::Word(w, _) => match w.fuzzy {
                    Some((_, d)) => format!("{}~{d}", w.raw()),
                    None => w.raw().to_string(),
                },
                Ast::Phrase { parts, slop, .. } => {
                    let parts: Vec<String> = parts
                        .iter()
                        .map(|p| match p {
                            PPart::Words(ws) => ws.iter().map(|w| w.0.clone()).collect::<Vec<_>>().join(" "),
                            PPart::Gap(n) => "_".repeat(*n as usize),
                            PPart::Items(items) => format!("[{}]", list(items)),
                            PPart::Slot(..) => "slot".into(),
                        })
                        .collect();
                    format!("Phrase({}){}", parts.join(" "), slop.map_or(String::new(), |n| format!("~{n}")))
                }
                Ast::Matches(re, _) => format!("MATCHES {re}"),
                Ast::Star(_) => "*".into(),
                Ast::Range(..) => "Range".into(),
                Ast::Prox { then, n, l, r } => format!("{}/{n}({}, {})", if *then { "THEN" } else { "NEAR" }, show(l), show(r)),
                Ast::Within(n, x) => format!("Within({n}, {})", show(x)),
                Ast::Rel { .. } => "Rel".into(),
                Ast::In(_, x) => format!("In({})", show(x)),
                Ast::Boost { inner, factor, .. } => format!("Boost({}, {factor:?})", show(inner)),
                Ast::Constant { inner, c, .. } => format!("Constant({}, {c:?})", show(inner)),
                Ast::AtLeast { t, items, .. } => format!("AtLeast({t:?}, [{}])", items.iter().map(|(a, _)| show(a)).collect::<Vec<_>>().join(", ")),
            }
        }
        let toks = Lexer { text, at: 0, depth: 0 }.tokens(false)?;
        let mut p = Parser { toks, at: 0, end: text.len(), depth: 0 };
        let a = p.or(true)?;
        if let Some(t) = p.toks.get(p.at) {
            return Err(syntax(format!("unexpected {}", t.what()), t.span.clone()));
        }
        Ok(show(&a))
    }

    fn parsed(text: &str) -> String {
        ast(text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
    }

    #[test]
    fn boost_numbers() {
        for (text, f) in [("t^2", 2.0f32), ("t^1.5", 1.5), ("t^1e3", 1000.0), ("t^-2", -2.0), ("t^0", 0.0), ("t^10000", 10000.0), ("t^-10000", -10000.0), ("t^2E-1", 0.2)] {
            assert_eq!(parsed(text), format!("Boost(t, {f:?})"), "{text}");
        }
        for text in ["t^10001", "t^1e5", "t^-10001", "t^1e39"] {
            assert_eq!(refusal(text), ("tinql-boost-out-of-range", 1..text.len()), "{text}");
        }
        let e = parse(&ws(), PositionGaps::Collapse, "t^10001", &TinqlOptions::default()).unwrap_err();
        let Some(Diagnostic::Refused { values, construct, .. }) = crate::diagnostic(&e) else { panic!("{e}") };
        assert_eq!(values, &[("factor", "10001".to_string())]);
        assert_eq!(construct, "a boost must be finite and between -10000 and 10000, not 10001");
        for text in ["t ^2", "t^ 2", "t^", "t^+2", "t^-.5", "t^.5", "^2", "t^2^3", "AND^2", "t^2x"] {
            assert_eq!(refusal(text).0, "tinql-syntax-error", "{text}");
        }
    }

    #[test]
    fn boost_placements() {
        for (text, want) in [
            ("beer~2^3", "Boost(beer~2, 3.0)"),
            ("\"big bad\"~2^1.5", "Boost(Phrase(big bad)~2, 1.5)"),
            ("[t1 t2]^2", "Boost([t1, t2], 2.0)"),
            ("(t1 t2)^2", "Boost(And(t1, t2), 2.0)"),
            ("\"craft [beer^2 ale]\"", "Phrase(craft [Boost(beer, 2.0), ale])"),
            ("ipa^3 NEAR/5 hoppy", "NEAR/5(Boost(ipa, 3.0), hoppy)"),
            ("wi-fi^2", "Boost(wi-fi, 2.0)"),
            ("(A NEAR/0 B)^3", "Boost(NEAR/0(A, B), 3.0)"),
            ("t1 AND NOT t2^2", "AndNot(t1, [Boost(t2, 2.0)])"),
            ("t1 NEAR/1 t2^2 WITHIN 3", "NEAR/1(t1, Within(3, Boost(t2, 2.0)))"),
            ("*^0.5", "Boost(*, 0.5)"),
            ("[a^2,b]", "[Boost(a, 2.0), b]"),
        ] {
            assert_eq!(parsed(text), want, "{text}");
        }
    }

    #[test]
    fn constant_forms() {
        for (text, want) in [("(shoes boots)^=1", "Constant(And(shoes, boots), 1.0)"), ("shoes^=1", "Constant(shoes, 1.0)"), ("*^=0.5", "Constant(*, 0.5)"), ("(a)^=-1", "Constant(a, -1.0)")] {
            assert_eq!(parsed(text), want, "{text}");
        }
        assert_eq!(refusal("a^=1e5"), ("tinql-boost-out-of-range", 1..6));
        for text in ["a^= 1", "a ^=1"] {
            assert_eq!(refusal(text).0, "tinql-syntax-error", "{text}");
        }
    }

    #[test]
    fn at_least_forms() {
        for (text, want) in [
            ("AT LEAST 2 OF [a b c]", "AtLeast(Count(2), [a, b, c])"),
            ("AT LEAST 50% OF [a b c d]", "AtLeast(Percent(50), [a, b, c, d])"),
            ("AT LEAST 4294967295% OF [a]", "AtLeast(Percent(4294967295), [a])"),
            ("AT LEAST 0 OF [a]", "AtLeast(Count(0), [a])"),
            // commas separate items as in every list (lead decision 2)
            ("AT LEAST 1 OF [, t1]", "AtLeast(Count(1), [t1])"),
            ("AT LEAST 1 OF [t1 , t2]", "AtLeast(Count(1), [t1, t2])"),
            ("AT LEAST 1 OF [a,b]", "AtLeast(Count(1), [a, b])"),
            ("AT LEAST 1 OF [a,,b]", "AtLeast(Count(1), [a, b])"),
            ("AT LEAST 1 OF [beer,]", "AtLeast(Count(1), [beer])"),
            ("AT LEAST 1 OF [47,000 48,000]", "AtLeast(Count(1), [47,000, 48,000])"),
            ("at least 2 of [a]", "And(at, least, 2, of, [a])"),
            ("x AT LEAST 2 OF [a b]^2", "And(x, Boost(AtLeast(Count(2), [a, b]), 2.0))"),
        ] {
            assert_eq!(parsed(text), want, "{text}");
        }
        for text in ["AT LEAST 2 [a]", "AT LEAST x OF [a]", "AT LEAST 2 OF a", "AT LEAST 2 % OF [a]", "AT LEAST OF [a]"] {
            assert_eq!(refusal(text).0, "tinql-syntax-error", "{text}");
        }
        assert_eq!(refusal("AT LEAST 4294967296 OF [a]"), ("tinql-number-out-of-range", 9..19));
        assert_eq!(refusal("AT LEAST 1 OF [,]").0, "tinql-empty");
        assert_eq!(refusal("ALL OF [,]").0, "tinql-empty");
    }

    #[test]
    fn shape_error_spans() {
        assert_eq!(refusal("ü t^10001"), ("tinql-boost-out-of-range", 4..10));
        assert_eq!(refusal("ü t^=1e5"), ("tinql-boost-out-of-range", 4..9));
        assert_eq!(refusal("ü t ^2"), ("tinql-syntax-error", 5..6));
        assert_eq!(refusal("ü AT LEAST 4294967296 OF [a]"), ("tinql-number-out-of-range", 12..22));
    }

    fn leaf(text: &str) -> (Query, Weighting) {
        parse_leaf(&ws(), PositionGaps::Collapse, text, &TinqlOptions::default()).unwrap_or_else(|e| panic!("{text:?}: {e}"))
    }
    fn boost(q: Query, w: f32) -> Query {
        Query::Boost(Box::new(q), w)
    }
    fn at_least(min: u32, kids: Vec<Query>) -> Query {
        Query::AtLeast { min, kids }
    }
    fn terms(ws: &[&str]) -> Vec<Query> {
        ws.iter().map(|w| t(w)).collect()
    }
    fn slots(q: &Query) -> Vec<Query> {
        let Query::Span(s) = q else { panic!("not a span: {q:?}") };
        s.slot_queries().into_iter().cloned().collect()
    }
    fn weights(text: &str) -> Vec<(String, f64)> {
        leaf(text).0.positive_weighted().into_iter().map(|(t, w)| (t.to_string(), w)).collect()
    }
    fn w(v: &[(&str, f64)]) -> Vec<(String, f64)> {
        v.iter().map(|(t, w)| (t.to_string(), *w)).collect()
    }
    fn values(text: &str) -> (&'static str, Range<usize>, Vec<(&'static str, String)>) {
        let e = parse(&ws(), PositionGaps::Collapse, text, &TinqlOptions::default()).expect_err(text);
        match crate::diagnostic(&e) {
            Some(Diagnostic::Refused { id, span, values, .. }) => (id, span.clone().unwrap_or(0..0), values.clone()),
            _ => panic!("{text}: no id on {e}"),
        }
    }

    #[test]
    fn lowering_boosts() {
        assert_eq!(tin("beer^2"), boost(t("beer"), 2.0));
        assert_eq!(with(&Analyzer::default(), PositionGaps::Collapse, "wi-fi^2"), boost(Phrase(vec!["wi".into(), "fi".into()]), 2.0));
        let fuzzy = Fuzzy { term: "beer".into(), distance: 2, prefix: 1, transpositions: false };
        assert_eq!(tin("beer~2^3"), boost(Or(vec![t("beer"), un(fuzzy, 0..6)]), 3.0));
        assert_eq!(tin("(a b)^-0.5"), boost(And(terms(&["a", "b"])), -0.5));
        assert_eq!(tin("t1^0"), boost(t("t1"), 0.0));
        assert_eq!(tin("ipa^3 NEAR/5 hoppy"), sp(g(0, 5, Span::Unordered(vec![Span::Slot(boost(t("ipa"), 3.0)), sl("hoppy")]))));
        assert_eq!(slots(&tin("\"craft [beer^2 ale]\"")), vec![t("craft"), boost(t("beer"), 2.0), t("ale")]);
        assert_eq!(tin("(A NEAR/0 B)^3"), boost(sp(g(0, 0, Span::Unordered(vec![sl("A"), sl("B")]))), 3.0));
        assert_eq!(slots(&tin("(\"big bad\")^2 NEAR/5 x")), vec![boost(t("big"), 2.0), boost(t("bad"), 2.0), t("x")]);
        assert_eq!(tin("t1 AND NOT t2^2"), And(vec![t("t1"), Not(Box::new(boost(t("t2"), 2.0)))]));
    }

    #[test]
    fn lowering_constants() {
        assert_eq!(leaf("(shoes boots)^=1"), (And(terms(&["shoes", "boots"])), Weighting::Constant(1.0)));
        assert_eq!(leaf("shoes^=1"), (t("shoes"), Weighting::Constant(1.0)));
        assert_eq!(leaf("*^=0.5"), (un(AnyTerm, 0..1), Weighting::Constant(0.5)));
        assert_eq!(leaf("(a^=1)"), (t("a"), Weighting::Constant(1.0)));
        assert_eq!(leaf("a^2"), (boost(t("a"), 2.0), Weighting::Bm25));
        let e = parse_leaf(&ws(), PositionGaps::Collapse, "a OR b^=1", &TinqlOptions::default()).unwrap_err();
        assert!(matches!(crate::diagnostic(&e), Some(Diagnostic::Refused { id: "tinql-constant-not-whole-query", span: Some(r), .. }) if *r == (5..9)), "{e}");
        assert_eq!(refusal("a^=1"), ("tinql-constant-not-whole-query", 0..4));
        assert_eq!(e.to_string(), "a constant score ^=c must enclose the whole query (tinql-constant-not-whole-query)");
    }

    #[test]
    fn lowering_at_least() {
        assert_eq!(tin("AT LEAST 2 OF [a b c]"), at_least(2, terms(&["a", "b", "c"])));
        assert_eq!(tin("AT LEAST 1 OF [a b]"), Or(terms(&["a", "b"])));
        assert_eq!(tin("AT LEAST 2 OF [a b]"), And(terms(&["a", "b"])));
        assert_eq!(tin("AT LEAST 0 OF [a b]"), at_least(0, terms(&["a", "b"])));
        assert_eq!(tin("AT LEAST 4 OF [a b c]"), at_least(4, terms(&["a", "b", "c"])));
        assert_eq!(tin("AT LEAST 50% OF [a b c d]"), at_least(2, terms(&["a", "b", "c", "d"])));
        assert_eq!(tin("AT LEAST 50% OF [a b c d e]"), at_least(3, terms(&["a", "b", "c", "d", "e"])));
        // an item with no token drops out before counting, as in every list (lead decision 2)
        let std = |text: &str| with(&Analyzer::default(), PositionGaps::Collapse, text);
        assert_eq!(std("AT LEAST 100% OF [... beer]"), t("beer"));
        assert_eq!(tin("AT LEAST 100% OF [, t1]"), t("t1"));
        assert_eq!(tin("AT LEAST 67% OF [, t1 t2]"), And(terms(&["t1", "t2"])));
        assert_eq!(refusal("AT LEAST 1 OF [,]").0, "tinql-empty");
        assert_eq!(tin("AT LEAST 2 OF [beer beer wine]"), at_least(2, terms(&["beer", "beer", "wine"])));
        assert_eq!(tin("AT LEAST 4294967295% OF [a b]"), at_least(85899346, terms(&["a", "b"])));
        assert_eq!(weights("x OR AT LEAST 4 OF [a b c]"), w(&[("x", 1.0), ("a", 1.0), ("b", 1.0), ("c", 1.0)]));
        let stop: Analyzer = "standard stop=english".parse().unwrap();
        let stopped = |text: &str| with(&stop, PositionGaps::Collapse, text);
        assert_eq!(stopped("AT LEAST 1 OF [the cat]"), t("cat"));
        assert_eq!(stopped("AT LEAST 2 OF [the cat dog]"), And(terms(&["cat", "dog"])));
        assert_eq!(stopped("AT LEAST 1 OF [the a]"), Or(vec![]));
        let fuzzy = Fuzzy { term: "t5".into(), distance: 2, prefix: 1, transpositions: false };
        assert_eq!(
            tin("AT LEAST 1 OF [\"t1 t2\" t3 THEN/0 t4 t5~2]"),
            Or(vec![Phrase(vec!["t1".into(), "t2".into()]), Phrase(vec!["t3".into(), "t4".into()]), Or(vec![t("t5"), un(fuzzy, 36..40)])])
        );
        assert_eq!(tin("t1 AND NOT AT LEAST 2 OF [t2 t3 t4]"), And(vec![t("t1"), Not(Box::new(at_least(2, terms(&["t2", "t3", "t4"]))))]));
        // an item with tokens that matches nothing counts, then leaves the kids
        assert_eq!(tin("AT LEAST 50% OF [x y (AT LEAST 3 OF [a b])]"), at_least(2, vec![t("x"), t("y"), at_least(3, terms(&["a", "b"]))]));
        assert_eq!(tin("(AT LEAST 2 OF [x (AT LEAST 3 OF [a b]) y]) NEAR/5 z"), sp(g(0, 5, Span::Unordered(vec![Span::Unordered(vec![sl("x"), sl("y")]), sl("z")]))));
    }

    #[test]
    fn lowering_at_least_in_spans() {
        let u = |x: &str, at: Range<usize>| Span::Slot(un(t(x), at));
        let un_ = |ks: Vec<Span>| Span::Unordered(ks);
        assert_eq!(
            tin("(AT LEAST 2 OF [t1 t2 t3]) NEAR/5 t4"),
            sp(g(0, 5, un_(vec![Span::Or(vec![un_(vec![sl("t1"), sl("t2")]), un_(vec![u("t1", 16..18), sl("t3")]), un_(vec![u("t2", 19..21), u("t3", 22..24)])]), sl("t4")])))
        );
        assert_eq!(tin("(AT LEAST 1 OF [t1 t2]) NEAR/5 t4"), sp(g(0, 5, un_(vec![Span::Or(vec![sl("t1"), sl("t2")]), sl("t4")]))));
        assert_eq!(tin("(AT LEAST 2 OF [t1 t2]) NEAR/5 t4"), sp(g(0, 5, un_(vec![un_(vec![sl("t1"), sl("t2")]), sl("t4")]))));
        for text in ["(AT LEAST 0 OF [t1 t2]) NEAR/5 t4", "(AT LEAST 3 OF [t1 t2]) NEAR/5 t4"] {
            assert_eq!(tin(text), sp(g(0, 5, un_(vec![Span::Empty, sl("t4")]))), "{text}");
        }
        tin("(AT LEAST 2 OF [a b c d e f g h]) WITHIN 20"); // 28 combinations
        tin("(AT LEAST 7 OF [a b c d e f g h]) NEAR/3 x"); // 8 combinations of 7, compiled (ruling 12)
        let (id, span, vals) = values("(AT LEAST 4 OF [a b c d e f g h i]) WITHIN 20");
        assert_eq!((id, span, vals), ("tinql-at-least-too-wide", 1..34, vec![("combinations", "126".to_string())]));
        let (id, span, vals) = values("(AT LEAST 2 OF [a* b* c* d* e* f* g* h* i* j*]) NEAR/5 x");
        assert_eq!((id, span, vals), ("tinql-at-least-too-wide", 1..46, vec![("combinations", "45".to_string()), ("patterns", "90".to_string())]));
        assert_eq!(binomial(100, 50), 100891344545564193334812497256);
        assert!(binomial(200, 100) == u128::MAX, "saturates");
    }

    #[test]
    fn at_least_too_wide_agrees_with_compile() {
        struct R(u64);
        impl R {
            fn next(&mut self, n: u64) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0 % n
            }
        }
        let mut r = R(19);
        let (mut wide, mut ok) = (0, 0);
        for _ in 0..2_000 {
            let (min, n) = (1 + r.next(9), 2 + r.next(9));
            let mut pats = 0u128;
            let items: Vec<String> = (0..n)
                .map(|i| match r.next(3) {
                    0 => {
                        pats += 1;
                        if r.next(2) == 0 { format!("t{i}*") } else { format!("t?{i}") }
                    }
                    _ => format!("w{i}"),
                })
                .collect();
            let al = format!("(AT LEAST {min} OF [{}])", items.join(" "));
            let text = match r.next(6) {
                0 => format!("{al} NEAR/3 x"),
                1 => format!("x THEN/2 {al}"),
                2 => format!("\"x [{}]\"", format!("AT LEAST {min} OF [{}]", items.join(" "))),
                3 => format!("{al} WITHIN 30"),
                4 => format!("{al} IN FIRST 20 WORDS"),
                _ => format!("(x NEAR/9 {al}) ENCLOSES y"),
            };
            let combos = if min >= 2 && min < n { binomial(n, min) } else { 0 };
            let copies = if combos > 0 { binomial(n - 1, min - 1) } else { 1 };
            let refuse = combos > 64 || pats * copies > 64;
            match parse(&ws(), PositionGaps::Collapse, &text, &TinqlOptions { positions: true, ..Default::default() }) {
                Ok(q) => {
                    assert!(!refuse, "{text}: lowered, expected tinql-at-least-too-wide");
                    q.check().unwrap();
                    ok += 1;
                }
                Err(e) => {
                    assert!(refuse, "{text}: {e}");
                    assert!(matches!(crate::diagnostic(&e), Some(Diagnostic::Refused { id: "tinql-at-least-too-wide", .. })), "{text}: {e}");
                    wide += 1;
                }
            }
        }
        assert!(wide > 200 && ok > 800, "{wide} refused, {ok} lowered");
    }

    #[test]
    fn weights_examples() {
        assert_eq!(weights("\"craft beer\"^3 OR (craft NEAR/5 beer)"), w(&[("craft", 4.0), ("beer", 4.0)]));
        assert_eq!(weights("\"to be or not to be\"^2"), w(&[("to", 4.0), ("be", 4.0), ("or", 2.0), ("not", 2.0)]));
        assert_eq!(weights("apple apple"), w(&[("apple", 2.0)]));
        assert_eq!(weights("(apple NEAR/5 pie) NOT ENCLOSES apple^2"), w(&[("apple", 1.0), ("pie", 1.0)]));
        assert_eq!(weights("AT LEAST 2 OF [a^2 b a]"), w(&[("a", 3.0), ("b", 1.0)]));
        assert_eq!(weights("(AT LEAST 2 OF [a b c]) NEAR/5 d"), w(&[("a", 1.0), ("b", 1.0), ("c", 1.0), ("d", 1.0)]));
        assert_eq!(weights("(AT LEAST 2 OF [be be or]) NEAR/3 to"), w(&[("be", 2.0), ("or", 1.0), ("to", 1.0)]));
        assert_eq!(weights("(AT LEAST 2 OF [be^2 be or]) NEAR/3 to"), w(&[("be", 3.0), ("or", 1.0), ("to", 1.0)]));
        assert_eq!(leaf("(AT LEAST 2 OF [be^2 be or]) NEAR/3 to").0.pinned_terms(), ["be"].into_iter().collect::<std::collections::HashSet<_>>());
        assert_eq!(weights("beer~2^3"), w(&[("beer", 3.0)]));
        assert_eq!(weights("t1 AND NOT t2^2"), w(&[("t1", 1.0)]));
    }

    /// `(AT LEAST n OF [..]) NEAR/k x` lowers to the `Or` of the `Unordered` of every
    /// `n`-combination in Lead's order, each item's copies after its first unscored, and its
    /// program finds what `span::brute` finds on random rows (the copies group with their items).
    #[test]
    fn span_at_least_equals_brute() {
        use crate::span::{brute, Scratch};
        struct R(u64);
        impl R {
            fn next(&mut self, n: u64) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0 % n
            }
        }
        let mut r = R(41);
        let mut scratch = Scratch::default();
        let mut hits = 0;
        for _ in 0..500 {
            let n = 2 + r.next(4) as usize;
            let min = 2 + r.next(n as u64 - 1) as usize; // 2..=n
            let items: Vec<String> = (0..n).map(|_| format!("w{}", r.next(3))).collect();
            let k = r.next(5);
            let text = format!("(AT LEAST {min} OF [{}]) NEAR/{k} x", items.join(" "));
            let q = parse(&ws(), PositionGaps::Collapse, &text, &TinqlOptions { positions: true, ..Default::default() }).unwrap();
            // the hand-built span: combinations in lexicographic order, copies unscored
            let start = text.find('[').unwrap() + 1;
            let mut spans = Vec::new();
            let mut at = start;
            for w in &items {
                spans.push(at..at + w.len());
                at += w.len() + 1;
            }
            let mut seen = vec![false; n];
            let mut alts = Vec::new();
            let mut idx: Vec<usize> = (0..min).collect();
            loop {
                alts.push(Span::Unordered(idx.iter().map(|&i| match std::mem::replace(&mut seen[i], true) {
                    false => sl(&items[i]),
                    true => Span::Slot(un(t(&items[i]), spans[i].clone())),
                }).collect()));
                let Some(j) = (0..min).rev().find(|&j| idx[j] < n - min + j) else { break };
                idx[j] += 1;
                for m in j + 1..min {
                    idx[m] = idx[m - 1] + 1;
                }
            }
            let al = if alts.len() == 1 { alts.pop().unwrap() } else { Span::Or(alts) };
            let want = Span::Gaps { lo: 0, hi: k as u32, inner: Box::new(Span::Unordered(vec![al, sl("x")])) };
            assert_eq!(q, Query::Span(Box::new(want)), "{text}");
            let Query::Span(s) = &q else { unreachable!() };
            let names = ["w0", "w1", "w2", "x"];
            let p = s.compile(&mut |q| {
                let mut q = q;
                while let Query::Unscored { inner, .. } = q {
                    q = inner;
                }
                let Query::Term(t) = q else { panic!("terms only: {q:?}") };
                names.iter().position(|n| n == t).unwrap()
            }).unwrap();
            for _ in 0..200 {
                let extent = 1 + r.next(10) as u32;
                let mut lists = vec![Vec::new(); 4];
                for pos in 0..extent {
                    lists[r.next(4) as usize].push(pos);
                }
                let pos = |k: usize| lists[k].as_slice();
                let got = p.eval(&mut scratch, &pos, extent, extent);
                assert_eq!(got, !brute(&p, &pos, extent, extent).is_empty(), "{text} {lists:?}");
                hits += got as usize;
            }
        }
        assert!(hits > 5_000, "only {hits} rows matched");
        // two distinct `a`s for the combination {0, 2}
        let m = tin("(AT LEAST 2 OF [a b a]) NEAR/5 x").matcher().unwrap();
        assert!(!m.matches(&ws(), "a x").unwrap());
        assert!(m.matches(&ws(), "a a x").unwrap());
    }

    #[test]
    fn numbers_and_suffixes() {
        let fz = |d: u32, p: u32, at| Or(vec![t("t"), un(Fuzzy { term: "t".into(), distance: d, prefix: p, transpositions: false }, at)]);
        assert_eq!(tin("t~2"), fz(2, 1, 0..3));
        assert_eq!(tin("t~0:2"), fz(2, 0, 0..5));
        assert_eq!(tin("\"a b\"~2"), sp(g(0, 2, o(vec![sl("a"), sl("b")]))));
        for bad in ["t~", "\"a b\" ~2", "a IN FIRST 10 %", "t~x"] {
            assert_eq!(refusal(bad).0, "tinql-syntax-error", "{bad}");
        }
        assert_eq!(refusal("t~4294967296"), ("tinql-number-out-of-range", 2..12));
        assert_eq!(refusal("a NEAR/4294967296 b").0, "tinql-number-out-of-range");
        for text in ["apple^2", "\"x\"^1.5", "\"big bad\"~2^1.5", "(a)^3", "AT LEAST 2 OF [a b]"] {
            tin(text);
        }
        assert_eq!(refusal("a^1e5"), ("tinql-boost-out-of-range", 1..5));
        assert_eq!(refusal("apple^").0, "tinql-syntax-error");
    }

    #[test]
    fn error_spans() {
        assert_eq!(refusal("NOT t1"), ("tinql-syntax-error", 0..3));
        assert_eq!(refusal("t1 :tag"), ("tinql-syntax-error", 3..7));
        assert_eq!(tin("t1 AND :tag"), And(vec![t("t1"), t(":tag")]));
        assert_eq!(refusal("\"\""), ("tinql-empty", 0..2));
        assert_eq!(refusal("\"[]\"").0, "tinql-empty");
        assert_eq!(refusal("a ENCLOSES b ENCLOSES c").0, "tinql-syntax-error");
        assert_eq!(refusal("é NEAR/3 ban* TO cat"), ("tinql-wildcard-in-range", 10..14));
        assert_eq!(refusal("t1 NEAR/3 *"), ("tinql-match-all-in-span", 10..11));
        assert_eq!(refusal("\"[*] a\"").0, "tinql-match-all-in-span");
        assert_eq!(refusal("abcdefghijklmnopq*"), ("tinql-literal-split", 0..18));
        assert_eq!(refusal_with(&Analyzer::default(), "wi-fi TO z"), ("tinql-bad-range-bound", 0..5));
        assert_eq!(refusal("é a)").0, "tinql-syntax-error");
        assert_eq!(refusal("(a").0, "tinql-syntax-error");
        assert_eq!(refusal("a AND").0, "tinql-syntax-error");
    }

    #[test]
    fn pathological_text_is_refused() {
        let run = || {
            let deep = |open: &str, close: &str| format!("{}a{}", open.repeat(10_000), close.repeat(10_000));
            let texts = [deep("(", ")"), deep("[", "]"), format!("\"{}a{}\"", "[".repeat(10_000), "]".repeat(10_000)), format!("{}\"[{}a{}]\"{}", "(".repeat(59), "[".repeat(59), "]".repeat(59), ")".repeat(59)), "a NEAR/1 ".repeat(120_000) + "a", format!("MATCHES {}", "(".repeat(10_000)), format!("\"{}a\"", "a _ ".repeat(50_000))];
            for text in texts {
                let t0 = std::time::Instant::now();
                let e = parse(&ws(), PositionGaps::Collapse, &text, &TinqlOptions::default()).expect_err(&text[..30]);
                let id = match crate::diagnostic(&e) {
                    Some(Diagnostic::Refused { id, .. }) => *id,
                    _ => "",
                };
                let want = if text.starts_with("MATCHES") { "tinql-bad-regex" } else { "query-too-deep" };
                assert_eq!(id, want, "{:.30}", text);
                assert!(t0.elapsed().as_secs_f64() < 2.0, "{:.30}", text);
            }
        };
        // a quarter of Postgres's default max_stack_depth (2 MB)
        std::thread::Builder::new().stack_size(512 << 10).spawn(run).unwrap().join().unwrap();
        // regex groups don't count toward the query's depth: the regex crate bounds them
        tin(&format!("MATCHES {}a{}", "(".repeat(100), ")".repeat(100)));
    }

    #[test]
    fn literals_are_not_stemmed_and_stopwords_drop() {
        let a: Analyzer = "standard stem=english stop=english".parse().unwrap();
        let q = |s: &str| with(&a, PositionGaps::Collapse, s);
        let fz = Fuzzy { term: "running".into(), distance: 1, prefix: 1, transpositions: false };
        assert_eq!(q("running~1"), Or(vec![t("running"), un(fz, 0..9)]));
        assert_eq!(q("running TO z"), un(Query::Range { lower: Some("running".into()), upper: Some("z".into()) }, 0..12));
        assert_eq!(q("running*"), un(Prefix("running".into()), 0..8));
        assert_eq!(q("running"), t("run")); // a plain word is stemmed
        // a dropped side of a relation: a positive relation keeps the other side
        assert_eq!(q("the ENCLOSES cat"), t("cat"));
        assert_eq!(q("cat ENCLOSES the"), t("cat"));
        assert_eq!(q("the NOT ENCLOSES cat"), Or(vec![]));
        assert_eq!(q("the NEAR/2 cat"), t("cat"));
        assert_eq!(q("foo-*-bar"), Or(vec![]));
        // a phrase slot of stopwords alone drops out; one that matches nothing doesn't
        assert_eq!(q("\"cat [the] dog\""), Phrase(vec!["cat".into(), "dog".into()]));
        assert_eq!(q("\"cat [the] _ dog\""), sp(g(1, 1, o(vec![sl("cat"), sl("dog")]))));
        assert_eq!(q("\"cat [!!] dog\""), sp(g(0, 0, o(vec![sl("cat"), Span::Empty, sl("dog")]))));
    }

    #[test]
    fn lowering_words() {
        let stop: Analyzer = "standard stop=english".parse().unwrap();
        let a = Analyzer::default();
        assert_eq!(with(&a, PositionGaps::Collapse, "wi-fi"), Phrase(vec!["wi".into(), "fi".into()]));
        assert_eq!(with(&stop, PositionGaps::Collapse, "the cat"), t("cat"));
        assert_eq!(with(&stop, PositionGaps::Collapse, "the"), Or(vec![]));
        assert_eq!(with(&a, PositionGaps::Collapse, ","), Or(vec![]));
        assert_eq!(with(&a, PositionGaps::Collapse, "t1 AND ,"), And(vec![t("t1"), Or(vec![])]));
        assert_eq!(with(&a, PositionGaps::Collapse, "t1 AND NOT ,"), And(vec![t("t1"), Not(Box::new(Or(vec![])))]));
        assert_eq!(with(&a, PositionGaps::Collapse, "t1 OR ,"), Or(vec![t("t1"), Or(vec![])]));
        assert_eq!(tin("INSIDE OR t1"), Or(vec![t("INSIDE"), t("t1")]));
    }

    #[test]
    fn lowering_phrases() {
        assert_eq!(tin("\"a b c\""), Phrase(vec!["a".into(), "b".into(), "c".into()]));
        assert_eq!(tin("\"a _ b __ c\""), sp(g(2, 2, o(vec![g(1, 1, o(vec![sl("a"), sl("b")])), sl("c")]))));
        assert_eq!(tin("\"a _ b\"~1"), sp(g(1, 2, o(vec![sl("a"), sl("b")]))));
        assert_eq!(tin("\"a _ b __ c\"~1"), sp(g(3, 4, o(vec![sl("a"), sl("b"), sl("c")]))));
        let stop: Analyzer = "standard stop=english".parse().unwrap();
        assert_eq!(with(&stop, PositionGaps::Preserve, "\"running the cat\""), sp(g(1, 1, o(vec![sl("running"), sl("cat")]))));
        assert_eq!(with(&stop, PositionGaps::Collapse, "\"running the cat\""), Phrase(vec!["running".into(), "cat".into()]));
        assert_eq!(with(&stop, PositionGaps::Preserve, "\"running the cat\"~1"), sp(g(1, 2, o(vec![sl("running"), sl("cat")]))));
        let a = Analyzer::default();
        assert_eq!(with(&a, PositionGaps::Collapse, "\"big [wi-fi] wolf\""), sp(g(0, 0, o(vec![sl("big"), g(0, 0, o(vec![sl("wi"), sl("fi")])), sl("wolf")]))));
        let alt = Span::Or(vec![g(0, 3, Span::Unordered(vec![sl("A"), sl("B")])), g(0, 0, o(vec![sl("C"), sl("D")]))]);
        assert_eq!(tin("\"[A NEAR/3 B C THEN/0 D] wolf\""), sp(g(0, 0, o(vec![alt, sl("wolf")]))));
        assert_eq!(tin("\"_ t1\""), t("t1"));
        assert_eq!(tin("\"_\""), Or(vec![]));
        assert_eq!(tin("\"[t1 t2]\""), Or(vec![t("t1"), t("t2")]));
        assert_eq!(tin("\"[t1,t2] t3\""), sp(g(0, 0, o(vec![Span::Or(vec![sl("t1"), sl("t2")]), sl("t3")]))));
        assert_eq!(tin("\"AND * ?\""), Phrase(vec!["AND".into(), "*".into(), "?".into()]));
    }

    #[test]
    fn lowering_patterns() {
        let a = Analyzer::default();
        let q = |s: &str| with(&a, PositionGaps::Collapse, s);
        assert_eq!(q("inter*"), un(Prefix("inter".into()), 0..6));
        assert_eq!(q("Inter*"), un(Prefix("inter".into()), 0..6));
        assert_eq!(q("*tion"), un(Regex("(?s).*tion".into()), 0..5));
        assert_eq!(q("t?1"), un(Regex("(?s)t.1".into()), 0..3));
        assert_eq!(q("e-mail*"), sp(g(0, 0, o(vec![sl("e"), Span::Slot(un(Prefix("mail".into()), 0..7))]))));
        assert_eq!(q("?wi-fi"), sp(g(0, 0, o(vec![Span::Slot(un(Regex("(?s).wi".into()), 0..6)), sl("fi")]))));
        assert_eq!(q("e-mail*tail"), sp(g(0, 0, o(vec![sl("e"), Span::Slot(un(Regex("(?s)mail.*tail".into()), 0..11))]))));
        assert_eq!(q("@*"), Or(vec![]));
        assert_eq!(q("a.b?"), un(Regex("(?s)a\\.b.".into()), 0..4));
        let fz = Fuzzy { term: "colour".into(), distance: 2, prefix: 1, transpositions: true };
        let opts = TinqlOptions { fuzzy_transpositions: true, ..Default::default() };
        assert_eq!(parse(&a, PositionGaps::Collapse, "Colour~2", &opts).unwrap(), Or(vec![t("colour"), un(fz, 0..8)]));
        let e = Fuzzy { term: "mail".into(), distance: 1, prefix: 1, transpositions: false };
        assert_eq!(q("e-mail~1"), sp(g(0, 0, o(vec![sl("e"), Span::Slot(Or(vec![t("mail"), un(e, 0..8)]))]))));
        let r = |lo: Option<&str>, hi: Option<&str>, at| un(Query::Range { lower: lo.map(Into::into), upper: hi.map(Into::into) }, at);
        assert_eq!(q("a TO c"), r(Some("a"), Some("c"), 0..6));
        assert_eq!(q("* TO B"), r(None, Some("b"), 0..6));
        assert_eq!(q("a TO *"), r(Some("a"), None, 0..6));
        assert_eq!(q("* TO *"), r(None, None, 0..6));
        assert_eq!(q("*"), un(AnyTerm, 0..1));
        assert_eq!(q("* AND NOT t1"), And(vec![un(AnyTerm, 0..1), Not(Box::new(t("t1")))]));
        assert_eq!(q("* NOT ENCLOSES t1"), sp(Span::NotContaining(Box::new(Span::Whole), Box::new(sl("t1")))));
    }

    #[test]
    fn lowering_spans() {
        let b = Box::new;
        assert_eq!(tin("a THEN/3 b"), sp(g(0, 3, o(vec![sl("a"), sl("b")]))));
        assert_eq!(tin("(t1 AND t2) NEAR/3 t3"), sp(g(0, 3, Span::Unordered(vec![Span::Unordered(vec![sl("t1"), sl("t2")]), sl("t3")]))));
        assert_eq!(tin("(t1 AND NOT t2) NEAR/3 t3"), sp(g(0, 3, Span::Unordered(vec![Span::NotContaining(b(sl("t1")), b(sl("t2"))), sl("t3")]))));
        assert_eq!(tin("t3 ENCLOSED BY (t1 NEAR/10 t2)"), sp(Span::ContainedBy(b(sl("t3")), b(g(0, 10, Span::Unordered(vec![sl("t1"), sl("t2")]))))));
        assert_eq!(tin("t1 NOT OVERLAPPING t2"), sp(Span::NonOverlapping(b(sl("t1")), b(sl("t2")))));
        assert_eq!(tin("t1 BEFORE t2"), sp(Span::Before(b(sl("t1")), b(sl("t2")))));
        assert_eq!(tin("t1 AFTER t2"), sp(Span::After(b(sl("t1")), b(sl("t2")))));
        assert_eq!(tin("t1 IN FIRST 25%"), sp(Span::Window(PosFilter::FirstPct(25), b(sl("t1")))));
        assert_eq!(tin("t1 IN LAST 2 WORDS"), sp(Span::Window(PosFilter::LastWords(2), b(sl("t1")))));
        assert_eq!(tin("t1 IN MIDDLE 50%"), sp(Span::Window(PosFilter::MiddlePct(50), b(sl("t1")))));
        assert_eq!(tin("t1 IN WORDS 2 TO 4"), sp(Span::Window(PosFilter::Words(2, 4), b(sl("t1")))));
        assert_eq!(tin("t1 IN FIRST 3 WORDS AND t2"), And(vec![sp(Span::Window(PosFilter::FirstWords(3), b(sl("t1")))), t("t2")]));
        assert_eq!(tin("(t1 NEAR/10 t2) WITHIN 4"), sp(Span::MaxWidth(4, b(g(0, 10, Span::Unordered(vec![sl("t1"), sl("t2")]))))));
    }

    /// A one-position stack follows the field's positions flag (no analyzer here stacks tokens,
    /// so the stack is built by hand).
    #[test]
    fn stacked_tokens_follow_positions() {
        let stack = chain(elements(&[("a".into(), 3), ("b".into(), 3)]), None);
        assert_eq!(stack, Span::AllAt(vec![t("a"), t("b")]));
        assert_eq!(plain(&stack, false), Some(And(vec![t("a"), t("b")])));
        assert_eq!(plain(&stack, true), None); // stays a span: one shared position
        let opts = TinqlOptions::for_field(&{
            let mut f = crate::FieldSpec::new(Analyzer::default());
            f.positions = true;
            f
        });
        assert_eq!((opts.positions, opts.index_max_token, opts.fuzzy_transpositions), (true, Some(256), false));
    }

    #[test]
    fn numbers_at_u32_max() {
        for text in ["a NEAR/4294967295 b", "a IN FIRST 4294967295%", "a IN MIDDLE 4294967295%", "t~0:4294967295", "t~4294967295:0", "a WITHIN 0", "\"a b\"~4294967295", "\"a _ b\"~4294967295", "a IN WORDS 4294967295 TO 4294967295"] {
            tin(text);
        }
    }
}
