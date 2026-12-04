//! TIN's query language, the part of it this engine answers (`Query::parse_tin`).
//!
//! Precedence, loosest first: `OR`, then AND (written or implied by juxtaposition), then
//! `AND NOT`; all left-associative. Keywords count only in upper case: `and` is a term. `NOT` exists
//! only as `AND NOT`. `-` is not negation. Every other TIN construct is refused with an error that
//! names it, before any analysis, so a valid TIN query never runs with another meaning.

use std::io;

use crate::{Analyzer, Query};

/// Deepest nesting of parentheses and brackets: deeper is refused rather than risk the stack.
const MAX_DEPTH: usize = 60;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tok<'a> {
    Open,
    Close,
    LBracket,
    RBracket,
    Comma,
    And,
    Or,
    Not,
    Word(&'a str),
}

pub(crate) fn parse(analyzer: &Analyzer, text: &str) -> io::Result<Query> {
    let toks = tokens(text)?;
    // a token is a slice of the text: where it stands
    let spans = toks.iter().map(|(_, w)| w.as_ptr() as usize - text.as_ptr() as usize..w.as_ptr() as usize - text.as_ptr() as usize + w.len()).collect();
    let mut p = Parser { toks: toks.into_iter().map(|t| t.0).collect(), spans, end: text.len(), pos: 0, analyzer, depth: 0 };
    let q = if p.toks.is_empty() { None } else { p.or()? };
    if let Some(t) = p.peek() {
        return Err(p.bad(format!("unexpected {} in query", describe(t))));
    }
    let q = q.unwrap_or(Query::Or(vec![]));
    q.check()?;
    Ok(q)
}

/// A TIN construct the engine doesn't answer yet, at `span` of the query text.
fn unsupported(what: &str, span: Option<std::ops::Range<usize>>) -> io::Error {
    crate::refused(io::ErrorKind::InvalidInput, "tinql-unsupported-construct", format!("{what} not supported yet"), span)
}

/// Splits `text` into tokens, each with its slice of `text`, refusing every TIN construct the
/// engine doesn't answer.
fn tokens(text: &str) -> io::Result<Vec<(Tok<'_>, &str)>> {
    if text.contains('"') {
        return Err(unsupported("phrases (\"...\") are", text.find('"').map(|at| at..at + 1)));
    }
    let mut toks = Vec::new();
    let mut in_list = false; // commas separate words only inside [ ]: elsewhere `1,000` is a word
    for chunk in text.split(char::is_whitespace).filter(|c| !c.is_empty()) {
        let mut rest = chunk;
        while !rest.is_empty() {
            let end = match in_list {
                true => rest.find(['(', ')', '[', ']', ',']),
                false => rest.find(['(', ')', '[', ']']),
            };
            let end = end.unwrap_or(rest.len());
            let (word, after) = if end == 0 { rest.split_at(rest.chars().next().map_or(1, char::len_utf8)) } else { rest.split_at(end) };
            toks.push((match word {
                "(" => Tok::Open,
                ")" => Tok::Close,
                "[" => {
                    in_list = true;
                    Tok::LBracket
                }
                "]" => {
                    in_list = false;
                    Tok::RBracket
                }
                "," => Tok::Comma,
                "AND" => Tok::And,
                "OR" => Tok::Or,
                "NOT" => Tok::Not,
                w => Tok::Word(w),
            }, word));
            rest = after;
        }
    }
    // keyword constructs, refused wherever they stand
    let word = |i: usize| match toks.get(i) {
        Some((Tok::Word(w), _)) => Some(*w),
        _ => None,
    };
    for i in 0..toks.len() {
        let Some(w) = word(i) else { continue };
        let keyword = |k: &str| w == k || w.strip_prefix(k).is_some_and(|r| r.starts_with('/'));
        let refused = match w {
            "TO" => Some("ranges (TO) are"),
            "MATCHES" => Some("MATCHES is"),
            "WITHIN" => Some("WITHIN is"),
            "ENCLOSES" | "INSIDE" | "OVERLAPS" | "CONTAINING" => Some("span relations (ENCLOSES, INSIDE, OVERLAPS, CONTAINING) are"),
            "IN" if matches!(word(i + 1), Some("FIRST" | "LAST" | "MIDDLE")) => Some("IN FIRST, IN LAST and IN MIDDLE are"),
            "AT" if word(i + 1) == Some("LEAST") => Some("AT LEAST n OF is"),
            _ if keyword("THEN") => Some("THEN is"),
            _ if keyword("NEAR") => Some("NEAR is"),
            _ => None,
        };
        // a word is a slice of the text: where it stands
        let span = || Some(w.as_ptr() as usize - text.as_ptr() as usize..w.as_ptr() as usize - text.as_ptr() as usize + w.len());
        if let Some(what) = refused {
            return Err(unsupported(what, span()));
        }
        for (c, what) in [('*', "wildcards and prefixes (*) are"), ('?', "wildcards (?) are"), ('~', "fuzzy terms and slop (~) are"), ('^', "boosts (^) are"), ('_', "adjacent words (_) are")] {
            if w.contains(c) {
                return Err(unsupported(what, span()));
            }
        }
    }
    Ok(toks)
}

