//! The schema descriptor (spec "The built schema"): what an index's fields and columns are, by
//! schema index, resolved once from the catalog at build and stored in its own copy-on-write page
//! chain. Its identity is a base fingerprint over the catalog-derived part plus the number of
//! jsonb paths discovered since (spec "Descriptor ancestry"); a segment or pending entry records
//! that pair.

use std::ffi::CStr;
use std::sync::Arc;

use bitbm25::{ColumnKind, ColumnSpec, FieldSpec, Params, PositionGaps, SchemaId};
use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::diag::Diag;

/// One text field the catalog declares.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FieldDesc {
    /// The index column (1-based).
    pub(crate) column: i16,
    pub(crate) analyzer: String,
    /// Empty when queries use `analyzer`.
    pub(crate) search_analyzer: String,
    pub(crate) analysis_version: u32,
    pub(crate) k1: f64,
    pub(crate) b: f64,
    pub(crate) positions: bool,
    pub(crate) gaps: PositionGaps,
}

/// One covered column the catalog declares.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColumnDesc {
    pub(crate) column: i16,
    pub(crate) kind: ColumnKind,
    pub(crate) pg_type: pg_sys::Oid,
    pub(crate) typmod: i32,
    pub(crate) collation: pg_sys::Oid,
    pub(crate) multi: bool,
}

/// What the first value seen at a jsonb path was, which fixes the sub-columns it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JsonKind {
    Number,
    Bool,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PathDesc {
    pub(crate) column: i16,
    pub(crate) path: Vec<String>,
    pub(crate) kind: JsonKind,
}

/// Everything the catalog alone determines; the base fingerprint covers exactly this.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BaseDescriptor {
    pub(crate) fields: Vec<FieldDesc>,
    pub(crate) columns: Vec<ColumnDesc>,
    pub(crate) json_columns: Vec<i16>,
    /// The `order_field` option resolved to an index column, if given.
    pub(crate) order_option: Option<i16>,
    pub(crate) tuning: String,
    pub(crate) indexes_every_row: bool,
    /// The settings of every jsonb text sub-field (the index-level options, resolved at build:
    /// jsonb columns take no opclass parameters); None without jsonb columns.
    pub(crate) json: Option<FieldDesc>,
    /// The `partition_by` option resolved to index columns, in its order; empty without it.
    pub(crate) partition_by: Vec<i16>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Descriptor {
    pub(crate) base: BaseDescriptor,
    /// The field whose lengths order rows (a build decision, outside the fingerprint); None for an
    /// index with no declared text field. Its segments then record their own: the longest jsonb path.
    pub(crate) order_field: Option<u16>,
    pub(crate) paths: Vec<PathDesc>,
    /// `partition_by`'s key ranges, chosen at build (outside the fingerprint, as `order_field`);
    /// None without the option.
    pub(crate) ranges: Option<Ranges>,
    /// Derived from `base`, `paths` and the key columns' types in every constructor (`new`,
    /// `with_paths`, `decode`, `fresh`): the paths are never changed in place.
    derived: Derived,
}

#[derive(Clone, Debug, PartialEq)]
struct Derived {
    columns: ColumnTable,
    /// Per declared text field: whether its column is a text array (its rows hold many items).
    text_multi: Vec<bool>,
}

/// A column's decoding shape (write-path I9): its element kind, whether it is an array (whose
/// elements may each be NULL; a scalar column holds no Multi), and whether a row may mark it
/// impure (a jsonb path's typed column, whose value was coerced).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColKind {
    pub(crate) element: ColumnKind,
    pub(crate) multi: bool,
    pub(crate) impure_ok: bool,
}

/// The engine columns of a descriptor, and how many a record of each path prefix has.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColumnTable {
    /// `[k]`: the columns of a descriptor holding `paths[..k]`; `paths.len() + 1` entries.
    prefix_columns: Vec<u32>,
    kinds: Vec<ColKind>,
}

impl ColumnTable {
    fn new(base: &BaseDescriptor, paths: &[PathDesc]) -> ColumnTable {
        let mut kinds: Vec<ColKind> = base.columns.iter().map(|c| ColKind { element: c.kind.clone(), multi: c.multi, impure_ok: false }).collect();
        let mut prefix_columns = Vec::with_capacity(paths.len() + 1);
        prefix_columns.push(kinds.len() as u32);
        for p in paths {
            kinds.extend(Descriptor::path_columns(p).into_iter().map(|k| ColKind { impure_ok: k != ColumnKind::Keyword, element: k, multi: false }));
            prefix_columns.push(kinds.len() as u32);
        }
        ColumnTable { prefix_columns, kinds }
    }

    /// The columns of a record written under the first `paths` paths; None past the descriptor's.
    pub(crate) fn count_for(&self, paths: usize) -> Option<usize> {
        self.prefix_columns.get(paths).map(|&n| n as usize)
    }

    pub(crate) fn kind(&self, col: usize) -> Option<&ColKind> {
        self.kinds.get(col)
    }
}

/// `partition_by`'s key ranges (spec §5): `count` ranges of non-NULL keys split at `cuts`
/// (ascending key tuples, `count - 1` of them), then one more of keys with a NULL, last.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ranges {
    pub(crate) cuts: Vec<Vec<bitbm25::Value<'static>>>,
    pub(crate) count: u16,
}

impl Ranges {
    /// The range of `key` (one value per key column): the number of cuts at or below it in
    /// Postgres's order, column by column, so a key equal to a cut belongs to the range above it;
    /// a key with a NULL: the NULL range, `count`.
    pub(crate) fn range_of(&self, key: &[bitbm25::Value]) -> u16 {
        if key.iter().any(|v| matches!(v, bitbm25::Value::Null)) {
            return self.count;
        }
        let n = self.cuts.partition_point(|c| key_cmp(c, key) != std::cmp::Ordering::Greater);
        u16::try_from(n).expect("fewer cuts than ranges")
    }

    /// The one range every row of a segment lies in, from its key columns' bounds (one per key
    /// column, in `partition_by`'s order); None when they allow more than one. A key column NULL
    /// in every row puts every row in the NULL range; otherwise a NULL anywhere, or a cut whose
    /// first column falls within the first column's bounds (where a later column decides), leaves
    /// the segment unplaced. Exact for a one-column key: a segment inside one range is placed.
    pub(crate) fn place(&self, bounds: &[bitbm25::ColumnBounds]) -> Option<u16> {
        let g = self.group(bounds)?;
        (g.lo == g.hi && (!g.nulls || g.lo == self.count)).then_some(g.lo)
    }

    /// A segment's merge group (spec §5, R31), from its key columns' bounds: the ranges from
    /// `lo` to `hi` whose cuts' first values cover its first column's bounds (one range, for a
    /// segment within one range of a one-column key), and whether a key column holds a NULL. A
    /// key column NULL in every row: the NULL range alone. None when the bounds tell nothing (no
    /// row). Segments of one group merge into a segment of that group, never wider.
    pub(crate) fn group(&self, bounds: &[bitbm25::ColumnBounds]) -> Option<Group> {
        self.group_of(&bounds.iter().map(|b| (b.min_max.as_ref().map(|(min, max)| (min, max)), b.nulls)).collect::<Vec<_>>())
    }

