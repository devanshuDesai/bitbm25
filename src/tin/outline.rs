//! `explain_query`'s syntax (piece 4 part B): the parsed TINQL tree, each node's kind and byte
//! span in the query text, and each written word's tokens under the search analyzer and what it
//! became by query language's rules (a term, a phrase, nothing, or dropped).

use std::io;
use std::ops::Range;

use super::{Ast, Lexer, Lower, PPart, Parser, Rel, TinqlOptions};
use crate::span::Span;
use crate::{Analyzer, PositionGaps};

/// A query's syntax tree and its words.
#[derive(Clone, Debug, PartialEq)]
pub struct Outline {
    pub tree: OutlineNode,
    pub words: Vec<Word>,
}

/// One node of the syntax tree. A node the parser keeps no span for (a boolean, a list, a
/// proximity) spans its kids: from the first's start to the last's end.
#[derive(Clone, Debug, PartialEq)]
pub struct OutlineNode {
    pub kind: &'static str,
    pub span: Range<usize>,
    pub kids: Vec<OutlineNode>,
}

/// A written word: its text, span, the search analyzer's tokens, and what it became (`term`,
/// `phrase`, `nothing` or `dropped`) with the reason.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub span: Range<usize>,
    pub tokens: Vec<String>,
    pub became: &'static str,
    pub reason: String,
}

/// The outline of `text` as TINQL for a field searched with `analyzer` (its search analyzer):
/// the leaf's parse, so a whole-query constant (`(q)^=c`) is a node. Errors are the parse's.
pub fn outline(analyzer: &Analyzer, gaps: PositionGaps, text: &str, opts: &TinqlOptions) -> io::Result<Outline> {
    super::parse_leaf(analyzer, gaps, text, opts)?;
    let toks = Lexer { text, at: 0, depth: 0 }.tokens(false)?;
    let mut p = Parser { toks, at: 0, end: text.len(), depth: 0 };
    let low = Lower { search: analyzer, literal: Default::default(), gaps, opts, patterns: Default::default() };
    let mut words = Vec::new();
    let tree = match p.toks.is_empty() {
        true => OutlineNode { kind: "empty", span: 0..0, kids: Vec::new() },
        false => node(&p.or(true)?, &low, &mut words)?,
    };
    Ok(Outline { tree, words })
}

fn node(a: &Ast, low: &Lower, words: &mut Vec<Word>) -> io::Result<OutlineNode> {
    let kids = |v: &mut dyn Iterator<Item = &Ast>, words: &mut Vec<Word>| v.map(|k| node(k, low, words)).collect::<io::Result<Vec<_>>>();
    let (kind, span, kids): (&'static str, Option<Range<usize>>, Vec<OutlineNode>) = match a {
        Ast::Or(v) => ("or", None, kids(&mut v.iter(), words)?),
        Ast::And(v) => ("and", None, kids(&mut v.iter(), words)?),
        Ast::AndNot(p, n) => ("and_not", None, kids(&mut std::iter::once(&**p).chain(n.iter()), words)?),
        Ast::List { all, items } => (if *all { "all_of" } else { "list" }, None, kids(&mut items.iter(), words)?),
        Ast::Word(w, span) => {
            let kind = if w.fuzzy.is_some() { "fuzzy" } else if !w.wild.is_empty() { "pattern" } else { "word" };
            words.push(word(low, w, span)?);
            (kind, Some(span.clone()), Vec::new())
        }
        Ast::Phrase { parts, at, .. } => {
            let mut out = Vec::new();
            for p in parts {
                match p {
                    PPart::Words(ws) => {
                        words.extend(ws.iter().map(|(text, span)| phrase_word(low, text, span)));
                    }
                    PPart::Items(items) => out.extend(kids(&mut items.iter(), words)?),
                    PPart::Gap(_) | PPart::Slot(..) => {}
                }
            }
            ("phrase", Some(at.clone()), out)
        }
        Ast::Matches(_, span) => ("matches", Some(span.clone()), Vec::new()),
        Ast::Star(span) => ("star", Some(span.clone()), Vec::new()),
        Ast::Range(_, _, span) => ("range", Some(span.clone()), Vec::new()),
        Ast::Prox { then, l, r, .. } => (if *then { "then" } else { "near" }, None, kids(&mut [&**l, &**r].into_iter(), words)?),
        Ast::Within(_, x) => ("within", None, kids(&mut std::iter::once(&**x), words)?),
        Ast::Rel { op, not, l, r } => {
            let kind = match (op, not) {
                (Rel::Encloses, false) => "encloses",
                (Rel::Encloses, true) => "not_encloses",
                (Rel::EnclosedBy, false) => "enclosed_by",
                (Rel::EnclosedBy, true) => "not_enclosed_by",
                (Rel::Overlapping, false) => "overlapping",
                (Rel::Overlapping, true) => "not_overlapping",
                (Rel::Before, _) => "before",
                (Rel::After, _) => "after",
            };
            (kind, None, kids(&mut [&**l, &**r].into_iter(), words)?)
        }
        Ast::In(_, x) => ("in", None, kids(&mut std::iter::once(&**x), words)?),
        Ast::Boost { inner, at, .. } => ("boost", Some(at.clone()), kids(&mut std::iter::once(&**inner), words)?),
        Ast::Constant { inner, at, .. } => ("constant", Some(at.clone()), kids(&mut std::iter::once(&**inner), words)?),
        Ast::AtLeast { items, at, .. } => ("at_least", Some(at.clone()), kids(&mut items.iter().map(|(a, _)| a), words)?),
    };
    let span = span.unwrap_or_else(|| match (kids.first(), kids.last()) {
        (Some(f), Some(l)) => f.span.start..l.span.end,
        _ => 0..0,
    });
    Ok(OutlineNode { kind, span, kids })
}

