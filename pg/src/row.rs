//! A row of a bitbm25 index as the engine takes it (plan Task 4): each text field's value (one
//! string, or an array's elements) and each covered column's `Value`, converted once from the
//! Datums Postgres hands over, with a compact byte form for the pending list (entry format 2).

use std::borrow::Cow;
use std::io;

use bitbm25::{BoundedBuf, Builder, ColumnKind, Decimal, RangeFlags, RangeValue, TextValue, Value};
use pgrx::prelude::*;

use crate::descriptor::{ColKind, Descriptor, JsonKind, PathDesc};

/// One row, converted.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OwnedRow {
    /// By engine field number: `None` is NULL; `Some` holds one string, or an array's elements
    /// (NULL elements left out) when `many`.
    pub(crate) texts: Vec<Option<TextOwned>>,
    /// By engine column number.
    pub(crate) values: Vec<Value<'static>>,
    /// Typed jsonb sub-columns whose value at this row isn't of their kind (passed as NULL).
    pub(crate) impure: Vec<u16>,
    /// jsonb paths this row has that the descriptor doesn't (their values aren't produced).
    pub(crate) new_paths: Vec<PathDesc>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextOwned {
    pub(crate) many: bool,
    pub(crate) items: Vec<String>,
}

fn row_error(what: String) -> ! {
    crate::diag::Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, what).hint("This is a bug in pg_bitbm25; please report it with the row's types.").raise()
}

/// A number with more digits after the point than its column of the index holds. Postgres's own values
/// have their column's scale, so the column had this one when the index was built and has another now.
fn scale_error(text: &str, scale: i16) -> ! {
    crate::diag::Diag::new("reindex-required", PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE, format!("numeric {text:.40} does not fit a bitbm25 index of the table"))
        .detail(format!("The index holds this column with {scale} digits after the point, as the column's type was when it was built."))
        .hint("REINDEX the table's bitbm25 index that has this column (rebuilds every row; blocks writes while it runs).")
        .raise()
}

/// A text datum of a text-like type (text, varchar, citext), detoasted.
pub(crate) unsafe fn text_of(d: pg_sys::Datum) -> String {
    // SAFETY: a varlena of a text-like type; the copy owns its bytes.
    unsafe { <&str as FromDatum>::from_polymorphic_datum(d, false, pg_sys::TEXTOID).unwrap_or("").to_owned() }
}

/// The elements of a one-dimensional text array, NULLs left out.
pub(crate) unsafe fn text_array(d: pg_sys::Datum) -> Vec<String> {
    // SAFETY: a text[] datum.
    unsafe { pgrx::Array::<&str>::from_polymorphic_datum(d, false, pg_sys::TEXTARRAYOID) }.map(|a| a.iter().flatten().map(str::to_owned).collect()).unwrap_or_default()
}

/// `numeric_out`'s text as a Decimal at `scale`, or None when it isn't exactly representable
/// there (a digit below the scale, or more than i128 holds).
pub(crate) fn rescale(text: &str, scale: i16) -> Option<Decimal> {
    match text {
        "NaN" => return Some(Decimal::NaN),
        "Infinity" => return Some(Decimal::PosInf),
        "-Infinity" => return Some(Decimal::NegInf),
        _ => {}
    }
    let (neg, body) = text.strip_prefix('-').map_or((false, text), |b| (true, b));
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    let mut digits = format!("{int}{frac}");
    let (have, want) = (frac.len() as i64, scale as i64);
    if want >= have {
        digits.extend(std::iter::repeat_n('0', (want - have) as usize));
    } else {
        let cut = (have - want) as usize;
        let keep = digits.len().saturating_sub(cut);
        if !digits[keep..].bytes().all(|b| b == b'0') {
            return None;
        }
        digits.truncate(keep);
        if digits.is_empty() {
            digits.push('0');
        }
    }
    let v: i128 = digits.parse().ok()?;
    Some(Decimal::Finite { digits: if neg { -v } else { v }, scale })
}

/// `numeric_out`'s text as a value of numeric kind `kind`: at a `Numeric` column's scale (the
/// i128 parse first, the narrow path; a wide value past it), at its own display scale for
/// `NumericAny`; None when it isn't exact there (a digit below the scale).
fn numeric_at(text: &str, kind: &ColumnKind) -> Option<Value<'static>> {
    match kind {
        ColumnKind::Numeric { scale } => rescale(text, *scale).map(Value::Numeric).or_else(|| Value::numeric_from_text(text, Some(*scale))),
        _ => Value::numeric_from_text(text, None),
    }
}

/// `numeric_out`'s text of a numeric datum.
unsafe fn numeric_text(d: pg_sys::Datum) -> String {
    // SAFETY: a numeric datum; numeric_out returns a palloc'd C string.
    unsafe { pgrx::direct_function_call::<&std::ffi::CStr>(pg_sys::numeric_out, &[Some(d)]).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default() }
}