    /// `group`, from bounds read in place.
    pub(crate) fn group_in_place(&self, bounds: &[bitbm25::ColumnBoundsRef]) -> Option<Group> {
        self.group_of(&bounds.iter().map(|b| (b.min_max.as_ref().map(|(min, max)| (min, max)), b.nulls)).collect::<Vec<_>>())
    }

    /// `group`, from each key column's least and greatest value, and whether it holds a NULL.
    #[allow(clippy::type_complexity)]
    fn group_of<'b, 'v>(&self, bounds: &[(Option<(&'b bitbm25::Value<'v>, &'b bitbm25::Value<'v>)>, bool)]) -> Option<Group> {
        use std::cmp::Ordering::{Equal, Less};
        if bounds.iter().any(|b| b.0.is_none() && b.1) {
            return Some(Group { lo: self.count, hi: self.count, nulls: true });
        }
        let (min, max) = bounds.first()?.0?;
        let single = bounds.len() == 1;
        // cuts below every key, and cuts at or below the greatest
        let lo = self.cuts.partition_point(|c| match c[0].pg_cmp(min) {
            Some(Less) => true,
            Some(Equal) => single,
            _ => false,
        });
        let hi = self.cuts.partition_point(|c| matches!(c[0].pg_cmp(max), Some(Less | Equal)));
        let at = |n: usize| u16::try_from(n).expect("fewer cuts than ranges");
        Some(Group { lo: at(lo), hi: at(hi), nulls: bounds.iter().any(|b| b.1) })
    }

    fn encode(&self, w: &mut Out) {
        w.u16(self.count);
        w.u32(self.cuts.len() as u32);
        for c in &self.cuts {
            let t = bitbm25::SortTuple { keys: c.iter().cloned().map(bitbm25::SortValue::Value).collect(), id: 0 }.to_bytes();
            w.u32(t.len() as u32);
            w.0.extend_from_slice(&t);
        }
    }

    fn decode(r: &mut In) -> Ranges {
        let count = r.u16();
        let cuts = (0..r.count(4))
            .map(|_| {
                let n = r.u32() as usize;
                let Some((b, rest)) = r.0.split_at_checked(n) else { corrupt("cut short".into()) };
                r.0 = rest;
                let t = bitbm25::SortTuple::from_bytes(b).unwrap_or_else(|e| corrupt(format!("a partition_by cut: {e}")));
                t.keys
                    .into_iter()
                    .map(|k| match k {
                        bitbm25::SortValue::Value(v) => v,
                        bitbm25::SortValue::Score(_) => corrupt("a partition_by cut holds a score".into()),
                    })
                    .collect()
            })
            .collect();
        Ranges { cuts, count }
    }
}

/// A segment's merge group (`Ranges::group`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Group {
    pub(crate) lo: u16,
    pub(crate) hi: u16,
    pub(crate) nulls: bool,
}

/// Two key tuples in Postgres's order, column by column (`Value::pg_cmp`).
pub(crate) fn key_cmp(a: &[bitbm25::Value], b: &[bitbm25::Value]) -> std::cmp::Ordering {
    for (x, y) in a.iter().zip(b) {
        match x.pg_cmp(y) {
            Some(std::cmp::Ordering::Equal) => {}
            Some(o) => return o,
            None => Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, format!("partition_by key values {x:?} and {y:?} have no order")).hint("This is a bug in pg_bitbm25; please report it.").raise(),
        }
    }
    a.len().cmp(&b.len())
}

/// 2: the jsonb sub-fields' settings (`json`) replaced `json_analyzer`. 3: keyword arrays keep
/// their NULL elements; numrange columns (kind tag 11). 4: a jsonb-only index holds its rows from
/// before its first path (segments with no field and no column). 5: `partition_by`'s columns and
/// key ranges; written only by an index with the option, every other one stays version 4, byte
/// for byte (`UNPARTITIONED`).
pub(crate) const VERSION: u32 = 5;
const UNPARTITIONED: u32 = 4;

// ---- catalog resolution ----

fn type_name(t: pg_sys::Oid, typmod: i32) -> String {
    // SAFETY: a catalog lookup that returns a palloc'd name.
    unsafe { CStr::from_ptr(pg_sys::format_type_with_typemod(t, typmod)).to_string_lossy().into_owned() }
}

fn refuse(id: &'static str, msg: String, hint: String) -> ! {
    Diag::new(id, PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, msg).hint(hint).raise()
}

/// The scalar kind of `t` (with `typmod`), for a typed column; None for anything else.
fn scalar_kind(t: pg_sys::Oid, typmod: i32) -> Option<ColumnKind> {
    use pg_sys::*;
    Some(match t {
        INT2OID | INT4OID | INT8OID => ColumnKind::Int,
        FLOAT4OID | FLOAT8OID => ColumnKind::Float,
        // of any precision: a value whose digits at its scale an i128 holds is narrow, others wide
        NUMERICOID if typmod < 0 => ColumnKind::NumericAny,
        NUMERICOID => {
            // numeric's typmod keeps the scale in its low 11 bits, sign-extended (Postgres 15+)
            let raw = (typmod - VARHDRSZ as i32) & 0x7ff;
            ColumnKind::Numeric { scale: ((raw ^ 1024) - 1024) as i16 }
        }
        BOOLOID => ColumnKind::Bool,
        UUIDOID => ColumnKind::Uuid,
        DATEOID => ColumnKind::Date,
        TIMESTAMPOID => ColumnKind::Timestamp,
        TIMESTAMPTZOID => ColumnKind::TimestampTz,
        _ => return None,
    })
}

/// The kind of a column under `bitbm25_column_ops`: a scalar, a range over one, or an array of
/// scalars (multi-valued).
fn column_kind(t: pg_sys::Oid, typmod: i32, column: &str) -> (ColumnKind, bool) {
    use pg_sys::*;
    if let Some(k) = scalar_kind(t, typmod) {
        return (k, false);
    }
    let range = match t {
        INT4RANGEOID | INT8RANGEOID => Some(ColumnKind::Int),
        DATERANGEOID => Some(ColumnKind::Date),
        TSRANGEOID => Some(ColumnKind::Timestamp),
        TSTZRANGEOID => Some(ColumnKind::TimestampTz),
        // each bound at its own display scale, of any precision
        NUMRANGEOID => Some(ColumnKind::NumericAny),
        _ => None,
    };
    if let Some(k) = range {
        return (ColumnKind::Range(Box::new(k)), false);
    }
    // SAFETY: a catalog lookup; InvalidOid for a type that isn't an array.
    let elem = unsafe { get_element_type(t) };
    if elem != InvalidOid && elem != TEXTOID && elem != VARCHAROID {
        if let Some(k) = scalar_kind(elem, typmod) {
            return (k, true);
        }
    }
    let hint = match t {
        TEXTOID | TEXTARRAYOID => format!("Text is a searchable field by default; for exact values write ({column} bitbm25_keyword_ops)."),
        VARCHARARRAYOID => format!("Index the expression ({column}::text[]) instead."),
        _ => "The supported kinds are integers, floats, numeric, bool, uuid, date, timestamp, timestamptz, their ranges and arrays, text, and jsonb.".to_string(),
    };
    refuse("column-type-unsupported", format!("bitbm25 can't cover column \"{column}\" of type {}", type_name(t, typmod)), hint)
}