fn describe(t: Tok) -> String {
    match t {
        Tok::Open => "'('".into(),
        Tok::Close => "')'".into(),
        Tok::LBracket => "'['".into(),
        Tok::RBracket => "']'".into(),
        Tok::Comma => "','".into(),
        Tok::And => "AND".into(),
        Tok::Or => "OR".into(),
        Tok::Not => "NOT".into(),
        Tok::Word(w) => format!("{w:?}"),
    }
}

/// Recursive descent; each rule returns None for a part that analyzed to nothing.
struct Parser<'a> {
    toks: Vec<Tok<'a>>,
    spans: Vec<std::ops::Range<usize>>, // each token's bytes in the text
    end: usize,                         // the text's length: where a missing token would stand
    pos: usize,
    analyzer: &'a Analyzer,
    depth: usize,
}

impl<'a> Parser<'a> {
    /// A syntax error at the token at hand (or the text's end), with its span.
    fn bad(&self, msg: impl Into<String>) -> io::Error {
        let span = self.spans.get(self.pos).cloned().unwrap_or(self.end..self.end);
        crate::refused(io::ErrorKind::InvalidInput, "tinql-syntax-error", msg, Some(span))
    }

    fn peek(&self) -> Option<Tok<'a>> {
        self.toks.get(self.pos).copied()
    }

    fn eat(&mut self, t: Tok) -> bool {
        let found = self.peek() == Some(t);
        self.pos += found as usize;
        found
    }

    fn expect(&mut self, t: Tok, what: &str) -> io::Result<()> {
        match self.eat(t) {
            true => Ok(()),
            false => Err(self.bad(format!("{what} in query"))),
        }
    }

    /// Whether the next token can start an operand: what juxtaposition ANDs.
    fn operand_next(&self) -> bool {
        matches!(self.peek(), Some(Tok::Open | Tok::LBracket | Tok::Word(_) | Tok::Not))
    }

    /// or := and ("OR" and)*
    fn or(&mut self) -> io::Result<Option<Query>> {
        let mut kids: Vec<Query> = self.and()?.into_iter().collect();
        while self.eat(Tok::Or) {
            kids.extend(self.and()?);
        }
        Ok(join(kids, Query::Or))
    }

    /// and := andnot (["AND"] andnot)*
    fn and(&mut self) -> io::Result<Option<Query>> {
        let mut kids = Vec::new();
        push_and(&mut kids, self.and_not()?);
        while self.eat(Tok::And) || self.operand_next() {
            push_and(&mut kids, self.and_not()?);
        }
        Ok(join(kids, Query::And))
    }

    /// andnot := unary ("AND" "NOT" unary)*
    fn and_not(&mut self) -> io::Result<Option<Query>> {
        let mut kids: Vec<Query> = Vec::new();
        push_and(&mut kids, self.unary()?);
        let mut nots = Vec::new();
        while self.peek() == Some(Tok::And) && self.toks.get(self.pos + 1) == Some(&Tok::Not) {
            self.pos += 2;
            nots.extend(self.unary()?.map(|q| Query::Not(Box::new(q))));
        }
        if nots.is_empty() {
            return Ok(join(kids, Query::And));
        }
        if kids.is_empty() {
            return Ok(Some(Query::Or(vec![]))); // nothing positive left to exclude from: matches nothing
        }
        kids.extend(nots);
        Ok(Some(Query::And(kids)))
    }

    /// unary := ["CONTAINS"] atom
    fn unary(&mut self) -> io::Result<Option<Query>> {
        match self.peek() {
            Some(Tok::Not) => Err(self.bad("NOT is only allowed as AND NOT")),
            Some(Tok::Word("CONTAINS")) => {
                self.pos += 1;
                self.atom()
            }
            _ => self.atom(),
        }
    }

    /// atom := "(" or ")" | "[" list "]" | "ALL" "OF" "[" list "]" | word
    fn atom(&mut self) -> io::Result<Option<Query>> {
        match self.peek() {
            Some(Tok::Open) => {
                self.pos += 1;
                self.deeper()?;
                if self.peek() == Some(Tok::Close) {
                    return Err(self.bad("empty parentheses in query"));
                }
                let q = self.or()?;
                self.expect(Tok::Close, "unbalanced '('")?;
                self.depth -= 1;
                Ok(q)
            }
            Some(Tok::LBracket) => self.list(Query::Or),
            Some(Tok::Word("ALL")) if self.toks.get(self.pos + 1) == Some(&Tok::Word("OF")) => {
                self.pos += 2;
                if self.peek() != Some(Tok::LBracket) {
                    return Err(self.bad("ALL OF needs a [list] after it"));
                }
                self.list(Query::And)
            }
            Some(Tok::Word(w)) => {
                self.pos += 1;
                self.word(w)
            }
            Some(t) => Err(self.bad(format!("{} needs something before it", describe(t)))),
            None => Err(self.bad("query ends where a term should be")),
        }
    }

    /// list := "[" word ([","] word)* "]", the words' terms joined by `kind`.
    fn list(&mut self, kind: fn(Vec<Query>) -> Query) -> io::Result<Option<Query>> {
        self.expect(Tok::LBracket, "expected '['")?;
        let mut kids = Vec::new();
        let mut words = 0;
        loop {
            match self.peek() {
                Some(Tok::Word(w)) => {
                    self.pos += 1;
                    words += 1;
                    kids.extend(self.word(w)?);
                }
                Some(Tok::Comma) => self.pos += 1,
                Some(Tok::RBracket) => {
                    self.pos += 1;
                    break;
                }
                Some(t) => return Err(self.bad(format!("only words may stand in [ ], not {}", describe(t)))),
                None => return Err(self.bad("unbalanced '[' in query")),
            }
        }
        if words == 0 {
            return Err(self.bad("empty [ ] in query"));
        }
        Ok(join(kids, kind))
    }

    /// A word's term, None if it has none; refused if it has several (TIN reads those as a phrase).
    fn word(&mut self, w: &str) -> io::Result<Option<Query>> {
        let mut terms = self.analyzer.terms(w);
        match terms.len() {
            0 => Ok(None),
            1 => Ok(terms.pop().map(Query::Term)),
            _ => Err(crate::refused(
                io::ErrorKind::InvalidInput,
                "tinql-unsupported-construct",
                format!("{w:?} is several terms, which TIN searches as a phrase; phrases are not supported yet: use {}", terms.join(" AND ")),
                self.spans.get(self.pos.saturating_sub(1)).cloned(), // the word just read
            )),
        }
    }

    fn deeper(&mut self) -> io::Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(crate::refused(io::ErrorKind::InvalidInput, "query-too-deep", format!("query nested deeper than {MAX_DEPTH}"), self.spans.get(self.pos.saturating_sub(1)).cloned()));
        }
        Ok(())
    }
}

/// Adds `q` to the children of an AND, flattening a nested AND (but keeping its NOTs inside it).
fn push_and(kids: &mut Vec<Query>, q: Option<Query>) {
    match q {
        Some(Query::And(qs)) => kids.extend(qs),
        Some(q) => kids.push(q),
        None => {}
    }
}

/// None for no parts, the part itself for one, `kind` of them for more.
fn join(mut kids: Vec<Query>, kind: fn(Vec<Query>) -> Query) -> Option<Query> {
    match kids.len() {
        0 => None,
        1 => kids.pop(),
        _ => Some(kind(kids)),
    }
}
