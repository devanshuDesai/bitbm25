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
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Descriptor {
    pub(crate) base: BaseDescriptor,
    /// The field whose lengths order rows (a build decision, outside the fingerprint); None for
    /// an index with no text field.
    pub(crate) order_field: Option<u16>,
    pub(crate) paths: Vec<PathDesc>,
}

/// 2: the jsonb sub-fields' settings (`json`) replaced `json_analyzer`. 3: keyword arrays keep
/// their NULL elements; numrange columns (kind tag 11). 4: a jsonb-only index holds its rows from
/// before its first path (segments with no field and no column).
pub(crate) const VERSION: u32 = 4;

// ---- catalog resolution ----

fn type_name(t: pg_sys::Oid, typmod: i32) -> String {
    // SAFETY: a catalog lookup that returns a palloc'd name.
    unsafe { CStr::from_ptr(pg_sys::format_type_with_typemod(t, typmod)).to_string_lossy().into_owned() }
}

fn refuse(id: &'static str, msg: String, hint: String) -> ! {
    Diag::new(id, PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE, msg).hint(hint).raise()
}

/// The scalar kind of `t` (with `typmod`), for a typed column; None for anything else.
fn scalar_kind(t: pg_sys::Oid, typmod: i32, column: &str) -> Option<ColumnKind> {
    use pg_sys::*;
    Some(match t {
        INT2OID | INT4OID | INT8OID => ColumnKind::Int,
        FLOAT4OID | FLOAT8OID => ColumnKind::Float,
        NUMERICOID => {
            if typmod < 0 {
                refuse("numeric-needs-typmod", format!("column \"{column}\" is unconstrained numeric"), format!("Declare it numeric(p,s), or index an expression such as ({column}::numeric(20,4))."));
            }
            let precision = ((typmod - VARHDRSZ as i32) >> 16) & 0xffff;
            // numeric's typmod keeps the scale in its low 11 bits, sign-extended (Postgres 15+)
            let raw = (typmod - VARHDRSZ as i32) & 0x7ff;
            let scale = ((raw ^ 1024) - 1024) as i16;
            if precision > 38 {
                refuse("numeric-too-wide", format!("column \"{column}\" is numeric({precision},{scale}), wider than 38 digits"), format!("Use numeric(38,{scale}) or narrower."));
            }
            ColumnKind::Numeric { scale }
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
    if let Some(k) = scalar_kind(t, typmod, column) {
        return (k, false);
    }
    let range = match t {
        INT4RANGEOID | INT8RANGEOID => Some(ColumnKind::Int),
        DATERANGEOID => Some(ColumnKind::Date),
        TSRANGEOID => Some(ColumnKind::Timestamp),
        TSTZRANGEOID => Some(ColumnKind::TimestampTz),
        // each bound at its own display scale, up to 38 digits (`row::numeric_any`)
        NUMRANGEOID => Some(ColumnKind::NumericAny),
        _ => None,
    };
    if let Some(k) = range {
        return (ColumnKind::Range(Box::new(k)), false);
    }
    // SAFETY: a catalog lookup; InvalidOid for a type that isn't an array.
    let elem = unsafe { get_element_type(t) };
    if elem != InvalidOid && elem != TEXTOID && elem != VARCHAROID {
        if let Some(k) = scalar_kind(elem, typmod, column) {
            return (k, true);
        }
    }
    let hint = match t {
        TEXTOID | TEXTARRAYOID => format!("Text is a searchable field by default; for exact values write ({column} bitbm25_keyword_ops)."),
        VARCHARARRAYOID => format!("Index the expression ({column}::text[]) instead."),
        _ => "The supported kinds are integers, floats, numeric(p,s), bool, uuid, date, timestamp, timestamptz, their ranges and arrays, text, and jsonb.".to_string(),
    };
    refuse("column-type-unsupported", format!("bitbm25 can't cover column \"{column}\" of type {}", type_name(t, typmod)), hint)
}

/// What an index column's opclass makes it.
enum Opclass {
    Text,
    Json,
    Keyword,
    Column,
}

/// The opclass kind of index column `i`, from its opclass input type (and, for the two
/// `anyelement` opclasses, its family: `bitbm25_column_ops` is the default one).
fn opclass_of(index: &PgRelation, i: usize) -> Opclass {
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
        let indexes_every_row = !columns.is_empty() || !json_columns.is_empty();
        let json = (!json_columns.is_empty()).then(|| FieldDesc::resolve(index, 0));
        BaseDescriptor { fields, columns, json_columns, order_option, tuning: o.tuning, indexes_every_row, json }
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
    }

    fn decode(r: &mut In) -> BaseDescriptor {
        let fields = (0..r.u32()).map(|_| FieldDesc::decode(r)).collect();
        let columns = (0..r.u32())
            .map(|_| ColumnDesc {
                column: r.i16(),
                kind: kind_in(r),
                pg_type: pg_sys::Oid::from(r.u32()),
                typmod: r.u32() as i32,
                collation: pg_sys::Oid::from(r.u32()),
                multi: r.u8() != 0,
            })
            .collect();
        let json_columns = (0..r.u32()).map(|_| r.i16()).collect();
        let order_option = Some(r.i16()).filter(|&c| c != 0);
        let tuning = r.str();
        let indexes_every_row = r.u8() != 0;
        let json = (r.u8() != 0).then(|| FieldDesc::decode(r));
        BaseDescriptor { fields, columns, json_columns, order_option, tuning, indexes_every_row, json }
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

fn kind_in(r: &mut In) -> ColumnKind {
    match r.u8() {
        1 => ColumnKind::Int,
        2 => ColumnKind::Float,
        3 => ColumnKind::Numeric { scale: r.i16() },
        4 => ColumnKind::Bool,
        5 => ColumnKind::Uuid,
        6 => ColumnKind::Date,
        7 => ColumnKind::Timestamp,
        8 => ColumnKind::TimestampTz,
        9 => ColumnKind::Keyword,
        10 => ColumnKind::Range(Box::new(kind_in(r))),
        11 => ColumnKind::NumericAny,
        k => corrupt(format!("unknown column kind {k}")),
    }
}

fn corrupt(what: String) -> ! {
    Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_INDEX_CORRUPTED, "bitbm25 schema descriptor is corrupt").detail(what).hint("Run REINDEX INDEX on the index.").raise()
}

impl Descriptor {
    pub(crate) fn id(&self) -> SchemaId {
        SchemaId { base: self.base.fingerprint(), paths: self.paths.len() as u32 }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        Out(&mut o).u32(VERSION);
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
        o
    }

    pub(crate) fn decode(bytes: &[u8]) -> Descriptor {
        let mut r = In(bytes);
        let version = r.u32();
        if version != VERSION {
            crate::view::reindex_needed();
        }
        let base = BaseDescriptor::decode(&mut r);
        let order_field = u16::try_from(r.i16()).ok();
        let paths = (0..r.u32())
            .map(|_| {
                let column = r.i16();
                let path = (0..r.u32()).map(|_| r.str()).collect();
                let kind = match r.u8() {
                    0 => JsonKind::Number,
                    1 => JsonKind::Bool,
                    _ => JsonKind::Other,
                };
                PathDesc { column, path, kind }
            })
            .collect();
        if !r.0.is_empty() {
            corrupt(format!("{} bytes past its end", r.0.len()));
        }
        Descriptor { base, order_field, paths }
    }

    /// Appends the paths not present yet, in the order given, until it holds
    /// `row::MAX_JSON_PATHS`; the rest are dropped.
    pub(crate) fn with_paths(&self, new: &[PathDesc]) -> Descriptor {
        let mut d = self.clone();
        for p in new {
            if d.paths.len() < crate::row::MAX_JSON_PATHS && !d.paths.iter().any(|q| q.column == p.column && q.path == p.path) {
                d.paths.push(p.clone());
            }
        }
        d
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
        let mut fields: Vec<FieldSpec> = self.base.fields.iter().map(FieldDesc::spec).collect();
        if let Some(j) = &self.base.json {
            fields.extend(self.paths.iter().map(|_| j.spec()));
        }
        let mut columns: Vec<ColumnSpec> = self.base.columns.iter().map(|c| ColumnSpec::new(c.kind.clone(), c.multi)).collect();
        columns.extend(self.paths.iter().flat_map(|p| Self::path_columns(p).into_iter().map(|k| ColumnSpec::new(k, false))));
        let mut s = bitbm25::Schema::new(self.id(), fields, columns);
        s.order_field = self.order_field;
        s
    }

    /// A builder for a segment of this descriptor (a jsonb-only index's before any path is
    /// discovered has no field and no column: its rows are ids only, NULL on every path found later).
    pub(crate) fn builder(&self) -> bitbm25::Builder {
        let b = bitbm25::Builder::new(self.build_options()).unwrap_or_else(|e| crate::diag::raise_engine(e, crate::diag::EngineAt::Other));
        b.interrupt(crate::diag::engine_interrupt)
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
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    fn str(&mut self) -> String {
        let n = self.u32() as usize;
        let Some((s, rest)) = self.0.split_at_checked(n) else { corrupt("cut short".into()) };
        self.0 = rest;
        String::from_utf8(s.to_vec()).unwrap_or_else(|_| corrupt("a name is not UTF-8".into()))
    }
}

/// The descriptor of `rel` as `meta` points at it, cached per backend by (relfilelocator,
/// incarnation, chain id).
pub(crate) fn read_descriptor(rel: &PgRelation, meta: &crate::page::meta::Meta) -> Arc<Descriptor> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static CACHE: RefCell<HashMap<(u32, u32, u32, u64, u64), Arc<Descriptor>>> = RefCell::new(HashMap::new());
    }
    // SAFETY: an open relation's locator.
    let l = unsafe { (*rel.as_ptr()).rd_locator };
    let key = (l.spcOid.to_u32(), l.dbOid.to_u32(), l.relNumber.to_u32(), meta.incarnation, meta.schema.chain_id);
    if let Some(d) = CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return d;
    }
    #[cfg(any(test, feature = "pg_test"))]
    crate::testing::count_descriptor_read();
    let bytes = crate::page::chain::read_chain(rel, &meta.schema, crate::page::stamp::Kind::Schema).unwrap_or_else(|e| crate::page::chain::stamp_mismatch_error(e));
    let d = Arc::new(Descriptor::decode(bytes.as_ref()));
    if d.base.fields.iter().chain(&d.base.json).any(|f| f.analysis_version != bitbm25::ANALYSIS_VERSION) {
        crate::view::reindex_needed();
    }
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.retain(|k, _| (k.0, k.1, k.2) != (key.0, key.1, key.2));
        c.insert(key, d.clone());
    });
    d
}