/// Column `i` of `desc`, as Postgres's macro TupleDescAttr finds it (18 keeps them after the compact ones).
pub(crate) unsafe fn attribute(desc: pg_sys::TupleDesc, i: usize) -> *const pg_sys::FormData_pg_attribute {
    // SAFETY: a tuple descriptor with more than `i` columns.
    unsafe {
        #[cfg(feature = "pg17")]
        let all = (*desc).attrs.as_ptr();
        #[cfg(feature = "pg18")]
        let all = desc.cast::<u8>().add(std::mem::offset_of!(pg_sys::TupleDescData, compact_attrs) + (*desc).natts as usize * std::mem::size_of::<pg_sys::CompactAttribute>()).cast::<pg_sys::FormData_pg_attribute>();
        all.add(i)
    }
}

/// Whether the covered columns of `index` have the types it was built with, so that the values it holds are
/// the table's. Another modifier alone is another kind of value for a numeric that has another scale, or
/// none; every other column only got wider.
pub(crate) fn holds_column_types(index: &PgRelation, built: &BaseDescriptor) -> bool {
    built.columns.iter().all(|c| {
        // SAFETY: an open index's tuple descriptor, which has every column that it was built with.
        let (t, typmod) = unsafe {
            let a = attribute((*index.as_ptr()).rd_att, c.column as usize - 1);
            ((*a).atttypid, (*a).atttypmod)
        };
        t == c.pg_type && (typmod == c.typmod || c.kind == ColumnKind::Keyword || column_kind(t, typmod, "").0 == c.kind)
    })
}

/// What an index column's opclass makes it.
pub(crate) enum Opclass {
    Text,
    Json,
    Keyword,
    Column,
}

/// The opclass kind of index column `i`, from its opclass input type (and, for the two
/// `anyelement` opclasses, its family: `bitbm25_column_ops` is the default one).
pub(crate) fn opclass_of(index: &PgRelation, i: usize) -> Opclass {
    // SAFETY: an open index's per-column opclass input types and families, one per key column.
    unsafe {
        let rel = index.as_ptr();
        match *(*rel).rd_opcintype.add(i) {
            pg_sys::TEXTOID | pg_sys::TEXTARRAYOID => Opclass::Text,
            pg_sys::JSONBOID => Opclass::Json,
            _ => {
                let default = pg_sys::GetDefaultOpClass(pg_sys::ANYELEMENTOID, (*(*rel).rd_rel).relam);
                if *(*rel).rd_opfamily.add(i) == pg_sys::get_opclass_family(default) { Opclass::Column } else { Opclass::Keyword }
            }
        }
    }
}

impl FieldDesc {
    /// Index column `column`'s field settings: its opclass parameters over the index's options.
    fn resolve(index: &PgRelation, column: i16) -> FieldDesc {
        let f = crate::options::field_options(index, column);
        FieldDesc {
            column,
            analyzer: f.analyzer.to_string(),
            search_analyzer: f.search_analyzer.map(|a| a.to_string()).unwrap_or_default(),
            analysis_version: bitbm25::ANALYSIS_VERSION,
            k1: f.params.k1,
            b: f.params.b,
            positions: f.positions,
            gaps: f.gaps,
        }
    }

    fn encode(&self, w: &mut Out) {
        w.i16(self.column);
        w.str(&self.analyzer);
        w.str(&self.search_analyzer);
        w.u32(self.analysis_version);
        w.u64(self.k1.to_bits());
        w.u64(self.b.to_bits());
        w.u8(self.positions as u8);
        w.u8(matches!(self.gaps, PositionGaps::Preserve) as u8);
    }

    fn decode(r: &mut In) -> FieldDesc {
        FieldDesc {
            column: r.i16(),
            analyzer: r.str(),
            search_analyzer: r.str(),
            analysis_version: r.u32(),
            k1: f64::from_bits(r.u64()),
            b: f64::from_bits(r.u64()),
            positions: r.u8() != 0,
            gaps: if r.u8() != 0 { PositionGaps::Preserve } else { PositionGaps::Collapse },
        }
    }

    /// The engine's spec of a field with these settings.
    pub(crate) fn spec(&self) -> FieldSpec {
        let parse = |a: &str| a.parse::<bitbm25::Analyzer>().unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        let mut s = FieldSpec::new(parse(&self.analyzer));
        s.search_analyzer = (!self.search_analyzer.is_empty()).then(|| parse(&self.search_analyzer));
        s.params = Params { k1: self.k1, b: self.b };
        (s.positions, s.gaps) = (self.positions, self.gaps);
        s
    }
}

/// `partition_by`'s index columns (spec §5): covered, single-valued scalar columns ordered as
/// Postgres orders them (a keyword under C or POSIX only), each named once; else
/// partition-by-invalid, naming the column and what it is.
fn resolve_partition_by(want: &str, names: &[String], fields: &[FieldDesc], columns: &[ColumnDesc], json_columns: &[i16]) -> Vec<i16> {
    const TAKES: &str = "partition_by takes covered single-valued scalar columns: integer, float, numeric, boolean, date, timestamp, timestamptz, uuid, or a keyword column under COLLATE \"C\" or \"POSIX\".";
    let bad = |detail: String, hint: String| -> ! {
        Diag::new("partition-by-invalid", PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, format!("invalid value for index option \"partition_by\": \"{want}\"")).detail(detail).hint(hint).raise()
    };
    let mut out = Vec::new();
    for name in want.split(',').map(str::trim) {
        let Some(i) = names.iter().position(|n| n == name) else { bad(format!("The index has no column \"{name}\"."), TAKES.into()) };
        let column = i16::try_from(i + 1).expect("index columns fit i16");
        if out.contains(&column) {
            bad(format!("Column \"{name}\" is named twice."), TAKES.into());
        }
        if fields.iter().any(|f| f.column == column) {
            bad(format!("Column \"{name}\" is a text field."), TAKES.into());
        }
        if json_columns.contains(&column) {
            bad(format!("Column \"{name}\" is jsonb."), TAKES.into());
        }
        let Some(c) = columns.iter().find(|c| c.column == column) else { bad(format!("Column \"{name}\" is not a covered column."), TAKES.into()) };
        if c.multi {
            bad(format!("Column \"{name}\" holds arrays ({}).", type_name(c.pg_type, c.typmod)), TAKES.into());
        }
        match &c.kind {
            ColumnKind::Range(_) => bad(format!("Column \"{name}\" is a range ({}).", type_name(c.pg_type, c.typmod)), TAKES.into()),
            ColumnKind::Keyword if !crate::scan::pred::is_c_collation(c.collation) => {
                // SAFETY: a catalog lookup returning a palloc'd name, or NULL.
                let coll = unsafe {
                    let n = pg_sys::get_collation_name(c.collation);
                    if n.is_null() { "default".to_string() } else { CStr::from_ptr(n).to_string_lossy().into_owned() }
                };
                bad(
                    format!("Column \"{name}\" is a keyword under collation \"{coll}\", whose order isn't bytewise."),
                    format!("Index it with COLLATE \"C\" (or \"POSIX\"), as in ({name} COLLATE \"C\" bitbm25_keyword_ops): key ranges follow Postgres's order, which only those collations give bytewise."),
                )
            }
            _ => {}
        }
        out.push(column);
    }
    out
}

