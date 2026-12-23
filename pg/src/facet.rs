//! `bitbm25.facet` (spec "bitbm25.facet"; plan Task 14): an ordinary aggregate counting values into
//! jsonb buckets, which runs without the index too; the aggregate scan computes the same buckets in
//! the index (`scan::agg`) and renders them with `render`, so the two agree. And the setting
//! `bitbm25.enable_aggregate_scan`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};

use pgrx::prelude::*;

use crate::diag::Diag;

/// `bitbm25.enable_aggregate_scan` (spec "Feature class and switches"): off, every aggregate and
/// facet runs in Postgres.
pub(crate) static ENABLE_AGGREGATE_SCAN: pgrx::GucSetting<bool> = pgrx::GucSetting::<bool>::new(true);

pub(crate) fn register_guc() {
    pgrx::GucRegistry::define_bool_guc(
        c"bitbm25.enable_aggregate_scan",
        c"Lets the planner compute aggregates, GROUP BY keys and facets in a bitbm25 index.",
        c"Off: every aggregate and facet runs in Postgres.",
        &ENABLE_AGGREGATE_SCAN,
        pgrx::GucContext::Userset,
        pgrx::GucFlags::default(),
    );
}

/// A text key's bytes, in the engine's order of keywords.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bytes(pub(crate) Vec<u8>);

impl Ord for Bytes {
    fn cmp(&self, other: &Bytes) -> std::cmp::Ordering {
        ::bitbm25::cmp_keywords(&self.0, &other.0)
    }
}

impl PartialOrd for Bytes {
    fn partial_cmp(&self, other: &Bytes) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A bucket's key, in Postgres's btree order for its kind (text by bytes, whatever the collation).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FacetKey {
    Int(i64),
    Bool(bool),
    Date(i32),
    Time(i64),
    Uuid([u8; 16]),
    Text(Bytes),
}

impl FacetKey {
    /// An engine bucket's key; None for the NULL rows' bucket.
    pub(crate) fn of_value(v: &::bitbm25::Value) -> Option<FacetKey> {
        use ::bitbm25::Value;
        Some(match v {
            Value::Null => return None,
            Value::Int(i) => FacetKey::Int(*i),
            Value::Bool(b) => FacetKey::Bool(*b),
            Value::Date(d) => FacetKey::Date(*d),
            Value::Time(t) => FacetKey::Time(*t),
            Value::Uuid(u) => FacetKey::Uuid(*u),
            Value::Keyword(k) => FacetKey::Text(Bytes(k.to_vec())),
            v => Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("a facet bucket {v:?} of no kind facet counts")).raise(),
        })
    }
}

/// The type whose values `bitbm25.facet` counts for input type `ty` (an array's element type, its
/// domains' base types), and whether `ty` is an array; None for a type it doesn't count.
pub(crate) unsafe fn input_kind(ty: pg_sys::Oid) -> Option<(pg_sys::Oid, bool)> {
    use pg_sys::*;
    let counted = |t: Oid| matches!(t, INT2OID | INT4OID | INT8OID | BOOLOID | DATEOID | TIMESTAMPOID | TIMESTAMPTZOID | UUIDOID | TEXTOID | VARCHAROID);
    // SAFETY: catalog lookups.
    unsafe {
        let ty = getBaseType(ty);
        if counted(ty) {
            return Some((ty, false));
        }
        let elem = get_element_type(ty);
        (elem != InvalidOid && counted(getBaseType(elem))).then(|| (getBaseType(elem), true))
    }
}

/// A value of type `elem` (one `input_kind` counts) as its key.
unsafe fn key_of(d: pg_sys::Datum, elem: pg_sys::Oid) -> FacetKey {
    use pg_sys::*;
    // SAFETY: a datum of type `elem`.
    unsafe {
        match elem {
            INT2OID => FacetKey::Int(d.value() as i16 as i64),
            INT4OID => FacetKey::Int(d.value() as i32 as i64),
            INT8OID => FacetKey::Int(d.value() as i64),
            BOOLOID => FacetKey::Bool(d.value() != 0),
            DATEOID => FacetKey::Date(d.value() as i32),
            TIMESTAMPOID | TIMESTAMPTZOID => FacetKey::Time(d.value() as i64),
            UUIDOID => FacetKey::Uuid(*d.cast_mut_ptr::<[u8; 16]>()),
            _ => FacetKey::Text(Bytes(<&[u8] as FromDatum>::from_polymorphic_datum(d, false, TEXTOID).unwrap_or_default().to_vec())),
        }
    }
}

