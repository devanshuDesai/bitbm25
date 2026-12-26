//! TINQL rendering of lowered queries, `$QUERY_LABEL`s and quoting (piece 4): what highlight tags
//! and `explain_query` show of a query.

use crate::{PosFilter, PositionGaps, Query, Span};

/// A lowered query as TINQL, in Lead's surface forms (its `fmt_expr` and `PhraseElement`):
/// terms as analyzed (`*` and `?` escaped); phrases quoted with `\` before `\ " [ ] _`, a gap as
/// `_`; prefixes, wildcards and regexes as `MATCHES <regex>` (a wildcard's regex as Lead
/// normalizes it: `*` to `.*`, `?` to `.`, the rest escaped; QL's `(?s)` dropped); fuzzy terms
/// `t~N` (prefix 1) or `t~P:N`; ranges `lo TO hi`, `*` for an open bound; span operators as TINQL
/// writes them. Lowering loses some spellings (where a slop phrase's gaps were; `AND` inside a
/// span reads `ALL OF`; tokens stacked at one position read `ALL OF [..]`), so the text is the
/// query's meaning, not always the text written.
pub fn render(q: &Query) -> String {
    let mut out = String::new();
    query(&mut out, q, 0);
    out
}

/// `$QUERY_LABEL` of one part's text, for a page's CSS: lower-cased, one `-` for each run of characters
/// outside `[a-z0-9]` between two inside it, none at the ends. Empty where nothing is inside.
pub fn label(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    let mut apart = false;
    for c in part.chars().flat_map(char::to_lowercase) {
        if !matches!(c, 'a'..='z' | '0'..='9') {
            apart = true;
            continue;
        }
        if std::mem::take(&mut apart) && !out.is_empty() {
            out.push('-');
        }
        out.push(c);
    }
    out
}

/// TIN's `maybe_quote`: `term` unchanged when TINQL reads it as one plain term of the same text
/// (QL's parser, through an analyzer that changes nothing: the literal tokenizer, no folding, the
/// longest token), else a quoted phrase with QL's phrase escapes; the empty string stays empty
/// (it matches nothing).
pub fn quote_term(term: &str) -> String {
    thread_local! {
        static IDENTITY: crate::Analyzer = "literal case=preserve accents=preserve maxtoken=2692".parse().expect("a valid analyzer");
    }
    if term.is_empty() {
        return String::new();
    }
    let plain = IDENTITY.with(|a| matches!(Query::parse_tin_field(a, PositionGaps::Collapse, term, &Default::default()), Ok(Query::Term(t)) if t == term));
    if plain { term.to_string() } else { format!("\"{}\"", phrase_escape(term)) }
}

/// QL's lowering of a fuzzy literal `t~N`, `Or[Term(t), Unscored(Fuzzy { term: t, .. })]`: the
/// `Fuzzy` node, when `qs` is that shape (ruling R32: one node, one part).
pub(crate) fn fuzzy_literal(qs: &[Query]) -> Option<&Query> {
    match qs {
        [Query::Term(t), Query::Unscored { inner, .. }] => match &**inner {
            f @ Query::Fuzzy { term, .. } if term == t => Some(f),
            _ => None,
        },
        _ => None,
    }
}

// Precedences, loosest first (Lead's `prec`): a child looser than its place is parenthesized.
const OR: u8 = 1;
const AND: u8 = 2;
const SPAN: u8 = 3;
const POSTFIX: u8 = 4;
const PRIMARY: u8 = 5;