impl BaseDescriptor {
    /// Resolves an index's definition: one field per text column, one column per keyword or
    /// typed column, and the jsonb columns (refusing what bitbm25 can't cover).
    pub(crate) fn from_catalog(index: &PgRelation) -> BaseDescriptor {
        let o = crate::options::from_relation(index);
        let (mut fields, mut columns, mut json_columns) = (Vec::new(), Vec::new(), Vec::new());
        // SAFETY: an open index's catalog row and tuple descriptor.
        let (natts, desc) = unsafe {
            let rel = index.as_ptr();
            ((*(*rel).rd_index).indnatts, pgrx::PgTupleDesc::from_pg_unchecked((*rel).rd_att))
        };
        let mut names = Vec::new();
        for i in 0..natts as usize {
            let a = desc.get(i).expect("a key column");
            let (t, typmod, collation, name) = (a.atttypid, a.atttypmod, a.attcollation, a.name().to_string());
            let column = i as i16 + 1;
            names.push(name.clone());
            match opclass_of(index, i) {
                Opclass::Text => fields.push(FieldDesc::resolve(index, column)),
                Opclass::Json => json_columns.push(column),
                Opclass::Keyword => {
                    let multi = match t {
                        pg_sys::TEXTOID | pg_sys::VARCHAROID => false,
                        pg_sys::TEXTARRAYOID => true,
                        _ if type_name(t, -1) == "citext" => refuse(
                            "keyword-citext",
                            format!("column \"{name}\" is citext, whose equality is case-insensitive"),
                            format!("Index ({name}::text) bitbm25_keyword_ops, or lower({name}) for case-insensitive values."),
                        ),
                        pg_sys::VARCHARARRAYOID => refuse("column-type-unsupported", format!("bitbm25 can't cover column \"{name}\" of type character varying[]"), format!("Index the expression ({name}::text[]) instead.")),
                        _ => refuse("column-type-unsupported", format!("bitbm25_keyword_ops can't cover column \"{name}\" of type {}", type_name(t, typmod)), "bitbm25_keyword_ops covers text, varchar and text[].".to_string()),
                    };
                    columns.push(ColumnDesc { column, kind: ColumnKind::Keyword, pg_type: t, typmod, collation, multi });
                }
                Opclass::Column => {
                    let (kind, multi) = column_kind(t, typmod, &name);
                    columns.push(ColumnDesc { column, kind, pg_type: t, typmod, collation, multi });
                }
            }
        }
        let order_option = o.order_field.as_ref().map(|want| {
            let at = names.iter().position(|n| n == want);
            match at.and_then(|i| fields.iter().find(|f| f.column == i as i16 + 1)) {
                Some(f) => f.column,
                None => refuse("option-invalid", format!("invalid value for index option \"order_field\": \"{want}\""), format!("Name one of the index's text columns: {}.", fields.iter().map(|f| names[f.column as usize - 1].as_str()).collect::<Vec<_>>().join(", "))),
            }
        });
        let partition_by = o.partition_by.as_deref().map_or_else(Vec::new, |want| resolve_partition_by(want, &names, &fields, &columns, &json_columns));
        let indexes_every_row = !columns.is_empty() || !json_columns.is_empty();
        let json = (!json_columns.is_empty()).then(|| FieldDesc::resolve(index, 0));
        BaseDescriptor { fields, columns, json_columns, order_option, tuning: o.tuning, indexes_every_row, json, partition_by }
    }

    /// The catalog's definition as `built` would say it, where the two differ in what no stored value
    /// depends on, to compare them:
    /// - a collation's OID. Postgres builds an index again when a column's collation changes
    ///   (`CheckIndexCompatible`), so another OID names the same collation: `pg_upgrade` creates it under a
    ///   new one and keeps the index's pages;
    /// - a type's modifier. Postgres keeps an index whose column only got wider (a longer varchar, more
    ///   digits, a finer timestamp), and a value is held as it is. The scale that a numeric is held at is
    ///   in the column's kind, which is compared.
    pub(crate) fn as_built(mut self, built: &BaseDescriptor) -> BaseDescriptor {
        for (now, was) in self.columns.iter_mut().zip(&built.columns) {
            (now.collation, now.typmod) = (was.collation, was.typmod);
        }
        self
    }

    /// The base fingerprint: FNV-1a 64 over the encoding (std has no stable hash).
    pub(crate) fn fingerprint(&self) -> u64 {
        let mut out = Vec::new();
        self.encode(&mut out);
        out.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
    }

    fn encode(&self, o: &mut Vec<u8>) {
        let mut w = Out(o);
        w.u32(self.fields.len() as u32);
        for f in &self.fields {
            f.encode(&mut w);
        }
        w.u32(self.columns.len() as u32);
        for c in &self.columns {
            w.i16(c.column);
            kind_out(&mut w, &c.kind);
            w.u32(c.pg_type.to_u32());
            w.u32(c.typmod as u32);
            w.u32(c.collation.to_u32());
            w.u8(c.multi as u8);
        }
        w.u32(self.json_columns.len() as u32);
        for &c in &self.json_columns {
            w.i16(c);
        }
        w.i16(self.order_option.unwrap_or(0));
        w.str(&self.tuning);
        w.u8(self.indexes_every_row as u8);
        w.u8(self.json.is_some() as u8);
        if let Some(f) = &self.json {
            f.encode(&mut w);
        }
        // (only when given: every other index's fingerprint and bytes are as before it existed)
        if !self.partition_by.is_empty() {
            w.u32(self.partition_by.len() as u32);
            for &c in &self.partition_by {
                w.i16(c);
            }
        }
    }

    fn decode(r: &mut In, version: u32) -> BaseDescriptor {
        let fields = (0..r.count(FIELD_BYTES)).map(|_| FieldDesc::decode(r)).collect();
        let columns = (0..r.count(COLUMN_BYTES))
            .map(|_| ColumnDesc {
                column: r.i16(),
                kind: kind_in(r),
                pg_type: pg_sys::Oid::from(r.u32()),
                typmod: r.u32() as i32,
                collation: pg_sys::Oid::from(r.u32()),
                multi: r.u8() != 0,
            })
            .collect();
        let json_columns = (0..r.count(2)).map(|_| r.i16()).collect();
        let order_option = Some(r.i16()).filter(|&c| c != 0);
        let tuning = r.str();
        let indexes_every_row = r.u8() != 0;
        let json = (r.u8() != 0).then(|| FieldDesc::decode(r));
        let partition_by = if version == UNPARTITIONED { Vec::new() } else { (0..r.count(2)).map(|_| r.i16()).collect() };
        BaseDescriptor { fields, columns, json_columns, order_option, tuning, indexes_every_row, json, partition_by }
    }
}

fn kind_out(w: &mut Out, k: &ColumnKind) {
    match k {
        ColumnKind::Int => w.u8(1),
        ColumnKind::Float => w.u8(2),
        ColumnKind::Numeric { scale } => {
            w.u8(3);
            w.i16(*scale)
        }
        ColumnKind::Bool => w.u8(4),
        ColumnKind::Uuid => w.u8(5),
        ColumnKind::Date => w.u8(6),
        ColumnKind::Timestamp => w.u8(7),
        ColumnKind::TimestampTz => w.u8(8),
        ColumnKind::Keyword => w.u8(9),
        ColumnKind::Range(inner) => {
            w.u8(10);
            kind_out(w, inner)
        }
        ColumnKind::NumericAny => w.u8(11),
        _ => unreachable!("a kind the descriptor never makes"),
    }
}