/// A word outside a phrase, classified by the lowering itself (QL's rules: a word with no token
/// matches nothing; one of stopwords alone drops out; one position is a term; several, a phrase).
fn word(low: &Lower, w: &super::Word, span: &Range<usize>) -> io::Result<Word> {
    // the tokens, and how many positions they take (each literal token of a pattern or fuzzy
    // term is a position of its own)
    let (what, tokens, positions) = match (w.fuzzy.is_some(), w.wild.is_empty()) {
        (true, _) => {
            let t = low.literal().terms(&w.text);
            ("a fuzzy term", t.clone(), t.len())
        }
        (false, false) => {
            let stripped: String = w.text.char_indices().filter(|(i, _)| !w.wild.contains(i)).map(|(_, c)| c).collect();
            let t = low.literal().terms(&stripped);
            ("a pattern", t.clone(), t.len())
        }
        (false, true) => {
            let placed = low.placed(&w.text);
            let positions = placed.windows(2).filter(|p| p[0].1 != p[1].1).count() + 1;
            ("a word", placed.into_iter().map(|t| t.0).collect(), positions)
        }
    };
    let (became, reason): (&'static str, String) = match low.word(w, span)? {
        None => ("dropped", format!("{what} of stopwords alone: it drops out of the query")),
        Some(Span::Empty) => ("nothing", format!("{what} with no term: it matches nothing")),
        Some(_) if positions > 1 => ("phrase", format!("{what} of {positions} positions: a phrase of them")),
        Some(_) => ("term", format!("{what} at one position")),
    };
    Ok(Word { text: w.raw().to_string(), span: span.clone(), tokens, became, reason })
}

/// A word inside a phrase: its tokens alone (the phrase analyzes its run of words together); one
/// with none drops out of the phrase.
fn phrase_word(low: &Lower, text: &str, span: &Range<usize>) -> Word {
    let tokens: Vec<String> = low.placed(text).into_iter().map(|t| t.0).collect();
    let (became, reason) = match tokens.is_empty() {
        true => ("dropped", "no term (or stopwords alone): it drops out of the phrase"),
        false => ("phrase", "inside a phrase"),
    };
    Word { text: text.to_string(), span: span.clone(), tokens, became, reason: reason.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_spans() {
        let o = outline(&Analyzer::whitespace(), PositionGaps::Collapse, "apple AND \"fuji _ pie\"", &TinqlOptions::default()).unwrap();
        assert_eq!((o.tree.kind, o.tree.span.clone()), ("and", 0..22));
        assert_eq!(o.tree.kids.iter().map(|k| (k.kind, k.span.clone())).collect::<Vec<_>>(), [("word", 0..5), ("phrase", 10..22)]);
        assert_eq!(o.words.iter().map(|w| (w.text.as_str(), w.became)).collect::<Vec<_>>(), [("apple", "term"), ("fuji", "phrase"), ("pie", "phrase")]);
    }
}