/// A value datum of type `t` as the engine's value of kind `kind` (a filter's constant), or None
/// when it can't be represented exactly (a numeric not exact at the column's scale): never an
/// error, the planner keeps such a constant to Postgres.
pub(crate) unsafe fn value_exact(d: pg_sys::Datum, t: pg_sys::Oid, kind: &ColumnKind) -> Option<Value<'static>> {
    // SAFETY: a datum of type `t`.
    unsafe {
        match kind {
            ColumnKind::Numeric { .. } => numeric_at(&numeric_text(d), kind),
            ColumnKind::Range(inner) => range(d, t, |b, sub| value_exact(b, sub, inner)),
            _ => Some(scalar(d, t, kind)),
        }
    }
}

/// The elements of an array datum (a constant: an `IN` list, an array operator's operand), NULLs
/// kept, as values of kind `kind`, and whether the array has a shape a column stores (one
/// dimension from 1, or none); None when an element can't be represented exactly.
pub(crate) unsafe fn array_values(d: pg_sys::Datum, kind: &ColumnKind) -> Option<(Vec<Value<'static>>, bool)> {
    // SAFETY: an array datum.
    unsafe {
        let a = pg_sys::pg_detoast_datum(d.cast_mut_ptr()).cast::<pg_sys::ArrayType>();
        let elem = (*a).elemtype;
        let (mut len, mut byval, mut align) = (0i16, false, 0 as std::ffi::c_char);
        pg_sys::get_typlenbyvalalign(elem, &mut len, &mut byval, &mut align);
        let (mut datums, mut nulls, mut n) = (std::ptr::null_mut(), std::ptr::null_mut(), 0);
        pg_sys::deconstruct_array(a, elem, len as i32, byval, align, &mut datums, &mut nulls, &mut n);
        let values = (0..n as usize).map(|i| if *nulls.add(i) { Some(Value::Null) } else { value_exact(*datums.add(i), elem, kind) }).collect::<Option<_>>()?;
        Some((values, stored_shape(a)))
    }
}

/// Whether array `a` is one-dimensional from 1, or has no dimension (`'{}'`).
unsafe fn stored_shape(a: *const pg_sys::ArrayType) -> bool {
    // SAFETY: a detoasted array; ARR_LBOUND(a)[0] follows the header and the ndim lengths.
    unsafe {
        let ndim = (*a).ndim;
        ndim == 0 || (ndim == 1 && *a.cast::<u8>().add(std::mem::size_of::<pg_sys::ArrayType>()).cast::<i32>().add(1) == 1)
    }
}

/// A scalar datum of kind `kind` (Postgres type `t`) as a Value.
pub(crate) unsafe fn scalar(d: pg_sys::Datum, t: pg_sys::Oid, kind: &ColumnKind) -> Value<'static> {
    // SAFETY: a datum of type `t`, which the descriptor resolved to `kind`.
    unsafe {
        match kind {
            ColumnKind::Int => Value::Int(match t {
                pg_sys::INT2OID => d.value() as i16 as i64,
                pg_sys::INT4OID => d.value() as i32 as i64,
                _ => d.value() as i64,
            }),
            ColumnKind::Float => {
                let f = if t == pg_sys::FLOAT4OID { f32::from_bits(d.value() as u32) as f64 } else { f64::from_bits(d.value() as u64) };
                Value::Float(if f.is_nan() { f64::NAN } else { f })
            }
            ColumnKind::Numeric { .. } | ColumnKind::NumericAny => {
                // ponytail: through numeric_out's text; read the digit array if the gate's build
                // check flags numeric-heavy tables
                let text = numeric_text(d);
                numeric_at(&text, kind).unwrap_or_else(|| match kind {
                    ColumnKind::Numeric { scale } => scale_error(&text, *scale),
                    _ => row_error(format!("numeric {text:.40} doesn't convert to {kind:?}")),
                })
            }
            ColumnKind::Bool => Value::Bool(d.value() != 0),
            ColumnKind::Uuid => {
                let p = d.cast_mut_ptr::<u8>();
                Value::Uuid(std::slice::from_raw_parts(p, 16).try_into().unwrap())
            }
            ColumnKind::Date => Value::Date(d.value() as i32),
            ColumnKind::Timestamp | ColumnKind::TimestampTz => Value::Time(d.value() as i64),
            ColumnKind::Keyword => Value::Keyword(Cow::Owned(text_of(d).into_bytes())),
            ColumnKind::Range(inner) => range(d, t, |b, sub| Some(scalar(b, sub, inner))).expect("stored bounds always convert"),
            _ => row_error(format!("a column kind {kind:?} the descriptor never makes")),
        }
    }
}