/// Encoded sizes, the least each entry takes: a field (column, two empty analyzer texts, version,
/// k1, b, positions, gaps); a column (column, a one-byte kind, type, typmod, collation, multi); a
/// jsonb path with no keys (column, key count, kind). A cut and a key take at least their length
/// (4), a column number 2.
const FIELD_BYTES: usize = 2 + 4 + 4 + 4 + 8 + 8 + 1 + 1;
const COLUMN_BYTES: usize = 2 + 1 + 4 + 4 + 4 + 1;
const PATH_BYTES: usize = 2 + 4 + 1;

/// A column's kind. A range is over a scalar (`column_kind`), so a range tag after a range tag is
/// refused there, not recursed into once per byte.
fn kind_in(r: &mut In) -> ColumnKind {
    match r.u8() {
        10 => match r.u8() {
            10 => corrupt("a range of ranges".into()),
            k => ColumnKind::Range(Box::new(scalar_kind_in(r, k))),
        },
        k => scalar_kind_in(r, k),
    }
}

/// The scalar kind of tag `k`.
fn scalar_kind_in(r: &mut In, k: u8) -> ColumnKind {
    match k {
        1 => ColumnKind::Int,
        2 => ColumnKind::Float,
        3 => ColumnKind::Numeric { scale: r.i16() },
        4 => ColumnKind::Bool,
        5 => ColumnKind::Uuid,
        6 => ColumnKind::Date,
        7 => ColumnKind::Timestamp,
        8 => ColumnKind::TimestampTz,
        9 => ColumnKind::Keyword,
        11 => ColumnKind::NumericAny,
        k => corrupt(format!("unknown column kind {k}")),
    }
}

fn corrupt(what: String) -> ! {
    Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "bitbm25 schema descriptor is corrupt").detail(what).hint("Run REINDEX INDEX on the index.").raise()
}

impl Descriptor {
    /// A descriptor of these parts; `key_types` are the index's key column types (a declared text
    /// field over a `text[]` column holds many items).
    pub(crate) fn new(base: BaseDescriptor, order_field: Option<u16>, paths: Vec<PathDesc>, ranges: Option<Ranges>, key_types: &[pg_sys::Oid]) -> Descriptor {
        let text_multi = base.fields.iter().map(|f| usize::try_from(f.column - 1).ok().and_then(|c| key_types.get(c)) == Some(&pg_sys::TEXTARRAYOID)).collect();
        let derived = Derived { columns: ColumnTable::new(&base, &paths), text_multi };
        Descriptor { base, order_field, paths, ranges, derived }
    }

    /// The engine columns, per path prefix.
    pub(crate) fn columns(&self) -> &ColumnTable {
        &self.derived.columns
    }

    /// The text fields of a record written under the first `paths` paths; None past the
    /// descriptor's.
    pub(crate) fn field_count_for(&self, paths: usize) -> Option<usize> {
        (paths <= self.paths.len()).then(|| self.base.fields.len() + paths)
    }

    /// Whether text field `f` holds many items per row: a declared field over a `text[]` column;
    /// a jsonb path's field holds one.
    pub(crate) fn text_multi(&self, f: usize) -> bool {
        self.derived.text_multi.get(f).copied().unwrap_or(false)
    }

    /// This descriptor with only `paths` (a parallel build's report of the paths it found).
    pub(crate) fn with_only_paths(&self, paths: Vec<PathDesc>) -> Descriptor {
        let derived = Derived { columns: ColumnTable::new(&self.base, &paths), text_multi: self.derived.text_multi.clone() };
        Descriptor { base: self.base.clone(), order_field: self.order_field, paths, ranges: self.ranges.clone(), derived }
    }

    pub(crate) fn id(&self) -> SchemaId {
        SchemaId { base: self.base.fingerprint(), paths: self.paths.len() as u32 }
    }

    /// `partition_by`'s key columns as engine column numbers (their places among the
    /// descriptor's columns), in the option's order; empty without it.
    pub(crate) fn key_columns(&self) -> Vec<usize> {
        let at = |c: &i16| self.base.columns.iter().position(|d| d.column == *c).expect("partition_by names covered columns");
        self.base.partition_by.iter().map(at).collect()
    }