/// A key's text: the output function `out`'s of its type `elem`.
unsafe fn key_text(k: &FacetKey, elem: pg_sys::Oid, out: pg_sys::Oid) -> CString {
    use pg_sys::*;
    // SAFETY: a datum of type `elem` for its output function.
    unsafe {
        let d = match k {
            FacetKey::Text(b) => return CString::new(b.0.clone()).expect("text holds no NUL"),
            FacetKey::Int(i) if elem == INT2OID => Datum::from(*i as i16),
            FacetKey::Int(i) if elem == INT4OID => Datum::from(*i as i32),
            FacetKey::Int(i) => Datum::from(*i),
            FacetKey::Bool(b) => Datum::from(*b),
            FacetKey::Date(x) => Datum::from(*x),
            FacetKey::Time(t) => Datum::from(*t),
            FacetKey::Uuid(u) => Datum::from(u.as_ptr()),
        };
        CStr::from_ptr(OidOutputFunctionCall(out, d)).to_owned()
    }
}

/// The facet's value: `{"buckets": [{"key": <text>, "count": n}, ...], "other": n, "null": n}`,
/// buckets by count descending then key ascending, at most `top` of them ("other": the counts of
/// the rest), `nulls` the NULL rows (A6, A7).
pub(crate) unsafe fn render(mut buckets: Vec<(FacetKey, u64)>, nulls: u64, top: Option<u32>, elem: pg_sys::Oid) -> pg_sys::Datum {
    buckets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let keep = top.map_or(buckets.len(), |t| (t as usize).min(buckets.len()));
    let other: u64 = buckets[keep..].iter().map(|b| b.1).sum();
    // SAFETY: a StringInfo of the current context; Postgres's own JSON escaping and input.
    unsafe {
        let (mut out, mut varlena) = (pg_sys::InvalidOid, false);
        pg_sys::getTypeOutputInfo(elem, &mut out, &mut varlena);
        let buf = pg_sys::makeStringInfo();
        let put = |s: &str| pg_sys::appendBinaryStringInfo(buf, s.as_ptr().cast(), s.len() as i32);
        put("{\"buckets\": [");
        for (i, (k, n)) in buckets[..keep].iter().enumerate() {
            put(if i == 0 { "{\"key\": " } else { ", {\"key\": " });
            pg_sys::escape_json(buf, key_text(k, elem, out).as_ptr());
            put(&format!(", \"count\": {n}}}"));
        }
        put(&format!("], \"other\": {other}, \"null\": {nulls}}}"));
        pgrx::direct_function_call_as_datum(pg_sys::jsonb_in, &[Some(pg_sys::Datum::from((*buf).data))]).expect("jsonb")
    }
}

/// `facet-top-invalid` for a negative `top`.
pub(crate) fn negative_top(top: i32) -> ! {
    Diag::new("facet-top-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.facet's top must be 0 or more, not {top}"))
        .hint("Pass a top of 0 or more (the same for every row), or NULL for every bucket.")
        .raise()
}

/// The aggregate's state: its input's kind, the buckets, the NULL rows, and `top` as the first row
/// gave it.
struct State {
    elem: pg_sys::Oid,
    array: bool,
    buckets: BTreeMap<FacetKey, u64>,
    nulls: u64,
    top: Option<i32>,
}

#[pg_guard]
unsafe extern "C-unwind" fn drop_state(arg: *mut std::ffi::c_void) {
    // SAFETY: the Box `transfn` made, dropped once, when its aggregate context is reset or deleted.
    unsafe { drop(Box::from_raw(arg.cast::<State>())) }
}

/// `bitbm25.facet_transfn(internal, anyelement[, int])`, not strict: the state made on the first
/// row (in the aggregate's context, which drops it when reset), then each row counted.
unsafe fn transfn(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    // SAFETY: the aggregate's call: its arguments, its context.
    unsafe {
        let mut cx: pg_sys::MemoryContext = std::ptr::null_mut();
        if pg_sys::AggCheckCallContext(fcinfo, &mut cx) == 0 {
            Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "bitbm25.facet_transfn called outside an aggregate").raise()
        }
        let args = (*fcinfo).args.as_slice((*fcinfo).nargs as usize);
        let top = args.get(2).filter(|a| !a.isnull).map(|a| a.value.value() as i32);
        let state = if args[0].isnull {
            let ty = pg_sys::get_fn_expr_argtype((*fcinfo).flinfo, 1);
            let Some((elem, array)) = input_kind(ty) else {
                let name = CStr::from_ptr(pg_sys::format_type_be(ty)).to_string_lossy().into_owned();
                Diag::new("facet-type-unsupported", PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED, format!("bitbm25.facet does not count values of type {name}"))
                    .hint("bitbm25.facet counts keyword, integer, bool, date, timestamp, timestamptz and uuid values and arrays of them.")
                    .raise()
            };
            if let Some(t) = top.filter(|&t| t < 0) {
                negative_top(t)
            }
            // ponytail: the Box is Rust's heap, unseen by HashAggregate's memory accounting; a
            // palloc'd state if spilling decisions need it
            let cb = pg_sys::MemoryContextAlloc(cx, std::mem::size_of::<pg_sys::MemoryContextCallback>()).cast::<pg_sys::MemoryContextCallback>();
            let st = Box::into_raw(Box::new(State { elem, array, buckets: BTreeMap::new(), nulls: 0, top }));
            (*cb).func = Some(drop_state);
            (*cb).arg = st.cast();
            pg_sys::MemoryContextRegisterResetCallback(cx, cb);
            st
        } else {
            args[0].value.cast_mut_ptr::<State>()
        };
        let st = &mut *state;
        if st.top != top {
            let show = |t: Option<i32>| t.map_or("NULL".to_string(), |t| t.to_string());
            Diag::new("facet-top-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("bitbm25.facet's top must be the same for every row, not {} and then {}", show(st.top), show(top)))
                .hint("Pass a top of 0 or more (the same for every row), or NULL for every bucket.")
                .raise()
        }
        if args[1].isnull {
            st.nulls += 1;
        } else if st.array {
            // each distinct non-NULL element once, of every dimension
            let a = pg_sys::pg_detoast_datum(args[1].value.cast_mut_ptr()).cast::<pg_sys::ArrayType>();
            let (mut len, mut byval, mut align) = (0i16, false, 0 as std::ffi::c_char);
            pg_sys::get_typlenbyvalalign((*a).elemtype, &mut len, &mut byval, &mut align);
            let (mut datums, mut nulls, mut n) = (std::ptr::null_mut(), std::ptr::null_mut(), 0);
            pg_sys::deconstruct_array(a, (*a).elemtype, len as i32, byval, align, &mut datums, &mut nulls, &mut n);
            let row: BTreeSet<FacetKey> = (0..n as usize).filter(|&i| !*nulls.add(i)).map(|i| key_of(*datums.add(i), st.elem)).collect();
            for k in row {
                *st.buckets.entry(k).or_default() += 1;
            }
        } else {
            *st.buckets.entry(key_of(args[1].value, st.elem)).or_default() += 1;
        }
        (*fcinfo).isnull = false;
        pg_sys::Datum::from(state)
    }
}