/// A range datum of type `t`, each finite bound converted by `bound` (with the subtype); None
/// when a bound doesn't convert.
unsafe fn range(d: pg_sys::Datum, t: pg_sys::Oid, mut bound: impl FnMut(pg_sys::Datum, pg_sys::Oid) -> Option<Value<'static>>) -> Option<Value<'static>> {
    // SAFETY: a range datum of type `t`; its type cache entry has the range info asked for.
    unsafe {
        let tc = pg_sys::lookup_type_cache(t, pg_sys::TYPECACHE_RANGE_INFO as i32);
        let r = pg_sys::pg_detoast_datum(d.cast_mut_ptr()).cast::<pg_sys::RangeType>();
        let (mut lower, mut upper, mut empty) = (std::mem::zeroed::<pg_sys::RangeBound>(), std::mem::zeroed::<pg_sys::RangeBound>(), false);
        pg_sys::range_deserialize(tc, r, &mut lower, &mut upper, &mut empty);
        let sub = (*(*tc).rngelemtype).type_id;
        let mut conv = |b: &pg_sys::RangeBound| if b.infinite || empty { Some(Value::Null) } else { bound(b.val, sub) };
        let flags = RangeFlags { empty, lower_inc: lower.inclusive, upper_inc: upper.inclusive, lower_inf: lower.infinite, upper_inf: upper.infinite };
        Some(Value::Range(Box::new(RangeValue { lower: conv(&lower)?, upper: conv(&upper)?, flags })))
    }
}

/// An array datum of index column `column`, element kind `kind`, as a multi-valued Value (NULL
/// elements kept as Null; for a keyword `text[]` too: plan ruling A4). Only one dimension from 1,
/// or none (`'{}'`), is stored, so element order is the stored order.
unsafe fn multi(d: pg_sys::Datum, kind: &ColumnKind, column: i16) -> Value<'static> {
    // SAFETY: an array datum; deconstructed with its element type's own storage parameters.
    unsafe {
        let a = pg_sys::pg_detoast_datum(d.cast_mut_ptr()).cast::<pg_sys::ArrayType>();
        if !stored_shape(a) {
            crate::diag::Diag::new("array-shape-unsupported", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("array value of column {column} is not one-dimensional from 1"))
                .hint("Store a one-dimensional array starting at 1 (array_cat('{}', col) normalizes), or don't index the column.")
                .raise();
        }
        let elem = (*a).elemtype;
        let (mut len, mut byval, mut align) = (0i16, false, 0 as std::ffi::c_char);
        pg_sys::get_typlenbyvalalign(elem, &mut len, &mut byval, &mut align);
        let (mut datums, mut nulls, mut n) = (std::ptr::null_mut(), std::ptr::null_mut(), 0);
        pg_sys::deconstruct_array(a, elem, len as i32, byval, align, &mut datums, &mut nulls, &mut n);
        let vs = (0..n as usize).map(|i| if *nulls.add(i) { Value::Null } else { scalar(*datums.add(i), elem, kind) }).collect::<Vec<_>>();
        Value::Multi(Cow::Owned(vs))
    }
}

/// The deepest jsonb path discovered, in keys (spec "jsonb discovery limits").
pub(crate) const MAX_JSON_DEPTH: usize = 20;
/// The most jsonb paths an index's descriptor holds; past it nothing more is discovered.
pub(crate) const MAX_JSON_PATHS: usize = 1000;

/// The object-key paths of a jsonb value (not into arrays) of up to `MAX_JSON_DEPTH` keys, each
/// with the kind of its value.
fn json_paths(v: &serde_json::Value, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, JsonKind)>) {
    if prefix.len() >= MAX_JSON_DEPTH {
        return;
    }
    if let serde_json::Value::Object(m) = v {
        for (k, child) in m {
            prefix.push(k.clone());
            let kind = match child {
                serde_json::Value::Number(_) => JsonKind::Number,
                serde_json::Value::Bool(_) => JsonKind::Bool,
                _ => JsonKind::Other,
            };
            out.push((prefix.clone(), kind));
            json_paths(child, prefix, out);
            prefix.pop();
        }
    }
}

/// `doc #>> path`, through Postgres's own function (exactly what the SQL operator returns).
unsafe fn extract_text(doc: pg_sys::Datum, path: &[String]) -> Option<String> {
    // SAFETY: a jsonb datum and a text[] built here; the function returns NULL for a missing
    // path or a JSON null.
    unsafe {
        let elems: Vec<pg_sys::Datum> = path.iter().map(|k| k.as_str().into_datum().unwrap()).collect();
        let arr = pg_sys::construct_array_builtin(elems.as_ptr().cast_mut(), elems.len() as i32, pg_sys::TEXTOID);
        pgrx::direct_function_call::<String>(pg_sys::jsonb_extract_path_text, &[Some(doc), Some(pg_sys::Datum::from(arr))])
    }
}

/// The Postgres types of an index's key columns.
pub(crate) fn key_types(index: &pgrx::PgRelation) -> Vec<pg_sys::Oid> {
    // SAFETY: an open index's tuple descriptor.
    let desc = unsafe { pgrx::PgTupleDesc::from_pg_unchecked((*index.as_ptr()).rd_att) };
    desc.iter().map(|a| a.atttypid).collect()
}