    /// The key range of a row's engine column values (`Ranges::range_of` over `key_columns`);
    /// 0 without `partition_by`.
    pub(crate) fn range_of_row(&self, key_cols: &[usize], values: &[bitbm25::Value<'static>]) -> u16 {
        match &self.ranges {
            Some(r) if !key_cols.is_empty() => r.range_of(&key_cols.iter().map(|&c| values[c].clone()).collect::<Vec<_>>()),
            _ => 0,
        }
    }

    /// The version this descriptor is written in: 5 with `partition_by`, else 4.
    pub(crate) fn version(&self) -> u32 {
        if self.base.partition_by.is_empty() && self.ranges.is_none() { UNPARTITIONED } else { VERSION }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        let version = self.version();
        Out(&mut o).u32(version);
        if version != UNPARTITIONED && self.base.partition_by.is_empty() {
            // ranges without columns: nothing reads them; a bug if ever written
            Diag::new("internal", PgSqlErrorCode::ERRCODE_INTERNAL_ERROR, "a bitbm25 descriptor with key ranges and no partition_by columns".to_string()).hint("This is a bug in pg_bitbm25; please report it.").raise();
        }
        self.base.encode(&mut o);
        let mut w = Out(&mut o);
        w.i16(self.order_field.map_or(-1, |f| f as i16));
        w.u32(self.paths.len() as u32);
        for p in &self.paths {
            w.i16(p.column);
            w.u32(p.path.len() as u32);
            for k in &p.path {
                w.str(k);
            }
            w.u8(p.kind as u8);
        }
        if version != UNPARTITIONED {
            w.u8(self.ranges.is_some() as u8);
            if let Some(r) = &self.ranges {
                r.encode(&mut w);
            }
        }
        o
    }

    pub(crate) fn decode(bytes: &[u8], key_types: &[pg_sys::Oid]) -> Descriptor {
        let mut r = In(bytes);
        let version = r.u32();
        if version != VERSION && version != UNPARTITIONED {
            crate::view::reindex_needed();
        }
        let base = BaseDescriptor::decode(&mut r, version);
        let order_field = u16::try_from(r.i16()).ok();
        let paths = (0..r.count(PATH_BYTES))
            .map(|_| {
                let column = r.i16();
                let path = (0..r.count(4)).map(|_| r.str()).collect();
                let kind = match r.u8() {
                    0 => JsonKind::Number,
                    1 => JsonKind::Bool,
                    _ => JsonKind::Other,
                };
                PathDesc { column, path, kind }
            })
            .collect();
        let ranges = (version != UNPARTITIONED && r.u8() != 0).then(|| Ranges::decode(&mut r));
        if !r.0.is_empty() {
            corrupt(format!("{} bytes past its end", r.0.len()));
        }
        Descriptor::new(base, order_field, paths, ranges, key_types)
    }

    /// Appends the paths not present yet, in the order given, until it holds
    /// `row::MAX_JSON_PATHS`; the rest are dropped.
    pub(crate) fn with_paths(&self, new: &[PathDesc]) -> Descriptor {
        let mut paths = self.paths.clone();
        for p in new {
            if paths.len() < crate::row::MAX_JSON_PATHS && !paths.iter().any(|q| q.column == p.column && q.path == p.path) {
                paths.push(p.clone());
            }
        }
        self.with_only_paths(paths)
    }

    /// The sub-columns a path adds, in order: its keyword column, then its typed ones.
    fn path_columns(p: &PathDesc) -> Vec<ColumnKind> {
        let mut v = vec![ColumnKind::Keyword];
        match p.kind {
            JsonKind::Number => v.extend([ColumnKind::Int, ColumnKind::Float]),
            JsonKind::Bool => v.push(ColumnKind::Bool),
            JsonKind::Other => {}
        }
        v
    }

    /// The engine field number of each text field: declared fields first, then one per path.
    pub(crate) fn field_count(&self) -> usize {
        self.base.fields.len() + self.paths.len()
    }

    /// The engine's columns: declared ones first, then each path's sub-columns.
    pub(crate) fn column_count(&self) -> usize {
        self.base.columns.len() + self.paths.iter().map(|p| Self::path_columns(p).len()).sum::<usize>()
    }

    /// The kind of engine column `col`.
    pub(crate) fn column_kind(&self, col: u16) -> ColumnKind {
        let col = col as usize;
        if col < self.base.columns.len() {
            return self.base.columns[col].kind.clone();
        }
        let mut at = self.base.columns.len();
        for p in &self.paths {
            for k in Self::path_columns(p) {
                if at == col {
                    return k;
                }
                at += 1;
            }
        }
        ColumnKind::Keyword
    }

    /// The engine column number of a path's sub-column of `kind`, if it has one.
    pub(crate) fn path_column(&self, path: usize, kind: &ColumnKind) -> Option<u16> {
        let mut at = self.base.columns.len();
        for (i, p) in self.paths.iter().enumerate() {
            let cols = Self::path_columns(p);
            if i == path {
                return cols.iter().position(|k| k == kind).map(|j| (at + j) as u16);
            }
            at += cols.len();
        }
        None
    }

    /// The engine field number of a path's text sub-field.
    pub(crate) fn path_field(&self, path: usize) -> u16 {
        (self.base.fields.len() + path) as u16
    }

    /// The engine's schema: every field and column, the order field, and the identity.
    pub(crate) fn engine_schema(&self) -> bitbm25::Schema {
        #[cfg(any(test, feature = "pg_test"))]
        crate::testing::count_engine_schema();
        let mut fields = Vec::with_capacity(self.field_count());
        fields.extend(self.base.fields.iter().map(FieldDesc::spec));
        if let Some(j) = self.base.json.as_ref().filter(|_| !self.paths.is_empty()) {
            // parsed once: the paths share its word lists
            let spec = j.spec();
            fields.extend(self.paths.iter().map(|_| spec.clone()));
        }
        let mut s = bitbm25::Schema::new(self.id(), fields, self.engine_columns());
        s.order_field = self.order_field;
        s
    }

    /// The bytes `engine_schema` takes, but for what its few parsed analyzers hold: one for each
    /// declared field and one for the jsonb paths, which any use of the index in a backend parses
    /// (`engine_schema_of` keeps them).
    pub(crate) fn engine_schema_bytes(&self) -> u64 {
        use std::mem::size_of;
        let column = size_of::<ColumnSpec>() + size_of::<ColumnKind>(); // (a range's kind is boxed)
        (self.field_count() * size_of::<FieldSpec>() + self.column_count() * column) as u64
    }

    /// The engine schema's columns (`engine_schema().columns`, no analyzer parsed): the covered
    /// columns, then each discovered jsonb path's.
    pub(crate) fn engine_columns(&self) -> Vec<ColumnSpec> {
        let mut columns = Vec::with_capacity(self.column_count());
        columns.extend(self.base.columns.iter().map(|c| ColumnSpec::new(c.kind.clone(), c.multi)));
        columns.extend(self.paths.iter().flat_map(|p| Self::path_columns(p).into_iter().map(|k| ColumnSpec::new(k, false))));
        columns
    }

    /// A builder for a segment of this descriptor (a jsonb-only index's before any path is
    /// discovered has no field and no column: its rows are ids only, NULL on every path found later).
    pub(crate) fn builder(&self) -> bitbm25::Builder {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        crate::mutations::apply_test_limits();
        let b = bitbm25::Builder::new(self.build_options()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        b.interrupt(crate::diag::engine_interrupt)
    }

    /// `builder`, for CREATE INDEX and REINDEX: the order of its rows doesn't depend on the scan's.
    pub(crate) fn build_builder(&self) -> bitbm25::Builder {
        self.builder().as_one_build()
    }

    /// The options every segment of the index is built with.
    pub(crate) fn build_options(&self) -> bitbm25::BuildOptions {
        let mut b = bitbm25::BuildOptions::default();
        b.tuning = self.base.tuning.clone();
        b.schema = Some(self.engine_schema());
        b
    }
}

// ---- bytes ----

struct Out<'a>(&'a mut Vec<u8>);
impl Out<'_> {
    fn u8(&mut self, v: u8) {
        self.0.push(v)
    }
    fn i16(&mut self, v: i16) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes())
    }
}

struct In<'a>(&'a [u8]);
impl In<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let Some((h, rest)) = self.0.split_at_checked(N) else { corrupt("cut short".into()) };
        self.0 = rest;
        h.try_into().unwrap()
    }
    fn u8(&mut self) -> u8 {
        self.take::<1>()[0]
    }
    fn i16(&mut self) -> i16 {
        i16::from_le_bytes(self.take())
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take())
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    /// A count of entries that each take at least `entry` bytes, refused past what the bytes left
    /// hold before anything is sized by it (a Vec collected from `0..n` reserves n entries).
    fn count(&mut self, entry: usize) -> u32 {
        let n = self.u32();
        if n as usize > self.0.len() / entry {
            corrupt(format!("a count of {n} entries of at least {entry} bytes each in {} bytes", self.0.len()));
        }
        n
    }
    fn str(&mut self) -> String {
        let n = self.u32() as usize;
        let Some((s, rest)) = self.0.split_at_checked(n) else { corrupt("cut short".into()) };
        self.0 = rest;
        String::from_utf8(s.to_vec()).unwrap_or_else(|_| corrupt("a name is not UTF-8".into()))
    }
}

type DescriptorKey = (u32, u32, u32, u64, u64);