/// `bitbm25.facet_finalfn(internal)`, not strict: no row is no bucket (M11).
unsafe fn finalfn(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
    // SAFETY: the aggregate's call; its state, as `transfn` made it, read only.
    unsafe {
        let arg = (*fcinfo).args.as_slice(1)[0];
        (*fcinfo).isnull = false;
        if arg.isnull {
            return render(Vec::new(), 0, None, pg_sys::TEXTOID);
        }
        let st = &*arg.value.cast_mut_ptr::<State>();
        render(st.buckets.iter().map(|(k, n)| (k.clone(), *n)).collect(), st.nulls, st.top.map(|t| t as u32), st.elem)
    }
}

#[pg_schema]
mod bitbm25 {
    use pgrx::prelude::*;

    #[no_mangle]
    #[doc(hidden)]
    pub extern "C" fn pg_finfo_bitbm25_facet_transfn() -> &'static pg_sys::Pg_finfo_record {
        const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
        &V1
    }

    #[no_mangle]
    #[pg_guard]
    pub unsafe extern "C-unwind" fn bitbm25_facet_transfn(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
        // SAFETY: Postgres's call of the aggregate's transition function.
        unsafe { super::transfn(fcinfo) }
    }

    #[no_mangle]
    #[doc(hidden)]
    pub extern "C" fn pg_finfo_bitbm25_facet_finalfn() -> &'static pg_sys::Pg_finfo_record {
        const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
        &V1
    }

    #[no_mangle]
    #[pg_guard]
    pub unsafe extern "C-unwind" fn bitbm25_facet_finalfn(fcinfo: pg_sys::FunctionCallInfo) -> pg_sys::Datum {
        // SAFETY: Postgres's call of the aggregate's final function.
        unsafe { super::finalfn(fcinfo) }
    }

    // (the final function is STABLE: keys are rendered by output functions that read DateStyle
    // and TimeZone)
    extension_sql!(
        "CREATE FUNCTION bitbm25.facet_transfn(internal, anyelement) RETURNS internal
             LANGUAGE c CALLED ON NULL INPUT IMMUTABLE PARALLEL SAFE AS 'MODULE_PATHNAME', 'bitbm25_facet_transfn';
         CREATE FUNCTION bitbm25.facet_transfn(internal, anyelement, int) RETURNS internal
             LANGUAGE c CALLED ON NULL INPUT IMMUTABLE PARALLEL SAFE AS 'MODULE_PATHNAME', 'bitbm25_facet_transfn';
         CREATE FUNCTION bitbm25.facet_finalfn(internal) RETURNS jsonb
             LANGUAGE c CALLED ON NULL INPUT STABLE PARALLEL SAFE AS 'MODULE_PATHNAME', 'bitbm25_facet_finalfn';
         CREATE AGGREGATE bitbm25.facet(anyelement) (SFUNC = bitbm25.facet_transfn, STYPE = internal, FINALFUNC = bitbm25.facet_finalfn);
         CREATE AGGREGATE bitbm25.facet(anyelement, int) (SFUNC = bitbm25.facet_transfn, STYPE = internal, FINALFUNC = bitbm25.facet_finalfn);",
        name = "bitbm25_facet"
    );
}