/// Whether `text` parses with the input function of `t` (soft errors: no error is raised).
unsafe fn parses_as(text: &str, t: pg_sys::Oid) -> Option<pg_sys::Datum> {
    // SAFETY: the type's input function, called with an escontext that turns its errors soft.
    unsafe {
        let (mut func, mut ioparam) = (pg_sys::InvalidOid, pg_sys::InvalidOid);
        pg_sys::getTypeInputInfo(t, &mut func, &mut ioparam);
        let mut flinfo: pg_sys::FmgrInfo = std::mem::zeroed();
        pg_sys::fmgr_info(func, &mut flinfo);
        let mut esc: pg_sys::ErrorSaveContext = std::mem::zeroed();
        esc.type_ = pg_sys::NodeTag::T_ErrorSaveContext;
        let c = std::ffi::CString::new(text).ok()?;
        let mut out = pg_sys::Datum::from(0);
        pg_sys::InputFunctionCallSafe(&mut flinfo, c.as_ptr().cast_mut(), ioparam, -1, (&raw mut esc).cast(), &mut out).then_some(out)
    }
}

/// The jsonb paths of one row's index Datums that `desc` doesn't hold yet, no more than the cap
/// leaves room for (a build's pre-pass: discovery only, nothing converted).
pub(crate) unsafe fn new_paths(desc: &Descriptor, values: *const pg_sys::Datum, isnull: *const bool) -> Vec<PathDesc> {
    let mut out = Vec::new();
    for &jc in &desc.base.json_columns {
        let c = jc as usize - 1;
        // SAFETY: one Datum and null flag per index key column; jsonb at a jsonb column.
        let Some(pgrx::JsonB(doc)) = (unsafe { (!*isnull.add(c)).then(|| pgrx::JsonB::from_polymorphic_datum(*values.add(c), false, pg_sys::JSONBOID)).flatten() }) else { continue };
        let mut found = Vec::new();
        json_paths(&doc, &mut Vec::new(), &mut found);
        out.extend(found.into_iter().filter(|(path, _)| !desc.paths.iter().any(|p| p.column == jc && &p.path == path)).map(|(path, kind)| PathDesc { column: jc, path, kind }));
    }
    out.truncate(MAX_JSON_PATHS.saturating_sub(desc.paths.len()));
    out
}

