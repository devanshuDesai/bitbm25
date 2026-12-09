//! `bitbm25.score`'s options (piece 4 part B, spec "Scoring controls"): how the planner records a
//! call's options for its scan, and the checks shared by planning (constants) and scan start
//! (expressions over parameters).

use std::cell::RefCell;
use std::collections::BTreeMap;

use pgrx::prelude::*;
use pgrx::FromDatum;

use crate::diag::Diag;

/// A `score` option as the call wrote it: absent (NULL), a constant, or an expression the
/// planner left (one over parameters: `$1`, `$1::real`), `Scores::exprs[i]`, evaluated once
/// when the scan starts as one of its `custom_exprs` (as Postgres evaluates an index scan's
/// runtime keys).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Opt<T> {
    #[default]
    Null,
    Value(T),
    Expr(u16),
}

/// One `score` call's options: a variant of the relation's score, or (`k1`, `b` NULL) a policy.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Variant {
    pub(crate) dense_ratio: Opt<f32>,
    pub(crate) k1: Opt<f32>,
    pub(crate) b: Opt<f32>,
    pub(crate) term_add: Opt<Vec<String>>,
    pub(crate) term_replace: Opt<Vec<String>>,
}

/// The option names, in `score`'s argument order (after `tid`).
pub(crate) const NAMES: [&str; 5] = ["dense_ratio", "k1", "b", "term_add", "term_replace"];

impl Variant {
    /// Its scoring policy: `dense_ratio`, `term_add`, `term_replace`.
    pub(crate) fn policy(&self) -> Variant {
        Variant { k1: Opt::Null, b: Opt::Null, ..self.clone() }
    }

    /// A policy the scan's own score computes (spec "The policy drives the scan"): `dense_ratio`
    /// and no term edits.
    pub(crate) fn drives(&self) -> bool {
        self.dense_ratio != Opt::Null && self.term_add == Opt::Null && self.term_replace == Opt::Null
    }

    /// The options as a call writes them, for messages (`dense_ratio => 0.1, k1 => $1`).
    pub(crate) fn describe(&self) -> String {
        fn one<T: std::fmt::Debug>(name: &str, o: &Opt<T>, out: &mut Vec<String>) {
            match o {
                Opt::Null => {}
                Opt::Value(v) => out.push(format!("{name} => {v:?}")),
                Opt::Expr(_) => out.push(format!("{name} => (an expression)")),
            }
        }
        let mut out = Vec::new();
        one("dense_ratio", &self.dense_ratio, &mut out);
        one("k1", &self.k1, &mut out);
        one("b", &self.b, &mut out);
        one("term_add", &self.term_add, &mut out);
        one("term_replace", &self.term_replace, &mut out);
        if out.is_empty() { "no options".into() } else { out.join(", ") }
    }

    fn encode(&self, o: &mut Vec<u8>) {
        fn num(x: &Opt<f32>, o: &mut Vec<u8>) {
            match x {
                Opt::Null => o.push(0),
                Opt::Value(v) => {
                    o.push(1);
                    o.extend_from_slice(&v.to_le_bytes());
                }
                Opt::Expr(i) => {
                    o.push(2);
                    o.extend_from_slice(&i.to_le_bytes());
                }
            }
        }
        fn texts(x: &Opt<Vec<String>>, o: &mut Vec<u8>) {
            match x {
                Opt::Null => o.push(0),
                Opt::Value(v) => {
                    o.push(1);
                    o.extend_from_slice(&(v.len() as u32).to_le_bytes());
                    for s in v {
                        o.extend_from_slice(&(s.len() as u32).to_le_bytes());
                        o.extend_from_slice(s.as_bytes());
                    }
                }
                Opt::Expr(i) => {
                    o.push(2);
                    o.extend_from_slice(&i.to_le_bytes());
                }
            }
        }
        num(&self.dense_ratio, o);
        num(&self.k1, o);
        num(&self.b, o);
        texts(&self.term_add, o);
        texts(&self.term_replace, o);
    }

    fn decode<'a>(take: &mut impl FnMut(usize) -> &'a [u8]) -> Variant {
        fn u32_<'a>(take: &mut impl FnMut(usize) -> &'a [u8]) -> u32 {
            u32::from_le_bytes(take(4).try_into().unwrap())
        }
        fn num<'a>(take: &mut impl FnMut(usize) -> &'a [u8]) -> Opt<f32> {
            match take(1)[0] {
                0 => Opt::Null,
                1 => Opt::Value(f32::from_le_bytes(take(4).try_into().unwrap())),
                _ => Opt::Expr(u16::from_le_bytes(take(2).try_into().unwrap())),
            }
        }
        fn texts<'a>(take: &mut impl FnMut(usize) -> &'a [u8]) -> Opt<Vec<String>> {
            match take(1)[0] {
                0 => Opt::Null,
                1 => {
                    let n = u32_(take);
                    Opt::Value((0..n).map(|_| { let len = u32_(take) as usize; String::from_utf8_lossy(take(len)).into_owned() }).collect())
                }
                _ => Opt::Expr(u16::from_le_bytes(take(2).try_into().unwrap())),
            }
        }
        Variant { dense_ratio: num(take), k1: num(take), b: num(take), term_add: texts(take), term_replace: texts(take) }
    }
}