thread_local! {
    static DESCRIPTORS: std::cell::RefCell<std::collections::HashMap<DescriptorKey, Arc<Descriptor>>> = std::cell::RefCell::new(std::collections::HashMap::new());
    static SCHEMAS: std::cell::RefCell<Vec<(std::sync::Weak<Descriptor>, Arc<bitbm25::Schema>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn descriptor_key(rel: &PgRelation, meta: &crate::page::meta::Meta) -> DescriptorKey {
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, meta.schema.chain_id)
}

/// The descriptor `read_descriptor` would return, if this backend has it cached: nothing read or
/// decoded (the inserter's merge loads nothing it hasn't admitted: finding 1).
pub(crate) fn cached_descriptor(rel: &PgRelation, meta: &crate::page::meta::Meta) -> Option<Arc<Descriptor>> {
    let key = descriptor_key(rel, meta);
    DESCRIPTORS.with(|c| c.borrow().get(&key).cloned())
}

/// Lets go of the descriptors of the indexes that were stored at `gone`, and of the engine schemas
/// and row analyzers of every descriptor no longer in use.
pub(crate) fn forget_indexes(gone: &std::collections::HashSet<(u32, u32, u32)>) {
    DESCRIPTORS.with(|c| c.borrow_mut().retain(|k, _| !gone.contains(&(k.0, k.1, k.2))));
    SCHEMAS.with(|c| c.borrow_mut().retain(|(w, _)| w.strong_count() > 0));
    ROW_ANALYZERS.with(|c| c.borrow_mut().analyzers.retain(|(w, _)| w.strong_count() > 0));
}

/// Tests: the engine schemas and row analyzers this backend keeps of descriptors no longer in use.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn unused_schemas() -> usize {
    SCHEMAS.with(|c| c.borrow().iter().filter(|(w, _)| w.strong_count() == 0).count())
        + ROW_ANALYZERS.with(|c| c.borrow().analyzers.iter().filter(|(w, _)| w.strong_count() == 0).count())
}

/// Tests: the storage this backend holds descriptors under.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn storage_held() -> Vec<(u32, u32, u32)> {
    DESCRIPTORS.with(|c| c.borrow().keys().map(|k| (k.0, k.1, k.2)).collect())
}

/// The engine schema `engine_schema_of` would return, if it was built: no analyzer parsed.
pub(crate) fn cached_engine_schema(d: &Arc<Descriptor>) -> Option<Arc<bitbm25::Schema>> {
    let me = Arc::downgrade(d);
    SCHEMAS.with(|c| c.borrow().iter().find(|(w, _)| w.ptr_eq(&me)).map(|(_, s)| s.clone()))
}

/// Test builds: drops this backend's cached descriptors (with `descriptors`) and engine schemas,
/// as a backend that never read the index's current descriptor has none (finding 1's tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn forget_cached(descriptors: bool) {
    if descriptors {
        DESCRIPTORS.with(|c| c.borrow_mut().clear());
    }
    SCHEMAS.with(|c| c.borrow_mut().clear());
}

/// The descriptor of `rel` as `meta` points at it, cached per backend by (relfilelocator,
/// incarnation, chain id). Where replay has reused the schema chain's pages since `meta` was read, the
/// descriptor the metapage points at now (`reread::from`): it names every jsonb path that one did.
pub(crate) fn read_descriptor(rel: &PgRelation, meta: &crate::page::meta::Meta) -> Arc<Descriptor> {
    let key = descriptor_key(rel, meta);
    if let Some(d) = DESCRIPTORS.with(|c| c.borrow().get(&key).cloned()) {
        return d;
    }
    crate::page::reread::from(rel, meta, |meta| try_read_descriptor(rel, meta))
}

/// The descriptor of `rel` as `meta` points at it, or what a page of the schema chain was instead.
pub(crate) fn try_read_descriptor(rel: &PgRelation, meta: &crate::page::meta::Meta) -> Result<Arc<Descriptor>, crate::page::chain::Mismatch> {
    let key = descriptor_key(rel, meta);
    if let Some(d) = DESCRIPTORS.with(|c| c.borrow().get(&key).cloned()) {
        return Ok(d);
    }
    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_descriptor_read();
    let bytes = crate::page::chain::read_chain(rel, &meta.schema, crate::page::stamp::Kind::Schema, meta.blocks)?;
    let d = Arc::new(Descriptor::decode(bytes.as_ref(), &crate::row::key_types(rel)));
    if d.base.fields.iter().chain(&d.base.json).any(|f| f.analysis_version != bitbm25::ANALYSIS_VERSION) {
        crate::view::reindex_needed();
    }
    crate::view::forget_gone(rel);
    DESCRIPTORS.with(|c| {
        let mut c = c.borrow_mut();
        c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2));
        c.insert(key, d.clone());
    });
    Ok(d)
}

/// The engine schema of a cached descriptor, built once per descriptor (analyzers parsed once),
/// not at every scan.
pub(crate) fn engine_schema_of(d: &Arc<Descriptor>) -> Arc<bitbm25::Schema> {
    SCHEMAS.with(|c| {
        let mut c = c.borrow_mut();
        let me = Arc::downgrade(d);
        if let Some((_, s)) = c.iter().find(|(w, _)| w.ptr_eq(&me)) {
            return s.clone();
        }
        c.retain(|(w, _)| w.strong_count() > 0);
        let s = Arc::new(d.engine_schema());
        c.push((me, s.clone()));
        s
    })
}

/// What one row's analysis keeps per backend (write-path M4, R1): a `RowAnalyzer` per live
/// descriptor, beside its engine schema (`engine_schema_of`), and one `RowScratch`, shrunk back to
/// 1 MiB after a row that grew it past that.
struct RowAnalyzers {
    analyzers: Vec<(std::sync::Weak<Descriptor>, Arc<bitbm25::RowAnalyzer>)>,
    scratch: bitbm25::RowScratch,
}

thread_local! {
    static ROW_ANALYZERS: std::cell::RefCell<RowAnalyzers> = std::cell::RefCell::new(RowAnalyzers { analyzers: Vec::new(), scratch: bitbm25::RowScratch::new() });
}

/// The most a backend's `RowScratch` keeps between rows.
const SCRATCH_KEPT: usize = 1 << 20;

/// Runs `f` with `desc`'s row analyzer and the backend's scratch. Analyzers of descriptors no
/// longer in use are dropped first.
pub(crate) fn with_row_analyzer<T>(desc: &Arc<Descriptor>, f: impl FnOnce(&bitbm25::RowAnalyzer, &mut bitbm25::RowScratch) -> T) -> T {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::apply_test_limits();
    let me = Arc::downgrade(desc);
    let (analyzer, mut scratch) = ROW_ANALYZERS.with(|c| {
        let mut c = c.borrow_mut();
        c.analyzers.retain(|(w, _)| w.strong_count() > 0);
        let a = match c.analyzers.iter().find(|(w, _)| w.ptr_eq(&me)) {
            Some((_, a)) => a.clone(),
            None => {
                let a = Arc::new(bitbm25::RowAnalyzer::new(engine_schema_of(desc)));
                c.analyzers.push((me, a.clone()));
                a
            }
        };
        // the scratch is taken out while `f` runs (an error raised in it leaves a fresh one)
        (a, std::mem::take(&mut c.scratch))
    });
    let out = f(&analyzer, &mut scratch);
    scratch.shrink_to(SCRATCH_KEPT);
    ROW_ANALYZERS.with(|c| c.borrow_mut().scratch = scratch);
    out
}