impl OwnedRow {
    /// Converts one row's index Datums (`values[i]`/`isnull[i]` for index column i+1).
    pub(crate) unsafe fn from_datums(desc: &Descriptor, values: *const pg_sys::Datum, isnull: *const bool, types: &[pg_sys::Oid]) -> OwnedRow {
        let mut row = OwnedRow { texts: vec![None; desc.field_count()], values: vec![Value::Null; desc.column_count()], impure: Vec::new(), new_paths: Vec::new() };
        // SAFETY: one Datum and null flag per index key column, of the types given.
        unsafe {
            for (i, f) in desc.base.fields.iter().enumerate() {
                let c = f.column as usize - 1;
                if *isnull.add(c) {
                    continue;
                }
                let d = *values.add(c);
                row.texts[i] = Some(if types[c] == pg_sys::TEXTARRAYOID {
                    TextOwned { many: true, items: text_array(d) }
                } else {
                    TextOwned { many: false, items: vec![text_of(d)] }
                });
            }
            for (j, col) in desc.base.columns.iter().enumerate() {
                let c = col.column as usize - 1;
                if *isnull.add(c) {
                    continue;
                }
                let d = *values.add(c);
                row.values[j] = if col.multi {
                    multi(d, &col.kind, col.column)
                } else {
                    scalar(d, types[c], &col.kind)
                };
            }
            for &jc in &desc.base.json_columns {
                let c = jc as usize - 1;
                if *isnull.add(c) {
                    continue;
                }
                let d = *values.add(c);
                // ponytail: paths found through pgrx's serde form (jsonb_out, then a parse); each
                // path's text comes from Postgres's own #>>. Walk the JsonbContainer directly if
                // jsonb-heavy builds are slow.
                let Some(pgrx::JsonB(doc)) = pgrx::JsonB::from_polymorphic_datum(d, false, pg_sys::JSONBOID) else { continue };
                let mut found = Vec::new();
                json_paths(&doc, &mut Vec::new(), &mut found);
                for (path, kind) in found {
                    let Some(at) = desc.paths.iter().position(|p| p.column == jc && p.path == path) else {
                        // no more than the cap leaves room for: past it, an insert takes no lock
                        if desc.paths.len() + row.new_paths.len() < MAX_JSON_PATHS {
                            row.new_paths.push(PathDesc { column: jc, path, kind });
                        }
                        continue;
                    };
                    let text = extract_text(d, &path);
                    let field = desc.path_field(at) as usize;
                    row.texts[field] = text.clone().map(|t| TextOwned { many: false, items: vec![t] });
                    let Some(text) = text else { continue }; // JSON null: NULL everywhere
                    if let Some(col) = desc.path_column(at, &ColumnKind::Keyword) {
                        row.values[col as usize] = Value::Keyword(Cow::Owned(text.clone().into_bytes()));
                    }
                    let mut typed = |k: ColumnKind, v: Option<Value<'static>>| {
                        if let Some(col) = desc.path_column(at, &k) {
                            match v {
                                Some(v) => row.values[col as usize] = v,
                                None => row.impure.push(col),
                            }
                        }
                    };
                    let number = kind == JsonKind::Number;
                    typed(ColumnKind::Int, number.then(|| parses_as(&text, pg_sys::INT8OID)).flatten().map(|d| Value::Int(d.value() as i64)));
                    typed(ColumnKind::Float, number.then(|| parses_as(&text, pg_sys::FLOAT8OID)).flatten().map(|d| scalar(d, pg_sys::FLOAT8OID, &ColumnKind::Float)));
                    typed(ColumnKind::Bool, (kind == JsonKind::Bool).then(|| Value::Bool(text == "true")));
                }
            }
        }
        row
    }

    /// Whether the index holds this row: always, when it covers any column; else unless every
    /// text field is NULL.
    pub(crate) fn is_indexed(&self, desc: &Descriptor) -> bool {
        desc.base.indexes_every_row || self.texts.iter().any(Option::is_some)
    }

    /// Calls `f` with the row's texts as the engine borrows them.
    pub(crate) fn with_texts<R>(&self, f: impl FnOnce(&[Option<TextValue>]) -> R) -> R {
        let strs: Vec<Vec<&str>> = self.texts.iter().map(|t| t.as_ref().map_or(Vec::new(), |t| t.items.iter().map(String::as_str).collect())).collect();
        let tv: Vec<Option<TextValue>> = self.texts.iter().zip(&strs).map(|(t, s)| t.as_ref().map(|t| if t.many { TextValue::Many(s) } else { TextValue::One(s.first().copied().unwrap_or("")) })).collect();
        f(&tv)
    }

    pub(crate) fn add_to(&self, b: &mut Builder, id: u64) -> io::Result<()> {
        for &c in &self.impure {
            b.mark_impure(c);
        }
        self.with_texts(|t| b.add_row(id, t, &self.values))
    }

    /// `add_to` a build's builder if the row fits `within` (`Builder::add_row_within`'s room and spare;
    /// None: it does); whether it did. `refused`: it didn't the last time (`Builder::add_refused`).
    pub(crate) fn add_within(&self, b: &mut Builder, within: Option<(usize, usize)>, id: u64, refused: bool) -> io::Result<bool> {
        let added = match within {
            _ if refused => self.with_texts(|t| b.add_refused(within, id, t, &self.values))?,
            None => return self.add_to(b, id).map(|_| true),
            Some((room, spare)) => self.with_texts(|t| b.add_row_within(room, spare, id, t, &self.values))?,
        };
        if added {
            self.impure.iter().for_each(|&c| b.mark_impure(c));
        }
        Ok(added)
    }

    // ---- bytes (a pending record's body, write-path spec §4.1) ----

    /// The texts half: the non-NULL texts as (field, `many`, items).
    fn put_texts(&self, o: &mut impl Put) -> io::Result<()> {
        let texts: Vec<_> = self.texts.iter().enumerate().filter_map(|(i, t)| t.as_ref().map(|t| (i, t))).collect();
        o.varint(texts.len() as u64)?;
        for (i, t) in texts {
            o.varint(i as u64)?;
            o.put(&[t.many as u8])?;
            o.varint(t.items.len() as u64)?;
            for s in &t.items {
                o.bytes(s.as_bytes())?;
            }
        }
        Ok(())
    }

    /// The values half: the non-NULL values as (column, value), then the impure columns.
    fn put_values(&self, o: &mut impl Put) -> io::Result<()> {
        let values: Vec<_> = self.values.iter().enumerate().filter(|(_, v)| **v != Value::Null).collect();
        o.varint(values.len() as u64)?;
        for (j, v) in values {
            o.varint(j as u64)?;
            value_put(o, v)?;
        }
        o.varint(self.impure.len() as u64)?;
        for &c in &self.impure {
            o.varint(c as u64)?;
        }
        Ok(())
    }

    /// The texts half into `out` (`row-too-large` past its limit).
    pub(crate) fn encode_texts(&self, out: &mut BoundedBuf) -> io::Result<()> {
        self.put_texts(out)
    }

    /// The values half into `out` (`row-too-large` past its limit).
    pub(crate) fn encode_values(&self, out: &mut BoundedBuf) -> io::Result<()> {
        self.put_values(out)
    }

    /// The values half's length, exactly.
    pub(crate) fn values_len(&self) -> usize {
        let mut n = Count(0);
        self.put_values(&mut n).expect("counting never fails");
        n.0
    }

    /// What the raw body takes, nearly: its texts and values, each text's length counted as one byte.
    /// Left out are the rest of a length of 128 or more, and the numbers of fields and columns.
    pub(crate) fn known_bytes(&self) -> usize {
        let texts: usize = self.texts.iter().flatten().flat_map(|t| &t.items).map(|s| s.len() + 1).sum();
        let mut values = Count(0);
        for v in &self.values {
            value_put(&mut values, v).expect("counting never fails");
        }
        texts + values.0
    }

    /// The raw body's length (both halves), exactly.
    pub(crate) fn encoded_len(&self) -> usize {
        let mut n = Count(0);
        self.put_texts(&mut n).expect("counting never fails");
        n.0 + self.values_len()
    }

    /// The raw body (both halves): W0's `encode`, for the tests that compare bodies with it.
    #[cfg(any(test, feature = "pg_test"))]
    pub(crate) fn encode(&self, o: &mut Vec<u8>) {
        self.put_texts(o).expect("a Vec takes every byte");
        self.put_values(o).expect("a Vec takes every byte");
    }

    /// The raw body `encode_texts` and `encode_values` wrote, read strictly (write-path I9) for a
    /// record written under the descriptor's first `record_paths` paths: field numbers strictly
    /// ascending and below `desc.field_count_for(record_paths)`, each field's `many` byte its own
    /// multiplicity (`desc.text_multi`: one item when single, any count when an array), then the
    /// values half through `decode_values`; every byte consumed. Fields and columns past the
    /// record's prefix read NULL.
    pub(crate) fn decode(desc: &Descriptor, record_paths: usize, mut b: &[u8]) -> Option<OwnedRow> {
        let r = &mut b;
        let fields = desc.field_count_for(record_paths)?;
        let mut texts = vec![None; desc.field_count()];
        let mut last = None;
        for _ in 0..read_varint(r)? {
            let i = usize::try_from(read_varint(r)?).ok()?;
            if i >= fields || last.is_some_and(|l| i <= l) {
                return None;
            }
            last = Some(i);
            let many = match take(r, 1)?[0] {
                0 => false,
                1 => true,
                _ => return None,
            };
            let n = read_varint(r)?;
            if many != desc.text_multi(i) || (!many && n != 1) || n > r.len() as u64 {
                return None;
            }
            let mut items = Vec::with_capacity(n as usize);
            for _ in 0..n {
                items.push(String::from_utf8(read_bytes(r)?.to_vec()).ok()?);
            }
            texts[i] = Some(TextOwned { many, items });
        }
        let (values, impure) = decode_values(desc, record_paths, r)?;
        r.is_empty().then_some(OwnedRow { texts, values, impure, new_paths: Vec::new() })
    }
}