/// The score calls bound to a scan.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Scores {
    /// The relation's binding key (none without a score call).
    pub(crate) keys: Vec<i64>,
    /// The distinct policies the relation's `score` calls wrote: at most one, or several that
    /// differ only through parameters (their values must agree when the scan starts). Empty: the
    /// default policy.
    pub(crate) policies: Vec<Variant>,
    /// What `score_variant_bound(tid, K, V)` and `explain_score_bound(tid, K, V)` read.
    pub(crate) variants: Vec<Variant>,
    /// A `max_score` call is bound to the scan.
    pub(crate) max: bool,
    /// An `explain_score` call is bound to the scan.
    pub(crate) explain: bool,
    /// Each `Opt::Expr` option's expression (`nodeToString`), until `plan_custom_path` puts it in
    /// the plan's `custom_exprs` from index `base` on.
    pub(crate) exprs: Vec<String>,
    pub(crate) base: u16,
    /// The one `k1` and `b` every scored field has (NaN or None: none), what an evaluated option
    /// equal to it is dropped for, as a constant's is at planning.
    pub(crate) own: Option<(f32, f32)>,
}

/// The relation's scoring this execution: its policy (parameters read, every check done) and each
/// variant's `k1` and `b` (None: each field's own).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Resolved {
    pub(crate) dense_ratio: Option<f32>,
    pub(crate) edit: Option<bitbm25::TermEdit>,
    pub(crate) variants: Vec<(Option<f64>, Option<f64>)>,
    pub(crate) max: bool,
    pub(crate) explain: bool,
}

