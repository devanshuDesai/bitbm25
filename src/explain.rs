//! TINQL rendering of lowered queries, `$QUERY_LABEL`s and quoting (piece 4).

use crate::Query;

/// A lowered query as TINQL.
pub fn render(q: &Query) -> String {
    format!("{q:?}")
}

/// QL's lowering of a fuzzy literal `t~N`, `Or[Term(t), Unscored(Fuzzy { term: t, .. })]`: the
/// `Fuzzy` node, when `qs` is that shape.
pub(crate) fn fuzzy_literal(qs: &[Query]) -> Option<&Query> {
    match qs {
        [Query::Term(t), Query::Unscored { inner, .. }] => match &**inner {
            f @ Query::Fuzzy { term, .. } if term == t => Some(f),
            _ => None,
        },
        _ => None,
    }
}