/// The values half, shared by both record kinds (write-path I9), for a record written under the
/// descriptor's first `record_paths` paths: columns strictly ascending and below
/// `columns().count_for(record_paths)`, each value valid for its column (`value_in_strict`); the
/// impure references distinct, below that count and of columns that may be impure (a jsonb
/// path's typed column). Columns past the record's prefix are NULL. The caller checks that
/// nothing follows.
pub(crate) fn decode_values(desc: &Descriptor, record_paths: usize, r: &mut &[u8]) -> Option<(Vec<Value<'static>>, Vec<u16>)> {
    let cols = desc.columns();
    let count = cols.count_for(record_paths)?;
    let mut values = vec![Value::Null; desc.column_count()];
    let mut last = None;
    for _ in 0..read_varint(r)? {
        let j = usize::try_from(read_varint(r)?).ok()?;
        if j >= count || last.is_some_and(|l| j <= l) {
            return None;
        }
        last = Some(j);
        values[j] = value_in_strict(r, cols.kind(j)?)?;
    }
    let n = read_varint(r)?;
    if n > count as u64 {
        return None;
    }
    let (mut impure, mut seen) = (Vec::with_capacity(n as usize), vec![false; count]);
    for _ in 0..n {
        let c = usize::try_from(read_varint(r)?).ok()?;
        if c >= count || !cols.kind(c)?.impure_ok || std::mem::replace(&mut seen[c], true) {
            return None;
        }
        impure.push(c as u16);
    }
    Some((values, impure))
}

/// `value_in` for a column of shape `kind`, strictly: the tag must be one the column's kind
/// takes; an array column holds NULL or a Multi whose elements are of its element kind or NULL
/// (no Multi inside), a scalar column no Multi; a Bool byte is 0 or 1; a range has no flag bit
/// above 4, and its bound is NULL exactly when the range is empty or that bound infinite.
fn value_in_strict(r: &mut &[u8], kind: &ColKind) -> Option<Value<'static>> {
    if !kind.multi {
        return scalar_in_strict(r, &kind.element);
    }
    match take(r, 1)?[0] {
        0 => Some(Value::Null),
        13 => {
            let n = read_varint(r)?;
            if n > r.len() as u64 {
                return None;
            }
            Some(Value::Multi(Cow::Owned((0..n).map(|_| scalar_in_strict(r, &kind.element)).collect::<Option<Vec<_>>>()?)))
        }
        _ => None,
    }
}