/// The engine schema of a cached descriptor, built once per descriptor (analyzers parsed once),
/// not at every scan.
pub(crate) fn engine_schema_of(d: &Arc<Descriptor>) -> Arc<bitbm25::Schema> {
    use std::cell::RefCell;
    use std::sync::Weak;
    thread_local! {
        static SCHEMAS: RefCell<Vec<(Weak<Descriptor>, Arc<bitbm25::Schema>)>> = const { RefCell::new(Vec::new()) };
    }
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

/// A new descriptor for `index` as its catalog defines it, before any path is discovered; the
/// order field is the `order_field` option, else the first text field (the build may choose
/// another before it writes its first segment: ruling R2).
pub(crate) fn fresh(index: &PgRelation) -> Descriptor {
    let base = BaseDescriptor::from_catalog(index);
    let order_field = match base.order_option {
        Some(col) => base.fields.iter().position(|f| f.column == col).map(|i| i as u16),
        None => (!base.fields.is_empty()).then_some(0),
    };
    Descriptor { base, order_field, paths: Vec::new() }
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
/// session's paths first: rows are converted again under it.
pub(crate) fn extend(index: &PgRelation, new: &[PathDesc]) -> Arc<Descriptor> {
    {
        let guard = crate::page::manifest::structure_lock(index, true).expect("waited for");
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
    if built.tuning != now.tuning {
        return format!("The index was built with engine_tuning = '{}'; its options now say '{}'.", built.tuning, now.tuning);
    }
    if built.order_option != now.order_option {
        return "The order_field option changed since the build.".to_string();
    }
    "The index's definition or options changed since it was built.".to_string()
}