fn phrase_escape(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    for c in t.chars() {
        if matches!(c, '\\' | '"' | '[' | ']' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn term(out: &mut String, t: &str) {
    for c in t.chars() {
        if c == '*' || c == '?' {
            out.push('\\');
        }
        out.push(c);
    }
}

/// `MATCHES <regex>`, ASCII whitespace escaped (Lead).
fn matches(out: &mut String, re: &str) {
    out.push_str("MATCHES ");
    for c in re.chars() {
        if c.is_ascii_whitespace() {
            out.push('\\');
        }
        out.push(c);
    }
}

/// Lead's wildcard normalization: `*` to `.*`, `?` to `.`, everything else a literal.
fn wildcard_regex(w: &str) -> String {
    let (mut re, mut lit) = (String::new(), String::new());
    for c in w.chars() {
        match c {
            '*' | '?' => {
                re += &regex_syntax::escape(&std::mem::take(&mut lit));
                re += if c == '*' { ".*" } else { "." };
            }
            c => lit.push(c),
        }
    }
    re + &regex_syntax::escape(&lit)
}

fn prec(q: &Query) -> u8 {
    match q {
        Query::Or(qs) if fuzzy_literal(qs).is_some() => PRIMARY,
        Query::Or(qs) | Query::And(qs) if qs.len() == 1 => prec(&qs[0]),
        Query::Or(_) => OR,
        Query::And(_) | Query::Not(_) => AND,
        Query::Range { .. } => SPAN,
        Query::Boost(..) => POSTFIX,
        Query::Unscored { inner, .. } => prec(inner),
        Query::Span(s) => span_prec(s),
        Query::Term(_) | Query::Phrase(_) | Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::All | Query::AnyTerm | Query::AtLeast { .. } => PRIMARY,
    }
}

fn span_prec(s: &Span) -> u8 {
    match s {
        Span::Slot(q) => prec(q),
        Span::AllAt(_) | Span::Whole | Span::Empty | Span::Or(_) | Span::Unordered(_) => PRIMARY,
        Span::Gaps { .. } if phrase_elems(s).is_some() => PRIMARY,
        Span::MaxWidth(..) | Span::Window(..) => POSTFIX,
        Span::Ordered(_) | Span::Gaps { .. } => SPAN,
        Span::Containing(..) | Span::ContainedBy(..) | Span::NotContaining(..) | Span::NotContainedBy(..) | Span::Overlapping(..) | Span::NonOverlapping(..) | Span::Before(..) | Span::After(..) => SPAN,
    }
}

fn query(out: &mut String, q: &Query, min: u8) {
    let paren = prec(q) < min;
    if paren {
        out.push('(');
    }
    match q {
        Query::Term(t) => term(out, t),
        Query::Phrase(ws) => {
            out.push('"');
            out.push_str(&ws.iter().map(|w| phrase_escape(w)).collect::<Vec<_>>().join(" "));
            out.push('"');
        }
        Query::Or(qs) => match fuzzy_literal(qs) {
            Some(f) => query(out, f, 0),
            None => join(out, qs, " OR ", OR, OR + 1),
        },
        Query::And(qs) => {
            let (pos, neg): (Vec<&Query>, Vec<&Query>) = qs.iter().partition(|q| !matches!(q, Query::Not(_)));
            for (i, q) in pos.iter().enumerate() {
                if i > 0 {
                    out.push_str(" AND ");
                }
                query(out, q, AND + 1);
            }
            for (i, q) in neg.iter().enumerate() {
                let Query::Not(x) = q else { continue };
                out.push_str(if pos.is_empty() && i == 0 { "NOT " } else { " AND NOT " });
                query(out, x, AND + 1);
            }
        }
        Query::Not(x) => {
            out.push_str("NOT ");
            query(out, x, AND + 1);
        }
        Query::Prefix(p) => matches(out, &format!("{}.*", regex_syntax::escape(p))),
        Query::Wildcard(w) => matches(out, &wildcard_regex(w)),
        Query::Regex(re) => matches(out, re.strip_prefix("(?s)").unwrap_or(re)),
        Query::Fuzzy { term: t, distance, prefix, .. } => {
            term(out, t);
            match prefix {
                1 => out.push_str(&format!("~{distance}")),
                p => out.push_str(&format!("~{p}:{distance}")),
            }
        }
        Query::Range { lower, upper } => out.push_str(&format!("{} TO {}", lower.as_deref().unwrap_or("*"), upper.as_deref().unwrap_or("*"))),
        Query::Boost(x, f) => {
            query(out, x, PRIMARY);
            match *f {
                f if f.fract() == 0.0 && (0.0..1e15).contains(&f) => out.push_str(&format!("^{}", f as u64)),
                f => out.push_str(&format!("^{f}")),
            }
        }
        Query::All | Query::AnyTerm => out.push('*'),
        // `min` as lowered (a percentage resolved, tokenless items dropped), so it reads back
        // to the same node
        Query::AtLeast { min, kids } => {
            out.push_str(&format!("AT LEAST {min} OF ["));
            join(out, kids, " ", 0, 0);
            out.push(']');
        }
        Query::Unscored { inner, .. } => query(out, inner, 0),
        Query::Span(s) => span(out, s, 0),
    }
    if paren {
        out.push(')');
    }
}

fn join(out: &mut String, qs: &[Query], sep: &str, first: u8, rest: u8) {
    for (i, q) in qs.iter().enumerate() {
        if i > 0 {
            out.push_str(sep);
        }
        query(out, q, if i == 0 { first } else { rest });
    }
}

/// A phrase's elements (escaped words and `_` gaps), when `s` is a chain of plain terms with
/// exact gaps (how QL lowers a phrase).
fn phrase_elems(s: &Span) -> Option<Vec<String>> {
    match s {
        Span::Slot(Query::Term(t)) => Some(vec![phrase_escape(t)]),
        Span::Gaps { lo, hi, inner } if lo == hi => {
            let Span::Ordered(ks) = &**inner else { return None };
            let mut out = Vec::new();
            for (i, k) in ks.iter().enumerate() {
                if i > 0 {
                    out.extend((0..*lo).map(|_| "_".to_string()));
                }
                out.extend(phrase_elems(k)?);
            }
            Some(out)
        }
        _ => None,
    }
}

fn span(out: &mut String, s: &Span, min: u8) {
    let paren = span_prec(s) < min;
    if paren {
        out.push('(');
    }
    let list = |out: &mut String, open: &str, ks: &[Span]| {
        out.push_str(open);
        for (i, k) in ks.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            span(out, k, 0);
        }
        out.push(']');
    };
    // `a <op> b <op> c`, each operand tighter than the operator
    fn chain(out: &mut String, ks: &[&Span], op: &str) {
        for (i, k) in ks.iter().enumerate() {
            if i > 0 {
                out.push_str(op);
            }
            span(out, k, SPAN + 1);
        }
    }
    fn refs(ks: &[Span]) -> Vec<&Span> {
        ks.iter().collect()
    }
    match s {
        Span::Slot(Query::Or(qs)) if fuzzy_literal(qs).is_none() && qs.len() > 1 => {
            out.push('[');
            join(out, qs, " ", 0, 0);
            out.push(']');
        }
        Span::Slot(q) => query(out, q, 0),
        Span::AllAt(qs) => {
            out.push_str("ALL OF [");
            join(out, qs, " ", 0, 0);
            out.push(']');
        }
        Span::Whole => out.push('*'),
        Span::Empty => {}
        Span::Or(ks) => list(out, "[", ks),
        Span::Unordered(ks) => list(out, "ALL OF [", ks),
        // never bare in QL's lowering (a gap filter holds it): in order, at any distance
        Span::Ordered(ks) => chain(out, &refs(ks), &format!(" THEN/{} ", u32::MAX)),
        Span::Gaps { lo, hi, inner } => match (phrase_elems(s), &**inner) {
            (Some(es), _) => {
                out.push('"');
                out.push_str(&es.join(" "));
                out.push('"');
            }
            (None, Span::Ordered(ks)) if *lo == 0 && ks.len() == 2 => chain(out, &refs(ks), &format!(" THEN/{hi} ")),
            (None, Span::Unordered(ks)) if *lo == 0 => chain(out, &refs(ks), &format!(" NEAR/{hi} ")),
            (None, Span::Ordered(ks)) => match ks.iter().map(phrase_elems).collect::<Option<Vec<_>>>() {
                // a phrase with slop: where its gaps stood is lost in lowering, so they follow
                // its first word
                Some(ws) => {
                    let mut w = ws.concat();
                    let at = 1.min(w.len());
                    w.splice(at..at, (0..*lo).map(|_| "_".to_string()));
                    out.push_str(&format!("\"{}\"~{}", w.join(" "), hi - lo));
                }
                None => chain(out, &refs(ks), &format!(" THEN/{hi} ")),
            },
            (None, inner) => span(out, inner, min),
        },
        Span::MaxWidth(w, x) => {
            span(out, x, POSTFIX);
            out.push_str(&format!(" WITHIN {w}"));
        }
        Span::Window(f, x) => {
            span(out, x, POSTFIX);
            out.push_str(&match f {
                PosFilter::FirstWords(n) => format!(" IN FIRST {n} WORDS"),
                PosFilter::FirstPct(n) => format!(" IN FIRST {n}%"),
                PosFilter::LastWords(n) => format!(" IN LAST {n} WORDS"),
                PosFilter::LastPct(n) => format!(" IN LAST {n}%"),
                PosFilter::MiddlePct(n) => format!(" IN MIDDLE {n}%"),
                PosFilter::Words(a, b) => format!(" IN WORDS {a} TO {b}"),
            });
        }
        Span::Containing(a, b) => chain(out, &[a, b], " ENCLOSES "),
        Span::ContainedBy(a, b) => chain(out, &[a, b], " ENCLOSED BY "),
        Span::NotContaining(a, b) => chain(out, &[a, b], " NOT ENCLOSES "),
        Span::NotContainedBy(a, b) => chain(out, &[a, b], " NOT ENCLOSED BY "),
        Span::Overlapping(a, b) => chain(out, &[a, b], " OVERLAPPING "),
        Span::NonOverlapping(a, b) => chain(out, &[a, b], " NOT OVERLAPPING "),
        Span::Before(a, b) => chain(out, &[a, b], " BEFORE "),
        Span::After(a, b) => chain(out, &[a, b], " AFTER "),
    }
    if paren {
        out.push(')');
    }
}

/// What `explain` reports of one leaf: its lowered tree, each pattern's expansion, each scored
/// term's `df` and weight, and the field's statistics, all as the scan computes them.
#[derive(Clone, Debug, PartialEq)]
pub struct Explained {
    pub tree: ExplainNode,
    pub expansions: Vec<Expansion>,
    pub terms: Vec<TermInfo>,
    /// The field's non-NULL rows over every part (excluded rows count, as in every search), and
    /// their average length.
    pub rows: u64,
    pub avglen: f64,
}

/// One node of a lowered query. `kind` is its variant in snake_case (`term`, `phrase`, `and`,
/// `or`, `not`, `prefix`, `wildcard`, `fuzzy`, `regex`, `boost`, `all`, `unscored`, `range`,
/// `any_term`, `at_least`, `span`, and the span nodes `slot`, `all_at`, `whole`, `empty`, `ordered`,
/// `unordered`, `gaps`, `max_width`, `window`, `containing`, `contained_by`, `not_containing`,
/// `not_contained_by`, `overlapping`, `non_overlapping`, `before`, `after`), a fuzzy literal's
/// `Or[Term, Unscored(Fuzzy)]` one `fuzzy` node (R32); `tinql` is `render` of it; `span` an
/// `Unscored` node's place in the query text (the parser keeps no other).
#[derive(Clone, Debug, PartialEq)]
pub struct ExplainNode {
    pub kind: &'static str,
    pub tinql: String,
    pub span: Option<std::ops::Range<usize>>,
    pub kids: Vec<ExplainNode>,
}

/// One pattern, fuzzy or range node's expansion against the field's terms in the parts (the
/// scan's `expand_in`): its first 100 terms in term order, and how many there are.
#[derive(Clone, Debug, PartialEq)]
pub struct Expansion {
    pub node: String,
    pub first: Vec<String>,
    pub count: usize,
}

/// One distinct term the leaf scores with, its `df` in the field over every part, its weight
/// (`positive_weighted`: additive, foundation revision 5), and whether it is pinned (an explicit
/// `^` above it, `Query::pinned_terms`: a dense term so marked still scores).
#[derive(Clone, Debug, PartialEq)]
pub struct TermInfo {
    pub term: String,
    pub df: u64,
    pub weight: f64,
    pub pinned: bool,
}

/// Most terms an expansion lists.
const FIRST: usize = 100;

/// `explain_query`'s engine half for `field ==> q` over `parts` under `schema`: statistics from
/// `Search::stats` of that leaf, so `df`, `N_f` and `avglen_f` are the scan's. Fails as the
/// search would (`Search::in_schema`, an expansion past its limits).
pub fn explain(schema: std::sync::Arc<crate::Schema>, parts: Vec<crate::Part>, field: u16, q: &Query) -> std::io::Result<Explained> {
    let segs = crate::views(&parts);
    let mut expansions = Vec::new();
    patterns(q, &mut |node| {
        let mut terms = std::collections::BTreeSet::new();
        expansion_terms(crate::expand_in(&segs, field, node)?.as_ref(), &mut terms);
        expansions.push(Expansion { node: render(node), count: terms.len(), first: terms.into_iter().take(FIRST).collect() });
        Ok(())
    })?;
    let st = crate::Search::in_schema(schema, parts.clone(), crate::Pred::Leaf { field, query: q.clone(), weight: crate::Weighting::Bm25 })?.stats()?;
    let fs = st.fields.get(&field).cloned().unwrap_or_default();
    let pinned = q.pinned_terms();
    let terms = q.positive_weighted().into_iter().map(|(t, w)| TermInfo { term: t.to_string(), df: fs.df.get(t).copied().unwrap_or(0), weight: w, pinned: pinned.contains(t) }).collect();
    Ok(Explained { tree: node(q), expansions, terms, rows: fs.rows, avglen: if fs.rows == 0 { 0.0 } else { fs.total_len as f64 / fs.rows as f64 } })
}

/// Calls `f` with each pattern, fuzzy or range node of `q` (a fuzzy literal's `Fuzzy` once), in
/// walk order.
fn patterns(q: &Query, f: &mut dyn FnMut(&Query) -> std::io::Result<()>) -> std::io::Result<()> {
    match q {
        Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } => f(q),
        Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().try_for_each(|q| patterns(q, f)),
        Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => patterns(q, f),
        Query::Span(s) => s.each_query(&mut |q| patterns(q, f)),
        Query::Term(_) | Query::Phrase(_) | Query::All | Query::AnyTerm => Ok(()),
    }
}

/// The terms an expanded query names.
fn expansion_terms(q: &Query, out: &mut std::collections::BTreeSet<String>) {
    match q {
        Query::Term(t) => {
            out.insert(t.clone());
        }
        Query::Phrase(ts) => out.extend(ts.iter().cloned()),
        Query::And(qs) | Query::Or(qs) | Query::AtLeast { kids: qs, .. } => qs.iter().for_each(|q| expansion_terms(q, out)),
        Query::Not(q) | Query::Boost(q, _) | Query::Unscored { inner: q, .. } => expansion_terms(q, out),
        Query::Span(s) => s.slot_queries().into_iter().for_each(|q| expansion_terms(q, out)),
        Query::Prefix(_) | Query::Wildcard(_) | Query::Fuzzy { .. } | Query::Regex(_) | Query::Range { .. } | Query::All | Query::AnyTerm => {}
    }
}

fn node(q: &Query) -> ExplainNode {
    let n = |kind, kids| ExplainNode { kind, tinql: render(q), span: None, kids };
    let all = |qs: &[Query]| qs.iter().map(node).collect();
    match q {
        Query::Term(_) => n("term", vec![]),
        Query::Phrase(_) => n("phrase", vec![]),
        Query::Or(qs) if fuzzy_literal(qs).is_some() => n("fuzzy", vec![]),
        Query::And(qs) => n("and", all(qs)),
        Query::Or(qs) => n("or", all(qs)),
        Query::Not(x) => n("not", vec![node(x)]),
        Query::Prefix(_) => n("prefix", vec![]),
        Query::Wildcard(_) => n("wildcard", vec![]),
        Query::Fuzzy { .. } => n("fuzzy", vec![]),
        Query::Regex(_) => n("regex", vec![]),
        Query::Boost(x, _) => n("boost", vec![node(x)]),
        Query::All => n("all", vec![]),
        Query::Unscored { inner, src } => ExplainNode { span: src.clone(), ..n("unscored", vec![node(inner)]) },
        Query::Range { .. } => n("range", vec![]),
        Query::AnyTerm => n("any_term", vec![]),
        Query::AtLeast { kids, .. } => n("at_least", all(kids)),
        Query::Span(s) => n("span", vec![span_node(s)]),
    }
}

fn span_node(s: &Span) -> ExplainNode {
    let n = |kind, kids| ExplainNode { kind, tinql: render(&Query::Span(Box::new(s.clone()))), span: None, kids };
    let all = |ks: &[Span]| ks.iter().map(span_node).collect();
    let two = |a: &Span, b: &Span| vec![span_node(a), span_node(b)];
    match s {
        Span::Slot(q) => n("slot", vec![node(q)]),
        Span::AllAt(qs) => n("all_at", qs.iter().map(node).collect()),
        Span::Whole => n("whole", vec![]),
        Span::Empty => n("empty", vec![]),
        Span::Or(ks) => n("or", all(ks)),
        Span::Ordered(ks) => n("ordered", all(ks)),
        Span::Unordered(ks) => n("unordered", all(ks)),
        Span::Gaps { inner, .. } => n("gaps", vec![span_node(inner)]),
        Span::MaxWidth(_, x) => n("max_width", vec![span_node(x)]),
        Span::Window(_, x) => n("window", vec![span_node(x)]),
        Span::Containing(a, b) => n("containing", two(a, b)),
        Span::ContainedBy(a, b) => n("contained_by", two(a, b)),
        Span::NotContaining(a, b) => n("not_containing", two(a, b)),
        Span::NotContainedBy(a, b) => n("not_contained_by", two(a, b)),
        Span::Overlapping(a, b) => n("overlapping", two(a, b)),
        Span::NonOverlapping(a, b) => n("non_overlapping", two(a, b)),
        Span::Before(a, b) => n("before", two(a, b)),
        Span::After(a, b) => n("after", two(a, b)),
    }
}