/// One value of `kind` (or NULL), as `value_in_strict` takes it.
fn scalar_in_strict(r: &mut &[u8], kind: &ColumnKind) -> Option<Value<'static>> {
    use ColumnKind as K;
    let tag = take(r, 1)?[0];
    Some(match (tag, kind) {
        (0, _) => Value::Null,
        (1, K::Int) => Value::Int(i64::from_le_bytes(take(r, 8)?.try_into().ok()?)),
        (2, K::Float) => Value::Float(f64::from_bits(u64::from_le_bytes(take(r, 8)?.try_into().ok()?))),
        (3, K::Numeric { .. } | K::NumericAny) => {
            let digits = i128::from_le_bytes(take(r, 16)?.try_into().ok()?);
            let scale = i16::from_le_bytes(take(r, 2)?.try_into().ok()?);
            Value::Numeric(Decimal::Finite { digits, scale })
        }
        (4, K::Numeric { .. } | K::NumericAny) => Value::Numeric(Decimal::NaN),
        (5, K::Numeric { .. } | K::NumericAny) => Value::Numeric(Decimal::PosInf),
        (6, K::Numeric { .. } | K::NumericAny) => Value::Numeric(Decimal::NegInf),
        (7, K::Bool) => match take(r, 1)?[0] {
            0 => Value::Bool(false),
            1 => Value::Bool(true),
            _ => return None,
        },
        (8, K::Uuid) => Value::Uuid(take(r, 16)?.try_into().ok()?),
        (9, K::Date) => Value::Date(i32::from_le_bytes(take(r, 4)?.try_into().ok()?)),
        (10, K::Timestamp | K::TimestampTz) => Value::Time(i64::from_le_bytes(take(r, 8)?.try_into().ok()?)),
        (11, K::Keyword) => Value::Keyword(Cow::Owned(read_bytes(r)?.to_vec())),
        (12, K::Range(inner)) => {
            let f = take(r, 1)?[0];
            if f >> 5 != 0 {
                return None;
            }
            let flags = RangeFlags { empty: f & 1 != 0, lower_inc: f & 2 != 0, upper_inc: f & 4 != 0, lower_inf: f & 8 != 0, upper_inf: f & 16 != 0 };
            let bound = |r: &mut &[u8], null: bool| {
                let v = scalar_in_strict(r, inner)?;
                ((v == Value::Null) == null && !matches!(v, Value::Range(_))).then_some(v)
            };
            let lower = bound(r, flags.empty || flags.lower_inf)?;
            let upper = bound(r, flags.empty || flags.upper_inf)?;
            Value::Range(Box::new(RangeValue { lower, upper, flags }))
        }
        (14, K::Numeric { .. } | K::NumericAny) => {
            let scale = match kind {
                K::Numeric { scale } => Some(*scale),
                _ => None,
            };
            match Value::numeric_from_text(std::str::from_utf8(read_bytes(r)?).ok()?, scale)? {
                v @ Value::WideNumeric(_) => v,
                _ => return None, // (a narrow one is tag 3)
            }
        }
        _ => return None,
    })
}

/// Where a body's bytes go: a Vec, a `BoundedBuf` (refusing past its limit), or a count.
trait Put {
    fn put(&mut self, b: &[u8]) -> io::Result<()>;

    fn varint(&mut self, mut v: u64) -> io::Result<()> {
        let (mut b, mut n) = ([0u8; 10], 0);
        while v >= 0x80 {
            b[n] = v as u8 | 0x80;
            v >>= 7;
            n += 1;
        }
        b[n] = v as u8;
        self.put(&b[..=n])
    }

    fn bytes(&mut self, b: &[u8]) -> io::Result<()> {
        self.varint(b.len() as u64)?;
        self.put(b)
    }
}

impl Put for Vec<u8> {
    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.extend_from_slice(b);
        Ok(())
    }
}

impl Put for BoundedBuf {
    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.extend(b)
    }

    /// A byte at a time: nearly every varint is one byte, which is a store and not a copy.
    fn varint(&mut self, mut v: u64) -> io::Result<()> {
        while v >= 0x80 {
            self.push(v as u8 | 0x80)?;
            v >>= 7;
        }
        self.push(v as u8)
    }
}

/// Counts the bytes put.
struct Count(usize);

impl Put for Count {
    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.0 += b.len();
        Ok(())
    }
}

/// The bytes of `v`'s varint.
pub(crate) fn varint_len(v: u64) -> usize {
    let mut n = Count(0);
    n.varint(v).expect("counting never fails");
    n.0
}

/// Writes `v` as a LEB128 varint over all of `o`, which is `varint_len(v)` bytes long.
pub(crate) fn put_varint_into(o: &mut [u8], v: u64) {
    /// The bytes put, from the start of a slice.
    struct Fill<'a>(&'a mut [u8], usize);
    impl Put for Fill<'_> {
        fn put(&mut self, b: &[u8]) -> io::Result<()> {
            self.0[self.1..self.1 + b.len()].copy_from_slice(b);
            self.1 += b.len();
            Ok(())
        }
    }
    let mut at = Fill(o, 0);
    at.varint(v).expect("a slice of the varint's length takes it");
    assert_eq!(at.1, at.0.len(), "a varint of {} bytes into {}", at.1, at.0.len());
}

/// A LEB128 varint: at most 10 bytes, the tenth 0 or 1 (no bit past 64 dropped).
pub(crate) fn read_varint(r: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..10 {
        let b = take(r, 1)?[0];
        if i == 9 && b > 1 {
            return None;
        }
        v |= ((b & 0x7f) as u64) << (7 * i);
        if b < 0x80 {
            return Some(v);
        }
    }
    None
}

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (h, rest) = r.split_at_checked(n)?;
    *r = rest;
    Some(h)
}


fn read_bytes<'a>(r: &mut &'a [u8]) -> Option<&'a [u8]> {
    let n = read_varint(r)? as usize;
    take(r, n)
}

pub(crate) fn value_out(o: &mut Vec<u8>, v: &Value) {
    value_put(o, v).expect("a Vec takes every byte")
}