impl Scores {
    pub(crate) fn contains(&self, k: &i64) -> bool {
        self.keys.contains(k)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Whether the scan does anything for its scoring calls beyond the default score: a policy
    /// (a parameter's may turn out NULL), a variant, `max_score` or `explain_score`.
    pub(crate) fn needs_execution(&self) -> bool {
        self.max || self.explain || !self.variants.is_empty() || self.policies.iter().any(|p| *p != Variant::default())
    }

    /// The execution's scoring (spec "Scoring controls": an expression's value is checked when
    /// the scan starts): each option's value, an expression's read by `value` (its index in
    /// `exprs`, the option's type; None: NULL); every policy written must agree
    /// (`score-options-differ`, naming `table`), values within their domains
    /// (`score-option-out-of-range`), and `term_add` not beside `term_replace`.
    pub(crate) fn resolve(&self, table: &str, value: &mut dyn FnMut(u16, pg_sys::Oid) -> Option<pg_sys::Datum>) -> Resolved {
        fn num(o: &Opt<f32>, name: &str, value: &mut dyn FnMut(u16, pg_sys::Oid) -> Option<pg_sys::Datum>) -> Option<f32> {
            let v = match o {
                Opt::Null => None,
                Opt::Value(v) => Some(*v),
                Opt::Expr(i) => value(*i, pg_sys::FLOAT4OID).map(real),
            };
            if let Some(v) = v {
                check_domain(name, v);
            }
            v
        }
        let mut policies: Vec<(Option<f32>, Option<Vec<String>>, Option<Vec<String>>)> = Vec::new();
        for p in &self.policies {
            let dense = num(&p.dense_ratio, "dense_ratio", value);
            policies.push((dense, None, None));
        }
        for (i, p) in self.policies.iter().enumerate() {
            for (o, slot) in [(&p.term_add, 1), (&p.term_replace, 2)] {
                let v = match o {
                    Opt::Null => None,
                    Opt::Value(v) => Some(v.clone()),
                    Opt::Expr(n) => value(*n, pg_sys::TEXTARRAYOID).map(texts),
                };
                if slot == 1 { policies[i].1 = v } else { policies[i].2 = v }
            }
        }
        let shown = |p: &(Option<f32>, Option<Vec<String>>, Option<Vec<String>>)| Variant {
            dense_ratio: p.0.map_or(Opt::Null, Opt::Value),
            term_add: p.1.clone().map_or(Opt::Null, Opt::Value),
            term_replace: p.2.clone().map_or(Opt::Null, Opt::Value),
            ..Variant::default()
        };
        if let Some(first) = policies.first() {
            if let Some(other) = policies.iter().find(|p| *p != first) {
                differ(table, &shown(first), &shown(other));
            }
        }
        let (dense_ratio, add, replace) = policies.into_iter().next().unwrap_or_default();
        if add.is_some() && replace.is_some() {
            conflict(true);
        }
        let edit = match (add, replace) {
            (Some(a), _) => Some(bitbm25::TermEdit::Add(a)),
            (_, Some(r)) => Some(bitbm25::TermEdit::Replace(r)),
            _ => None,
        };
        // an own k1 or b is dropped, as planning drops a constant's
        let mut own = |o: &Opt<f32>, name: &str, x: f32| num(o, name, value).filter(|&v| v != x).map(f64::from);
        let (k1, b) = self.own.unwrap_or((f32::NAN, f32::NAN));
        let variants = self.variants.iter().map(|v| (own(&v.k1, "k1", k1), own(&v.b, "b", b))).collect();
        Resolved { dense_ratio, edit, variants, max: self.max, explain: self.explain }
    }

    /// The relation's policy as written (the first; the others agree or are refused at start).
    pub(crate) fn policy(&self) -> Variant {
        self.policies.first().cloned().unwrap_or_default()
    }

    pub(crate) fn encode(&self, o: &mut Vec<u8>) {
        o.extend_from_slice(&(self.keys.len() as u16).to_le_bytes());
        for s in &self.keys {
            o.extend_from_slice(&s.to_le_bytes());
        }
        for list in [&self.policies, &self.variants] {
            o.extend_from_slice(&(list.len() as u16).to_le_bytes());
            for v in list {
                v.encode(o);
            }
        }
        // one byte of flags: what most plans have (no option expression, no own k1/b) costs
        // every plan's decoding nothing more
        let exprs = !self.exprs.is_empty() || self.base != 0;
        o.push(self.max as u8 | (self.explain as u8) << 1 | (exprs as u8) << 2 | (self.own.is_some() as u8) << 3);
        if exprs {
            o.extend_from_slice(&(self.exprs.len() as u16).to_le_bytes());
            for e in &self.exprs {
                o.extend_from_slice(&(e.len() as u32).to_le_bytes());
                o.extend_from_slice(e.as_bytes());
            }
            o.extend_from_slice(&self.base.to_le_bytes());
        }
        if let Some((k1, b)) = self.own {
            o.extend_from_slice(&k1.to_le_bytes());
            o.extend_from_slice(&b.to_le_bytes());
        }
    }

    pub(crate) fn decode<'a>(take: &mut impl FnMut(usize) -> &'a [u8]) -> Scores {
        let n = u16::from_le_bytes(take(2).try_into().unwrap());
        let keys = (0..n).map(|_| i64::from_le_bytes(take(8).try_into().unwrap())).collect();
        let n = u16::from_le_bytes(take(2).try_into().unwrap());
        let policies = (0..n).map(|_| Variant::decode(take)).collect();
        let n = u16::from_le_bytes(take(2).try_into().unwrap());
        let variants = (0..n).map(|_| Variant::decode(take)).collect();
        let flags = take(1)[0];
        let (mut exprs, mut base, mut own) = (Vec::new(), 0, None);
        if flags & 4 != 0 {
            let n = u16::from_le_bytes(take(2).try_into().unwrap());
            exprs = (0..n).map(|_| { let len = u32::from_le_bytes(take(4).try_into().unwrap()) as usize; String::from_utf8_lossy(take(len)).into_owned() }).collect();
            base = u16::from_le_bytes(take(2).try_into().unwrap());
        }
        if flags & 8 != 0 {
            let f = |b: &[u8]| f32::from_le_bytes(b.try_into().unwrap());
            own = Some((f(take(4)), f(take(4))));
        }
        Scores { keys, policies, variants, max: flags & 1 != 0, explain: flags & 2 != 0, exprs, base, own }
    }

    /// Adds `v` to the variants (once) and returns its index.
    pub(crate) fn variant(&mut self, v: Variant) -> i32 {
        match self.variants.iter().position(|x| *x == v) {
            Some(i) => i as i32,
            None => {
                self.variants.push(v);
                self.variants.len() as i32 - 1
            }
        }
    }
}

thread_local! {
    /// The Scores each binding key got (planning a relation again finds its calls already bound:
    /// their options are no longer in the tree), the latest 1024 keys.
    static BOUND: RefCell<BTreeMap<i64, Scores>> = const { RefCell::new(BTreeMap::new()) };
}

pub(crate) fn remember(s: &Scores) {
    if let Some(&k) = s.keys.first() {
        BOUND.with(|b| {
            let mut b = b.borrow_mut();
            b.insert(k, s.clone());
            while b.len() > 1024 {
                b.pop_first();
            }
        });
    }
}

pub(crate) fn recall(k: i64) -> Option<Scores> {
    BOUND.with(|b| b.borrow().get(&k).cloned())
}