/// The fields of each row analyzer this backend keeps, and the bytes they and the scratch hold
/// (`test_row_analyzer_bytes`): the scratch's buffers, and per analyzer its own size and its `Arc`'s
/// two counts (the schema is `engine_schema_of`'s, shared).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) fn row_analyzer_bytes() -> (Vec<usize>, usize) {
    ROW_ANALYZERS.with(|c| {
        let mut c = c.borrow_mut();
        c.analyzers.retain(|(w, _)| w.strong_count() > 0);
        let fields = c.analyzers.iter().filter_map(|(w, _)| w.upgrade()).map(|d| d.field_count()).collect::<Vec<_>>();
        let each = std::mem::size_of::<bitbm25::RowAnalyzer>() + 2 * std::mem::size_of::<usize>();
        (fields, c.scratch.retained_bytes() + c.analyzers.len() * each)
    })
}

/// The fields of each live row analyzer (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn live_row_analyzers() -> Vec<usize> {
    row_analyzer_bytes().0
}

/// A new descriptor for `index` as its catalog defines it, before any path is discovered; the
/// order field is the `order_field` option, else the first text field (the build may choose
/// another before it writes its first segment: ruling R2).
pub(crate) fn fresh(index: &PgRelation) -> Descriptor {
    let base = BaseDescriptor::from_catalog(index);
    let order_field = match base.order_option {
        Some(col) => base.fields.iter().position(|f| f.column == col).map(|i| i as u16),
        None => (!base.fields.is_empty()).then_some(0),
    };
    Descriptor::new(base, order_field, Vec::new(), None, &crate::row::key_types(index))
}

/// Publishes `d` as the index's descriptor: a new chain, swapped in with the manifest (spec "The
/// built schema": an extension is WAL-logged and published under the structure lock before any
/// segment or pending entry that references it). The caller holds the structure lock.
pub(crate) fn publish(index: &PgRelation, _guard: &crate::page::manifest::StructureGuard, d: &Descriptor) {
    PUBLISHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (chain, _crc, claim) = crate::page::chain::write_exact(index, crate::page::stamp::Kind::Schema, &d.encode(), || ());
    crate::inject::injection_point(c"bitbm25-schema-after-write");
    crate::page::manifest::swap(index, crate::page::manifest::Delta::ReplaceSchema { chain, claim });
    crate::inject::injection_point(c"bitbm25-schema-after-swap");
}

/// FNV-1a 64, as the fingerprint uses, streamed.
pub(crate) struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    pub(crate) fn finish(&self) -> u64 {
        self.0
    }
}

/// Descriptors published (for tests).
pub(crate) static PUBLISHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Publishes `new` jsonb paths (spec "Descriptor ancestry": before any entry or segment that
/// references them) and returns the descriptor now published, whose numbering may hold another
/// session's paths first: rows are converted again under it. The inserter polls for the structure
/// lock, so that it never queues behind a VACUUM (`structure_lock_polling`).
pub(crate) fn extend(index: &PgRelation, new: &[PathDesc]) -> Arc<Descriptor> {
    {
        use crate::page::manifest::{structure_lock_polling, Waiter};
        let guard = structure_lock_polling(index, Waiter::Extend, None).expect("a wait not abandoned takes the lock");
        let current = read_descriptor(index, &crate::page::meta::read_meta(index));
        let next = current.with_paths(new);
        if next.paths.len() != current.paths.len() {
            publish(index, &guard, &next);
        }
    }
    read_descriptor(index, &crate::page::meta::read_meta(index))
}

/// What differs between the descriptor an index was built with and its catalog definition now,
/// for the REINDEX error's DETAIL.
pub(crate) fn difference(built: &BaseDescriptor, now: &BaseDescriptor) -> String {
    for (a, b) in built.fields.iter().zip(&now.fields).chain(built.json.iter().zip(&now.json)) {
        let col = a.column; // (0: the jsonb sub-fields, which take the index's options)
        if a.analyzer != b.analyzer || a.search_analyzer != b.search_analyzer {
            return format!("Index column {col} was built with analysis \"{}\" and its options now say \"{}\".", a.analyzer, b.analyzer);
        }
        if a.k1 != b.k1 || a.b != b.b {
            return format!("Index column {col} was built with k1 = {}, b = {}; its options now say k1 = {}, b = {}.", a.k1, a.b, b.k1, b.b);
        }
        if a.positions != b.positions || a.gaps != b.gaps {
            return format!("Index column {col} was built with positions = {}, position_gaps = {:?}; its options now differ.", a.positions, a.gaps);
        }
    }
    if let Some((a, b)) = built.columns.iter().zip(&now.columns).find(|(a, b)| (&a.kind, a.pg_type) != (&b.kind, b.pg_type)) {
        return format!("Index column {} was built from {}; the table's column is {} now.", a.column, type_name(a.pg_type, a.typmod), type_name(b.pg_type, b.typmod));
    }
    if built.tuning != now.tuning {
        return format!("The index was built with engine_tuning = '{}'; its options now say '{}'.", built.tuning, now.tuning);
    }
    if built.order_option != now.order_option {
        return "The order_field option changed since the build.".to_string();
    }
    if built.partition_by != now.partition_by {
        return "The partition_by option changed since the build.".to_string();
    }
    "The index's definition or options changed since it was built.".to_string()
}

#[cfg(test)]
mod count_tests {
    use super::*;

    /// A descriptor's counts, each set to u32::MAX with nothing after it (task 2 review, Important
    /// 3): index-corrupted, refused before anything is sized by the count.
    #[test]
    fn corrupt_counts_are_refused_before_allocating() {
        let (u32s, max) = (|w: &[u32]| w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>(), u32::MAX);
        // version, fields, columns, json columns, order option (i16), tuning (empty), every row,
        // json; then partition_by, order field (i16), paths, ranges
        let head = [u32s(&[VERSION, 0, 0, 0]), vec![0, 0], u32s(&[0]), vec![0, 0]].concat();
        let base = [head.clone(), u32s(&[0]), vec![0xff, 0xff]].concat();
        let cases = [
            ("fields", u32s(&[VERSION, max])),
            ("columns", u32s(&[VERSION, 0, max])),
            ("json columns", u32s(&[VERSION, 0, 0, max])),
            ("partition_by", [head.clone(), u32s(&[max])].concat()),
            ("paths", [base.clone(), u32s(&[max])].concat()),
            ("a path's keys", [base.clone(), u32s(&[1]), vec![1, 0], u32s(&[max]), vec![0]].concat()),
            ("cuts", [base.clone(), u32s(&[0]), vec![1, 2, 0], u32s(&[max])].concat()),
        ];
        let mut bad = Vec::new();
        for (what, b) in cases {
            let (r, biggest) = crate::alloc_probe::raised(|| Descriptor::decode(&b, &[]));
            match r {
                Err((_, PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED)) if biggest < 1 << 20 => {}
                r => bad.push(format!("{what}: {:?} after asking for {biggest} bytes at once", r.map(|_| ()))),
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }

    /// A column kind of ranges nested a million deep: index-corrupted at the second, rather than
    /// one recursion per byte until the stack runs out (a range's element is a scalar).
    #[test]
    fn nested_range_kinds_are_refused() {
        let b = [[VERSION, 0, 1].iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>(), vec![1, 0], vec![10; 1 << 20]].concat();
        let (r, _) = crate::alloc_probe::raised(|| Descriptor::decode(&b, &[]));
        assert!(matches!(r, Err((_, PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED))), "{:?}", r.map(|_| ()));
    }
}