fn value_put(o: &mut impl Put, v: &Value) -> io::Result<()> {
    match v {
        Value::Null => o.put(&[0]),
        Value::Int(i) => {
            o.put(&[1])?;
            o.put(&i.to_le_bytes())
        }
        Value::Float(f) => {
            o.put(&[2])?;
            o.put(&f.to_bits().to_le_bytes())
        }
        Value::Numeric(d) => match d {
            Decimal::Finite { digits, scale } => {
                o.put(&[3])?;
                o.put(&digits.to_le_bytes())?;
                o.put(&scale.to_le_bytes())
            }
            Decimal::NaN => o.put(&[4]),
            Decimal::PosInf => o.put(&[5]),
            Decimal::NegInf => o.put(&[6]),
        },
        Value::Bool(b) => o.put(&[7, *b as u8]),
        Value::Uuid(u) => {
            o.put(&[8])?;
            o.put(u)
        }
        Value::Date(d) => {
            o.put(&[9])?;
            o.put(&d.to_le_bytes())
        }
        Value::Time(t) => {
            o.put(&[10])?;
            o.put(&t.to_le_bytes())
        }
        Value::Keyword(k) => {
            o.put(&[11])?;
            o.bytes(k)
        }
        Value::Range(r) => {
            let f = r.flags;
            o.put(&[12, f.empty as u8 | (f.lower_inc as u8) << 1 | (f.upper_inc as u8) << 2 | (f.lower_inf as u8) << 3 | (f.upper_inf as u8) << 4])?;
            value_put(o, &r.lower)?;
            value_put(o, &r.upper)
        }
        Value::Multi(vs) => {
            o.put(&[13])?;
            o.varint(vs.len() as u64)?;
            for v in vs.iter() {
                value_put(o, v)?;
            }
            Ok(())
        }
        // its text at its display scale (decoded at its column's: `value_in`)
        Value::WideNumeric(_) => {
            o.put(&[14])?;
            o.bytes(v.numeric_text().unwrap_or_else(|| row_error(format!("a wide numeric outside Postgres's bounds: {v:.80?}"))).as_bytes())
        }
        _ => row_error("a value kind the encoding doesn't know".into()),
    }
}

/// The value `value_out` wrote, of kind `kind` (an array's element kind for its elements; None for
/// a jsonb path's column): a wide numeric's text is read at its column's scale (A5's B2). None for
/// bytes it never writes.
pub(crate) fn value_in(r: &mut &[u8], depth: u32, kind: Option<&ColumnKind>) -> Option<Value<'static>> {
    if depth > 4 {
        return None;
    }
    let tag = take(r, 1)?[0];
    Some(match tag {
        0 => Value::Null,
        1 => Value::Int(i64::from_le_bytes(take(r, 8)?.try_into().ok()?)),
        2 => Value::Float(f64::from_bits(u64::from_le_bytes(take(r, 8)?.try_into().ok()?))),
        3 => {
            let digits = i128::from_le_bytes(take(r, 16)?.try_into().ok()?);
            let scale = i16::from_le_bytes(take(r, 2)?.try_into().ok()?);
            Value::Numeric(Decimal::Finite { digits, scale })
        }
        4 => Value::Numeric(Decimal::NaN),
        5 => Value::Numeric(Decimal::PosInf),
        6 => Value::Numeric(Decimal::NegInf),
        7 => Value::Bool(take(r, 1)?[0] != 0),
        8 => Value::Uuid(take(r, 16)?.try_into().ok()?),
        9 => Value::Date(i32::from_le_bytes(take(r, 4)?.try_into().ok()?)),
        10 => Value::Time(i64::from_le_bytes(take(r, 8)?.try_into().ok()?)),
        11 => Value::Keyword(Cow::Owned(read_bytes(r)?.to_vec())),
        12 => {
            let f = take(r, 1)?[0];
            let flags = RangeFlags { empty: f & 1 != 0, lower_inc: f & 2 != 0, upper_inc: f & 4 != 0, lower_inf: f & 8 != 0, upper_inf: f & 16 != 0 };
            let Some(ColumnKind::Range(inner)) = kind else { return None };
            let (lower, upper) = (value_in(r, depth + 1, Some(inner))?, value_in(r, depth + 1, Some(inner))?);
            Value::Range(Box::new(RangeValue { lower, upper, flags }))
        }
        13 => {
            let n = read_varint(r)? as usize;
            if n > r.len() {
                return None;
            }
            Value::Multi(Cow::Owned((0..n).map(|_| value_in(r, depth + 1, kind)).collect::<Option<Vec<_>>>()?))
        }
        14 => {
            let scale = match kind {
                Some(ColumnKind::Numeric { scale }) => Some(*scale),
                Some(ColumnKind::NumericAny) => None,
                _ => return None,
            };
            match Value::numeric_from_text(std::str::from_utf8(read_bytes(r)?).ok()?, scale)? {
                v @ Value::WideNumeric(_) => v,
                _ => return None, // (a narrow one is tag 3)
            }
        }
        _ => return None,
    })
}