/// A call's option `i` (0: `dense_ratio` .. 4: `term_replace`) as the planner left it: a Const,
/// or an expression fixed for the execution (no column, no volatile function, no subquery,
/// aggregate or set-returning function: `$1`, `$1::real`, `least($1, 0.4)`), kept in `exprs`
/// (once); anything else raises `score-option-not-constant`.
pub(crate) unsafe fn option_node(i: usize, n: *mut pg_sys::Node, exprs: &mut Vec<String>) -> Opt<pg_sys::Datum> {
    // SAFETY: a planner expression node.
    unsafe {
        if n.is_null() {
            return Opt::Null;
        }
        if (*n).type_ == pg_sys::NodeTag::T_Const {
            let c = n.cast::<pg_sys::Const>();
            return if (*c).constisnull { Opt::Null } else { Opt::Value((*c).constvalue) };
        }
        let fixed = !pg_sys::contain_var_clause(n)
            && !pg_sys::contain_volatile_functions(n)
            && !pg_sys::contain_subplans(n)
            && !pg_sys::contain_agg_clause(n)
            && !pg_sys::contain_window_function(n)
            && !pg_sys::expression_returns_set(n);
        if !fixed {
            Diag::new("score-option-not-constant", PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, format!("score option {} is not fixed for the execution", NAMES[i]))
                .detail("The options are evaluated once per execution: a literal, a $n parameter, or an expression of those and non-volatile functions.")
                .hint("Pass a literal, a $n parameter or an expression of them; no column, volatile function or subquery.")
                .raise()
        }
        let text = std::ffi::CStr::from_ptr(pg_sys::nodeToString(n.cast())).to_string_lossy().into_owned();
        let at = exprs.iter().position(|e| *e == text).unwrap_or_else(|| {
            exprs.push(text);
            exprs.len() - 1
        });
        Opt::Expr(at as u16)
    }
}

/// A `real` option's value.
pub(crate) fn real(d: pg_sys::Datum) -> f32 {
    // SAFETY: a float4 datum (the option's declared type).
    unsafe { f32::from_polymorphic_datum(d, false, pg_sys::FLOAT4OID) }.unwrap_or(f32::NAN)
}

/// A `text[]` option's elements (NULL elements left out).
pub(crate) fn texts(d: pg_sys::Datum) -> Vec<String> {
    // SAFETY: a text[] datum (the option's declared type).
    unsafe { Vec::<Option<String>>::from_polymorphic_datum(d, false, pg_sys::TEXTARRAYOID) }.unwrap_or_default().into_iter().flatten().collect()
}

/// Raises `score-option-out-of-range` for an option outside TIN's domain.
pub(crate) fn check_domain(name: &str, v: f32) {
    let (ok, domain) = match name {
        "k1" => ((0.0..=10000.0).contains(&v), "k1 is between 0 and 10000."),
        "b" => ((0.0..=1.0).contains(&v), "b is between 0 and 1."),
        _ => (v.is_finite() && v >= 0.0, "dense_ratio is finite and at least 0 (above 1, no term is dense)."),
    };
    if !ok {
        Diag::new("score-option-out-of-range", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("score option {name} is {v}, out of range"))
            .detail(domain)
            .hint("Pass a value within the domain the detail gives.")
            .raise()
    }
}

/// Raises `score-option-conflict` for term edits a policy can't have.
pub(crate) fn conflict(both: bool) -> ! {
    let msg = if both { "term_add and term_replace can't be given together" } else { "term edits can't be combined with a dis-max" };
    Diag::new("score-option-conflict", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, msg)
        .hint("Keep one of term_add and term_replace; term edits can't be combined with bitbm25.disjunction_max.")
        .raise()
}

/// Raises `score-options-differ` for two policies of one relation.
pub(crate) fn differ(table: &str, a: &Variant, b: &Variant) -> ! {
    Diag::new("score-options-differ", PgSqlErrorCode::ERRCODE_SYNTAX_ERROR, format!("bitbm25.score calls on \"{table}\" have different scoring options"))
        .detail(format!("One call has {}, another {}.", a.describe(), b.describe()))
        .hint("Write dense_ratio, term_add and term_replace identically in every call (only k1 and b may differ).")
        .raise()
}

/// Whether two policies surely differ (an expression's value is known only at scan start).
pub(crate) fn surely_differ(a: &Variant, b: &Variant) -> bool {
    fn one<T: PartialEq>(x: &Opt<T>, y: &Opt<T>) -> bool {
        !matches!((x, y), (Opt::Expr(_), _) | (_, Opt::Expr(_))) && x != y
    }
    one(&a.dense_ratio, &b.dense_ratio) || one(&a.term_add, &b.term_add) || one(&a.term_replace, &b.term_replace)
}
