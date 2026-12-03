//! GIN and GiST indexes under SERIALIZABLE (RP-254): which of a table's
//! GIN and GiST indexes the page models (`gin_index.rs`, `gist_index.rs`)
//! cover, each one's model kept from its CREATE INDEX on, the inserts that
//! change it, the planner's choice of a scan through one, and the SIREAD
//! locks that scan takes.
//!
//! A GIN or GiST qual is never lowered to the storage's filter: it is in
//! the statement's residual, evaluated per row. A SELECT says what its
//! residual and LIMIT are while it reads ([`hint_select`]), and the SSI
//! scan of its table prices the GIN and GiST paths those quals open
//! beside the others (`gincostestimate`, `gistcostestimate`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use bson::{Bson, Document};
use pg_query::protobuf::node::Node as N;
use pgwire::error::PgWireResult;

use crate::gin_index::{self, Gin, Key as GinKey, KeyOps};
use crate::gist_index::{self, BoxF, Gist, Opclass, Query};

/// What a SELECT reading a table says of its scan: the residual its WHERE
/// left to evaluate per row, and how many rows a LIMIT stops it at.
#[derive(Clone)]
pub(crate) struct ScanHint {
    table: String,
    residual: Option<secantus_pgplan::ColumnExpr>,
    limit: Option<usize>,
}

thread_local! {
    static HINTS: RefCell<Vec<ScanHint>> = const { RefCell::new(Vec::new()) };
}

/// Pops its hint when the SELECT is done.
pub(crate) struct HintGuard;

impl Drop for HintGuard {
    fn drop(&mut self) {
        HINTS.with(|h| {
            h.borrow_mut().pop();
        });
    }
}

/// A SELECT over a stored table is about to read it: its residual, and its
/// LIMIT when nothing between the scan and the LIMIT reads every row (no
/// ORDER BY, DISTINCT, window or lock).
pub(crate) fn hint_select(sel: &secantus_pgplan::Select) -> HintGuard {
    let stops = sel.order.is_empty()
        && sel.distinct == secantus_pgplan::Distinct::None
        && sel.windows.is_empty()
        && !sel.with_ties
        && sel.lock.is_none()
        && sel.lock_clauses.is_empty();
    let limit = sel
        .limit
        .filter(|_| stops)
        .map(|l| usize::try_from(l.max(0) + sel.offset.max(0)).unwrap_or(usize::MAX));
    HINTS.with(|h| {
        h.borrow_mut().push(ScanHint {
            table: sel.table.clone(),
            residual: sel.residual.clone(),
            limit,
        })
    });
    HintGuard
}

fn hint_for(table: &str) -> Option<ScanHint> {
    HINTS.with(|h| h.borrow().iter().rev().find(|x| x.table == table).cloned())
}

/// Whether a column carries a collation of its own that does not order
/// by bytes, as the model orders text: `C`, `POSIX` and `C.UTF-8` compare
/// bytewise (`lc_collate_is_c`, and UTF-8 byte order is code point order).
fn own_collation_not_bytewise(c: &&secantus_pgcatalog::Column) -> bool {
    own_collation(c).is_some()
}

/// A column's own collation, when it does not order by bytes.
fn own_collation(c: &secantus_pgcatalog::Column) -> Option<String> {
    let coll = c.extra.get_str("collation").ok()?.trim_matches('"');
    (!matches!(coll, "C" | "POSIX" | "C.UTF-8" | "default")).then(|| coll.to_string())
}

/// A GIN index this models: array columns under `array_ops`, scalar
/// columns under `btree_gin`'s opclasses, `jsonb`
/// columns under `jsonb_ops` or `jsonb_path_ops`, `tsvector` columns
/// under `tsvector_ops` -- one, or several (a multi-column index).
#[derive(Debug, Clone)]
pub(crate) struct GinShape {
    pub(crate) oid: i64,
    pub(crate) name: String,
    pub(crate) field: String,
    /// The array's element type, `jsonb` for `jsonb_ops`, or `tsvector`
    /// for `tsvector_ops`.
    pub(crate) elem: String,
    /// Every key column, `field` and `elem` the first: a multi-column
    /// index's pages are modelled, its scans are not.
    pub(crate) cols: Vec<(String, String)>,
    /// Each key column's opclass, in `cols`' order.
    ops: std::sync::Arc<[ElemOps]>,
    /// `fastupdate` (on unless `WITH` turned it off).
    pub(crate) fastupdate: bool,
    /// `gin_pending_list_limit`, kB, when `WITH` set it.
    pub(crate) pending_limit_kb: Option<usize>,
    /// A partial index's WHERE, planned: only a row it holds true for
    /// has entries (`index_build`'s and `ExecInsertIndexTuples`'
    /// `ExecQual` on the predicate).
    pub(crate) predicate: Option<secantus_pgplan::ColumnExpr>,
    /// An expression index's keys, one planned expression per column
    /// (`FormIndexDatum` evaluates them; a plain column key is its name).
    /// Its pages are modelled, its scans are not.
    pub(crate) exprs: Option<Vec<secantus_pgplan::ColumnExpr>>,
}

/// A GiST index this models: one `point` or `box` column under its
/// default opclass.
#[derive(Debug, Clone)]
pub(crate) struct GistShape {
    pub(crate) oid: i64,
    pub(crate) name: String,
    pub(crate) field: String,
    pub(crate) opclass: Opclass,
    pub(crate) fillfactor: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum AmShape {
    Gin(Box<GinShape>),
    Gist(GistShape),
}

impl AmShape {
    fn oid(&self) -> i64 {
        match self {
            AmShape::Gin(s) => s.oid,
            AmShape::Gist(s) => s.oid,
        }
    }
    pub(crate) fn name(&self) -> &str {
        match self {
            AmShape::Gin(s) => &s.name,
            AmShape::Gist(s) => &s.name,
        }
    }
}

/// `array_ops` over an element type, or `jsonb_ops` (`elem` is `jsonb`):
/// its keys' comparison, and the sizes they take in an index tuple.
#[derive(Debug, Clone)]
pub(crate) struct ElemOps {
    elem: String,
    /// The column's collation, when it does not order by bytes.
    collation: Option<String>,
    /// How a key lies in an index tuple: its storage type (`text` for
    /// `jsonb_ops` and `tsvector_ops`, `int4` for `jsonb_path_ops`), with
    /// the column's typmod, which a `char(n)` is padded to.
    laid: crate::heap::Laid,
}

impl ElemOps {
    fn new(elem: &str, typmod: i32, collation: Option<String>) -> ElemOps {
        let storage = match elem {
            "jsonb" | "tsvector" => "text",
            "jsonb_path" => "int4",
            // The one spelling `pgtypes` does not resolve to its type.
            "bit varying" => "varbit",
            other => other,
        };
        ElemOps {
            elem: elem.to_string(),
            collation,
            laid: crate::heap::Laid::of(storage, typmod),
        }
    }

    fn numeric(v: &Bson) -> Option<f64> {
        match v {
            Bson::Int32(i) => Some(f64::from(*i)),
            Bson::Int64(i) => Some(*i as f64),
            Bson::Double(d) => Some(*d),
            _ => None,
        }
    }

    /// The element types whose order and size the model reproduces.
    fn supported(elem: &str) -> bool {
        matches!(
            elem,
            "int2"
                | "int4"
                | "int8"
                | "smallint"
                | "integer"
                | "bigint"
                | "oid"
                | "float4"
                | "float8"
                | "real"
                | "double precision"
                | "bool"
                | "boolean"
                | "text"
                | "varchar"
                | "character varying"
                | "jsonb"
                | "jsonb_path"
                | "tsvector"
                | "date"
                | "timestamp"
                | "timestamp without time zone"
                | "timestamptz"
                | "timestamp with time zone"
                | "numeric"
                | "decimal"
                | "interval"
                | "time"
                | "time without time zone"
                | "timetz"
                | "time with time zone"
                | "bytea"
                | "bpchar"
                | "name"
                | "\"char\""
                | "bit"
                | "varbit"
                | "bit varying"
                | "money"
                | "uuid"
                | "inet"
                | "cidr"
                | "macaddr"
                | "macaddr8"
        )
    }

    /// `numeric`'s keys: varlena datums compared by `cmp_numerics`.
    fn is_numeric(&self) -> bool {
        matches!(self.elem.as_str(), "numeric" | "decimal")
    }

    /// A stored value as the key its opclass compares: an `inet` as its
    /// `inet_struct` bytes, `money` as its cents and a `"char"` as its byte,
    /// each read from its text once rather than at every comparison. Any
    /// other value is its own key.
    fn key_datum(&self, v: &Bson) -> Bson {
        let key = match (self.elem.as_str(), v) {
            (_, Bson::Null) => None,
            ("inet" | "cidr", Bson::String(t)) => {
                secantus_pgplan::hashfn::inet_bytes(t).ok().map(|bytes| {
                    Bson::Binary(bson::Binary {
                        subtype: bson::spec::BinarySubtype::Generic,
                        bytes,
                    })
                })
            }
            ("money", v) => secantus_pgplan::money::cents_of(v).map(Bson::Int64),
            ("\"char\"", Bson::String(t)) => {
                Some(Bson::Int32(i32::from(t.bytes().next().unwrap_or_default())))
            }
            _ => None,
        };
        key.unwrap_or_else(|| v.clone())
    }

    /// `index_form_tuple`'s MAXALIGNed size for a tuple whose data before
    /// the key ends at `start`.
    fn tuple_size(&self, start: usize, v: &Bson) -> usize {
        (self.laid.end(start, v) + 7) & !7
    }

    /// A type with a collation, which its comparison honours. `jsonb_ops`'
    /// and `tsvector_ops`' `text` keys have none.
    fn collatable(&self) -> bool {
        matches!(
            self.elem.as_str(),
            "text" | "varchar" | "character varying" | "bpchar" | "name"
        )
    }

    fn tsvector(&self) -> bool {
        self.elem == "tsvector"
    }

    fn jsonb(&self) -> bool {
        self.elem == "jsonb"
    }

    /// `time`'s keys: an 8-byte `TimeADT`, microseconds since midnight.
    fn is_time(&self) -> bool {
        matches!(self.elem.as_str(), "time" | "time without time zone")
    }

    /// `timetz`'s keys: a 12-byte `TimeTzADT`, the microseconds since
    /// midnight in its zone and the zone in seconds west of Greenwich.
    fn is_timetz(&self) -> bool {
        matches!(self.elem.as_str(), "timetz" | "time with time zone")
    }

    /// `varstr_cmp`: bytewise, or under the column's collation with a
    /// bytewise tie-break (a deterministic collation's sort key carries it).
    fn text_cmp(&self, x: &str, y: &str) -> std::cmp::Ordering {
        if let Some(coll) = &self.collation {
            if let (Ok(a), Ok(b)) = (
                secantus_pgplan::collation::sort_key(coll, x),
                secantus_pgplan::collation::sort_key(coll, y),
            ) {
                return a.cmp(&b);
            }
        }
        x.as_bytes().cmp(y.as_bytes())
    }

    /// `jsonb_path_ops` (`elem` is `jsonb_path`): its keys are `int4`
    /// path hashes, compared as `btint4cmp` compares them.
    fn jsonb_path(&self) -> bool {
        self.elem == "jsonb_path"
    }
}

/// A GIN index's key columns, each with its opclass (`GinState`): a key's
/// `att` picks its column, 0 in a one-column index.
pub(crate) struct GinOps {
    cols: std::sync::Arc<[ElemOps]>,
}

impl GinOps {
    fn of(s: &GinShape) -> GinOps {
        GinOps {
            cols: std::sync::Arc::clone(&s.ops),
        }
    }

    fn col(&self, att: u16) -> &ElemOps {
        &self.cols[usize::from(att.max(1)) - 1]
    }

    /// `ginExtractEntries` for each column of `row` in turn, each key
    /// marked with its column when there are several.
    fn row_keys(&self, s: &GinShape, row: &Document) -> Vec<GinKey> {
        // An expression the write path fails on is raised there; the
        // model only mirrors the write.
        let evaluated: Option<Vec<Option<Bson>>> = s.exprs.as_ref().map(|exprs| {
            exprs
                .iter()
                .map(|e| secantus_pgplan::apply_row_expr(e, row).ok())
                .collect()
        });
        let value = |i: usize| match &evaluated {
            Some(values) => values[i].as_ref(),
            None => row.get(&s.cols[i].0),
        };
        if self.cols.len() == 1 {
            return gin_keys(&self.cols[0], value(0));
        }
        let mut out = Vec::new();
        for (i, ops) in self.cols.iter().enumerate() {
            let att = u16::try_from(i + 1).unwrap_or(u16::MAX);
            out.extend(gin_keys(ops, value(i)).into_iter().map(|k| k.of_att(att)));
        }
        out
    }
}

impl KeyOps for GinOps {
    fn cmp(&self, att: u16, a: &Bson, b: &Bson) -> std::cmp::Ordering {
        self.col(att).cmp(0, a, b)
    }

    fn key_size(&self, att: u16, v: &Bson) -> usize {
        // `index_form_tuple`'s 8-byte header, and the `int2` attnum a
        // multi-column index stores before the key.
        let start = if att == 0 { 8 } else { 8 + 2 };
        self.col(att).tuple_size(start, v)
    }

    fn datum_size(&self, att: u16, v: &Bson) -> Option<usize> {
        self.col(att).datum_size(0, v)
    }
}

/// One column's opclass alone, as a one-column index has it (`att` 0).
impl KeyOps for ElemOps {
    fn cmp(&self, _: u16, a: &Bson, b: &Bson) -> std::cmp::Ordering {
        // `interval_cmp_internal`: 30-day months, 24-hour days, in 128 bits.
        if let (Some(x), Some(y)) = (
            secantus_pgplan::Interval::from_bson(a),
            secantus_pgplan::Interval::from_bson(b),
        ) {
            return x.comparable_micros().cmp(&y.comparable_micros());
        }
        if self.is_time() {
            // `time_cmp`: the microseconds since midnight. A `time` is held
            // as its text, which orders otherwise only while every value
            // writes its fraction the same way.
            let micros = |v: &Bson| secantus_pgplan::hashfn::time_micros(v).ok();
            if let (Some(x), Some(y)) = (micros(a), micros(b)) {
                return x.cmp(&y);
            }
        }
        if self.is_timetz() {
            // `timetz_cmp_internal`: the time in UTC (the time plus the zone
            // west of Greenwich), then the zone, so the same instant in two
            // zones is not equal.
            let parts = |v: &Bson| secantus_pgplan::hashfn::timetz_parts(v).ok();
            if let (Some((xt, xz)), Some((yt, yz))) = (parts(a), parts(b)) {
                let utc = |t: i64, z: i32| t + i64::from(z) * 1_000_000;
                return utc(xt, xz).cmp(&utc(yt, yz)).then(xz.cmp(&yz));
            }
        }
        if self.is_numeric() {
            // `cmp_numerics`: NaN equal to itself and above every number.
            let text = |v: &Bson| secantus_pgplan::numeric::numeric_operand_text(v);
            if let (Some(x), Some(y)) = (text(a), text(b)) {
                if let Some(o) = secantus_pgplan::numeric::compare_decimal_text(&x, &y) {
                    return o;
                }
            }
        }
        match (a, b) {
            (Bson::Int32(x), Bson::Int32(y)) => x.cmp(y),
            (Bson::Int64(x), Bson::Int64(y)) => x.cmp(y),
            (Bson::Boolean(x), Bson::Boolean(y)) => x.cmp(y),
            // `bpcharcmp` leaves out both trailing blanks (`bcTruelen`).
            (Bson::String(x), Bson::String(y)) if self.elem == "bpchar" => {
                self.text_cmp(x.trim_end_matches(' '), y.trim_end_matches(' '))
            }
            // A `bit` string's digits order as `bit_cmp` orders its bits
            // (the shorter first when the packed bytes agree), and a
            // `uuid`'s, `macaddr`'s and `macaddr8`'s hex as their bytes.
            (Bson::String(x), Bson::String(y)) => self.text_cmp(x, y),
            (Bson::Binary(x), Bson::Binary(y)) if matches!(self.elem.as_str(), "inet" | "cidr") => {
                secantus_pgplan::network_cmp(&x.bytes, &y.bytes).cmp(&0)
            }
            // `byteacmp`: bytewise, then the shorter first.
            (Bson::Binary(x), Bson::Binary(y)) => x.bytes.cmp(&y.bytes),
            _ => match (Self::numeric(a), Self::numeric(b)) {
                // `btfloat8cmp`: NaN above everything.
                (Some(x), Some(y)) => match (x.is_nan(), y.is_nan()) {
                    (true, true) => std::cmp::Ordering::Equal,
                    (true, false) => std::cmp::Ordering::Greater,
                    (false, true) => std::cmp::Ordering::Less,
                    _ => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                },
                _ => crate::compare_values(a, b),
            },
        }
    }

    fn key_size(&self, _: u16, v: &Bson) -> usize {
        self.tuple_size(8, v)
    }

    /// `getDatumCopy`: nothing for a by-value key, a fixed-length
    /// by-reference one's length (an `interval`'s 16, a `macaddr8`'s 8), and
    /// a varlena with its 4-byte header.
    fn datum_size(&self, _: u16, v: &Bson) -> Option<usize> {
        self.laid.by_reference_size(v)
    }
}

/// A model of one index.
#[derive(Debug, Clone)]
enum Model {
    Gin(Gin),
    Gist(Gist),
}

type ModelKey = (usize, String, i64);

fn models() -> &'static Mutex<HashMap<ModelKey, Model>> {
    static M: OnceLock<Mutex<HashMap<ModelKey, Model>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `jsonb_gin.c`'s key flags.
const JGINFLAG_KEY: u8 = 0x01;
const JGINFLAG_NULL: u8 = 0x02;
const JGINFLAG_BOOL: u8 = 0x03;
const JGINFLAG_NUM: u8 = 0x04;
const JGINFLAG_STR: u8 = 0x05;
const JGINFLAG_HASHED: u8 = 0x10;
/// `JGIN_MAXLENGTH`: a longer string is keyed by its hash.
const JGIN_MAXLENGTH: usize = 125;

/// `make_text_key`: the flag byte, then the string, or the string's
/// `hash_any` in eight hex digits when it is longer than `JGIN_MAXLENGTH`
/// bytes. Kept as a string whose bytes are the key's, so that the byte
/// order `gin_compare_jsonb` (C-collation `varstr_cmp`) sorts by is the
/// string's.
fn jsonb_text_key(flag: u8, s: &str) -> Bson {
    let bytes = secantus_pgplan::server_encoding::bytes(s);
    let (flag, s) = if bytes.len() > JGIN_MAXLENGTH {
        let h = secantus_pgplan::hashpart::hash_bytes_extended(&bytes, 0) as u32;
        (flag | JGINFLAG_HASHED, format!("{h:08x}"))
    } else {
        (flag, s.to_string())
    };
    let mut out = String::with_capacity(1 + s.len());
    out.push(char::from(flag));
    out.push_str(&s);
    Bson::String(out)
}

/// `make_scalar_key`.
fn jsonb_scalar_key(v: &secantus_pgplan::json::Json, is_key: bool) -> Bson {
    use secantus_pgplan::json::Json;
    match v {
        Json::Null => jsonb_text_key(JGINFLAG_NULL, ""),
        Json::Bool(b) => jsonb_text_key(JGINFLAG_BOOL, if *b { "t" } else { "f" }),
        Json::Number(n) => {
            jsonb_text_key(JGINFLAG_NUM, &secantus_pgplan::json::numeric_normalize(n))
        }
        Json::Str(s) => jsonb_text_key(if is_key { JGINFLAG_KEY } else { JGINFLAG_STR }, s),
        // The walk below passes scalars only.
        Json::Array(_) | Json::Object(_) => jsonb_text_key(JGINFLAG_NULL, ""),
    }
}

/// `gin_extract_jsonb`'s walk: every object key a key, every object value
/// and array element a value, except that a string element is keyed as an
/// object key would be ("pretend string array elements are keys"). A bare
/// scalar is a one-element raw-scalar array.
fn jsonb_walk(v: &secantus_pgplan::json::Json, out: &mut Vec<Bson>, elem: bool) {
    use secantus_pgplan::json::Json;
    match v {
        Json::Array(items) => {
            for i in items {
                jsonb_walk(i, out, true);
            }
        }
        Json::Object(members) => {
            for (k, val) in members {
                out.push(jsonb_text_key(JGINFLAG_KEY, k));
                jsonb_walk(val, out, false);
            }
        }
        scalar => out.push(jsonb_scalar_key(
            scalar,
            elem && matches!(scalar, Json::Str(_)),
        )),
    }
}

/// `gin_extract_jsonb_path`'s walk: each value and element keyed by the
/// hash of the keys on its path and then its own value
/// (`JsonbHashScalarValue`). A container passes its hash on to what it
/// holds, so nesting in an array adds nothing; each key starts again from
/// its object's hash.
fn jsonb_path_walk(v: &secantus_pgplan::json::Json, hash: u32, out: &mut Vec<Bson>) {
    use secantus_pgplan::hashfn::jsonb_hash_scalar;
    use secantus_pgplan::json::Json;
    match v {
        Json::Array(items) => {
            for i in items {
                jsonb_path_walk(i, hash, out);
            }
        }
        Json::Object(members) => {
            for (k, val) in members {
                let keyed = jsonb_hash_scalar(&Json::Str(k.clone()), hash);
                jsonb_path_walk(val, keyed, out);
            }
        }
        scalar => out.push(Bson::Int32(jsonb_hash_scalar(scalar, hash) as i32)),
    }
}

/// `gin_extract_jsonb_path`'s keys of a stored `jsonb` text, through
/// `ginExtractEntries`. A bare scalar is a one-element raw-scalar array.
fn jsonb_path_keys(ops: &ElemOps, text: &str) -> Vec<GinKey> {
    let Ok(parsed) = secantus_pgplan::json::parse(text) else {
        return gin_index::value_keys(ops, None);
    };
    // The stored value is normalised; a duplicate key keeps its last value.
    let parsed = match secantus_pgplan::json::parse(&secantus_pgplan::json::render_jsonb(&parsed)) {
        Ok(p) => p,
        Err(_) => parsed,
    };
    let mut keys = Vec::new();
    jsonb_path_walk(&parsed, 0, &mut keys);
    gin_index::value_keys(ops, Some(&keys))
}

/// `gin_extract_jsonb`'s keys of a stored `jsonb` text, through
/// `ginExtractEntries` (sorted, duplicates gone, none an `EmptyItem`).
fn jsonb_keys(ops: &ElemOps, text: &str) -> Vec<GinKey> {
    use secantus_pgplan::json::Json;
    let Ok(parsed) = secantus_pgplan::json::parse(text) else {
        return gin_index::value_keys(ops, None);
    };
    // The stored value is normalised; a duplicate key keeps its last value.
    let parsed = match secantus_pgplan::json::parse(&secantus_pgplan::json::render_jsonb(&parsed)) {
        Ok(p) => p,
        Err(_) => parsed,
    };
    let mut keys = Vec::new();
    match &parsed {
        Json::Array(_) | Json::Object(_) => jsonb_walk(&parsed, &mut keys, false),
        scalar => jsonb_walk(&Json::Array(vec![scalar.clone()]), &mut keys, false),
    }
    gin_index::value_keys(ops, Some(&keys))
}

/// `gin_extract_tsvector`'s keys of a stored `tsvector` text: each
/// lexeme as a `text`, through `ginExtractEntries`. `gin_cmp_tslexeme`
/// (`tsCompareString`, not prefix) is a byte comparison, shorter first on
/// a common prefix -- the order `ElemOps::cmp` gives two strings. An empty
/// vector has no keys (an `EmptyItem`).
fn tsvector_keys(ops: &ElemOps, text: &str) -> Vec<GinKey> {
    let Ok(v) = secantus_pgplan::fts::parse_vector(text) else {
        return gin_index::value_keys(ops, None);
    };
    let lexemes: Vec<Bson> = v.0.into_keys().map(Bson::String).collect();
    gin_index::value_keys(ops, Some(&lexemes))
}

/// A GIN key list of a stored value (`ginExtractEntries`).
fn gin_keys(ops: &ElemOps, v: Option<&Bson>) -> Vec<GinKey> {
    if ops.tsvector() {
        return match v {
            Some(Bson::String(t)) => tsvector_keys(ops, t),
            _ => gin_index::value_keys(ops, None),
        };
    }
    if ops.jsonb_path() {
        return match v {
            Some(Bson::String(t)) => jsonb_path_keys(ops, t),
            _ => gin_index::value_keys(ops, None),
        };
    }
    if ops.jsonb() {
        return match v {
            Some(Bson::String(t)) => jsonb_keys(ops, t),
            _ => gin_index::value_keys(ops, None),
        };
    }
    match v {
        None | Some(Bson::Null) => gin_index::value_keys(ops, None),
        Some(Bson::Array(a)) => {
            let keys: Vec<Bson> = a.iter().map(|e| ops.key_datum(e)).collect();
            gin_index::value_keys(ops, Some(&keys))
        }
        Some(other) => gin_index::value_keys(ops, Some(&[ops.key_datum(other)])),
    }
}

/// A GiST key of a stored value (`gist_point_compress`, or the box).
/// Whether `row` has entries in `s`: always, unless `s` is partial and
/// its predicate is not true for the row (false and NULL both leave it out).
/// The model only mirrors the write: an error evaluating the predicate is
/// raised by the write path itself, which evaluates it too.
fn gin_admits(s: &GinShape, row: &Document) -> bool {
    s.predicate
        .as_ref()
        .is_none_or(|p| secantus_pgplan::apply_row_expr(p, row).ok() == Some(Bson::Boolean(true)))
}

fn gist_key(v: Option<&Bson>) -> gist_index::Key {
    match secantus_pgplan::geom::from_bson(v?)? {
        secantus_pgplan::geom::Geo::Point(p) => Some(BoxF::point(p.x, p.y)),
        secantus_pgplan::geom::Geo::Box(h, l) => Some(BoxF {
            hx: h.x,
            hy: h.y,
            lx: l.x,
            ly: l.y,
        }),
        _ => None,
    }
}

/// One residual conjunct `column op constant` (the column on the left,
/// the operator commuted when it was on the right).
#[derive(Debug, Clone)]
struct OpQual {
    field: String,
    op: String,
    value: Bson,
}

/// A residual's top-level conjuncts as `column op constant`, or `None`
/// when any conjunct is something else.
fn residual_quals(residual: &secantus_pgplan::ColumnExpr) -> Option<Vec<OpQual>> {
    let secantus_pgplan::ColumnExpr::Row {
        expr,
        fields,
        params,
        param_types,
        ..
    } = residual
    else {
        return None;
    };
    let mut conjuncts = Vec::new();
    let mut stack = vec![expr.as_ref().clone()];
    while let Some(n) = stack.pop() {
        match n.node.as_ref() {
            Some(N::BoolExpr(b))
                if pg_query::protobuf::BoolExprType::try_from(b.boolop)
                    == Ok(pg_query::protobuf::BoolExprType::AndExpr) =>
            {
                stack.extend(b.args.iter().rev().cloned());
            }
            _ => conjuncts.push(n),
        }
    }
    let n_params = params.len();
    let column = |n: &pg_query::protobuf::Node| -> Option<usize> {
        match n.node.as_ref()? {
            N::ParamRef(p) if p.number as usize > n_params => {
                Some(p.number as usize - n_params - 1)
            }
            _ => None,
        }
    };
    let mentions_column = |n: &pg_query::protobuf::Node| -> bool {
        n.node.as_ref().is_some_and(|x| {
            x.nodes().iter().any(|(r, _, _, _)| {
                matches!(r, pg_query::NodeRef::ParamRef(p) if p.number as usize > n_params)
            })
        })
    };
    let mut out = Vec::new();
    for c in conjuncts {
        let Some(N::AExpr(e)) = c.node.as_ref() else {
            return None;
        };
        if pg_query::protobuf::AExprKind::try_from(e.kind)
            != Ok(pg_query::protobuf::AExprKind::AexprOp)
        {
            return None;
        }
        let [op] = e.name.as_slice() else {
            return None;
        };
        let Some(N::String(op)) = op.node.as_ref() else {
            return None;
        };
        let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
        let (col, other, op) = match (column(l), column(r)) {
            (Some(i), None) if !mentions_column(r) => (i, r, op.sval.clone()),
            (None, Some(i)) if !mentions_column(l) => (i, l, commute(&op.sval)?.to_string()),
            _ => return None,
        };
        let constant = secantus_pgplan::ColumnExpr::Row {
            expr: Box::new(other.clone()),
            fields: fields.clone(),
            params: params.clone(),
            param_types: param_types.clone(),
            result_type: String::new(),
            widths: vec![None; fields.len()],
            scratch: Default::default(),
        };
        let value = secantus_pgplan::apply_row_expr(&constant, &Document::new()).ok()?;
        out.push(OpQual {
            field: fields.get(col)?.1.clone(),
            op,
            value,
        });
    }
    Some(out)
}

/// An operator's commutator, for `constant op column`.
fn commute(op: &str) -> Option<&'static str> {
    Some(match op {
        "@>" => "<@",
        "<@" => "@>",
        "&&" => "&&",
        "<<" => ">>",
        ">>" => "<<",
        "<^" => ">^",
        ">^" => "<^",
        "<<|" => "|>>",
        "|>>" => "<<|",
        _ => return None,
    })
}

/// `restriction_selectivity` of a `point` or `box` qual, whose estimators
/// ignore statistics (`positionsel`, `areasel`, `contsel`).
fn geo_selectivity(column_type: &str, op: &str) -> Option<f64> {
    match (column_type, op) {
        ("point", "<<" | ">>" | "<^" | ">^" | "<<|" | "|>>") => Some(0.1),
        ("point", "<@") => Some(0.001),
        ("box", "<<" | ">>" | "&<" | "&>" | "<<|" | "|>>" | "&<|" | "|&>" | "<^" | ">^") => {
            Some(0.1)
        }
        ("box", "@>" | "<@") => Some(0.001),
        ("box", "&&") => Some(0.005),
        _ => None,
    }
}

/// `arraycontsel` over a column with no statistics, its constant having
/// `distinct` distinct non-NULL elements and a NULL one if `has_null`:
/// `mcelem_array_selec` with no most-common elements, each distinct
/// element `Min(DEFAULT_CONTAIN_SEL, minfreq / 2)` (minfreq a float4);
/// `<@` the default. `None` for another operator.
pub(crate) fn arraycontsel_default(op: &str, distinct: usize, has_null: bool) -> Option<f64> {
    let elem_selec = 0.005f64.min(f64::from(2.0f32 * 0.005f32 / 2.0));
    match op {
        "@>" | "&&" => {
            if op == "@>" && has_null {
                return Some(0.0);
            }
            let mut selec = if op == "@>" { 1.0 } else { 0.0 };
            for _ in 0..distinct {
                if op == "@>" {
                    selec *= elem_selec;
                } else {
                    selec = selec + elem_selec - selec * elem_selec;
                }
            }
            Some(selec.clamp(0.0, 1.0))
        }
        "<@" => Some(0.005),
        _ => None,
    }
}

/// A GIN strategy (`array_ops`): `&&` 1, `@>` 2, `<@` 3.
fn gin_strategy(op: &str) -> Option<u16> {
    Some(match op {
        "&&" => 1,
        "@>" => 2,
        "<@" => 3,
        _ => return None,
    })
}

/// A GiST strategy of `opclass` for `op` against `value`, and the query.
fn gist_query(opclass: Opclass, op: &str, value: &Bson) -> Option<Query> {
    let key = gist_key(Some(value))?;
    let is_box = matches!(
        secantus_pgplan::geom::from_bson(value),
        Some(secantus_pgplan::geom::Geo::Box(..))
    );
    let strategy = match (opclass, op, is_box) {
        (Opclass::Point, "<<", false) => 1,
        (Opclass::Point, ">>", false) => 5,
        (Opclass::Point, "<<|", false) => 10,
        (Opclass::Point, "|>>", false) => 11,
        (Opclass::Point, "<^", false) => 29,
        (Opclass::Point, ">^", false) => 30,
        (Opclass::Point, "<@", true) => 28,
        (Opclass::Box, "<<", true) => 1,
        (Opclass::Box, "&<", true) => 2,
        (Opclass::Box, "&&", true) => 3,
        (Opclass::Box, "&>", true) => 4,
        (Opclass::Box, ">>", true) => 5,
        (Opclass::Box, "@>", true) => 7,
        (Opclass::Box, "<@", true) => 8,
        (Opclass::Box, "&<|", true) => 9,
        (Opclass::Box, "<<|", true) => 10,
        (Opclass::Box, "|>>", true) => 11,
        (Opclass::Box, "|&>", true) => 12,
        _ => return None,
    };
    Some(Query {
        strategy,
        arg: key,
        arg_is_box: is_box && opclass == Opclass::Point,
    })
}

/// A GIN or GiST path the planner weighs for a scan, and what it is.
pub(crate) struct AmPath {
    pub(crate) shape: AmShape,
    /// The quals the index serves (positions in the residual's quals).
    quals: Vec<usize>,
    pub(crate) bitmap: (f64, f64),
    /// A plain index scan (GiST only).
    pub(crate) index: Option<(f64, f64)>,
}

/// The residual's quals priced for the planner: every conjunct as a
/// filter operator, their selectivity, and the GIN and GiST paths they
/// open.
pub(crate) struct AmPlan {
    quals: Vec<OpQual>,
    pub(crate) selectivity: f64,
    pub(crate) paths: Vec<AmPath>,
    pub(crate) limit: Option<usize>,
    residual: Option<secantus_pgplan::ColumnExpr>,
}

impl AmPlan {
    pub(crate) fn nquals(&self) -> usize {
        self.quals.len()
    }
}

impl crate::PgHandler {
    fn am_store(&self) -> usize {
        std::sync::Arc::as_ptr(&self.storage) as usize
    }

    /// `table`'s GIN and GiST indexes the models cover; one left out is
    /// never chosen for a SERIALIZABLE scan, which then locks the table.
    pub(crate) fn am_shapes(&self, table: &str) -> Vec<AmShape> {
        type Memo = HashMap<(usize, String), (u64, std::sync::Arc<HashMap<String, Vec<AmShape>>>)>;
        static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
        if table.starts_with("__") {
            return Vec::new();
        }
        let version = crate::catalog_cache()
            .version
            .load(std::sync::atomic::Ordering::SeqCst);
        let mid_ddl = self
            .catalog_statements
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
            || self.block_wrote_catalog();
        let key = (self.am_store(), self.db().to_string());
        let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
        if !mid_ddl {
            if let Some((v, m)) = memo.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                if *v == version {
                    return m.get(table).cloned().unwrap_or_default();
                }
            }
        }
        let mut by_table: HashMap<String, Vec<AmShape>> = HashMap::new();
        let mut stored_of: HashMap<String, Vec<Document>> = HashMap::new();
        // While a statement changes the catalog, only this table's (RP-921):
        // nothing is memoised then, and every table's list re-reads the
        // whole catalog.
        let relations = if self.in_catalog_statement() {
            self.table_index_relations_of(table)
        } else {
            self.index_relations()
        };
        let diag_rel: Vec<String> = relations
            .iter()
            .map(|ix| {
                format!(
                    "{}:{}:ready={}:keys={:?}",
                    ix.table.name, ix.name, ix.ready, ix.keys
                )
            })
            .collect();
        for ix in relations {
            // Not one a failed CONCURRENTLY build left (RP-1454).
            if ix.primary
                || ix.exclusion
                || !ix.ready
                || ix.keys.is_empty()
                || ix.keys.iter().any(|k| *k < 0)
            {
                continue;
            }
            let def = &ix.table;
            let stored = stored_of.entry(def.name.clone()).or_insert_with(|| {
                self.storage
                    .list_indexes(self.db(), &def.name)
                    .unwrap_or_default()
            });
            let Some(d) = stored
                .iter()
                .find(|d| d.get_str("name") == Ok(ix.name.as_str()))
            else {
                continue;
            };
            let opt = |k: &str| {
                d.get(k).cloned().or_else(|| {
                    d.get_document("options")
                        .ok()
                        .and_then(|o| o.get(k).cloned())
                })
            };
            let method = opt("sqlMethod");
            let method = method.as_ref().and_then(Bson::as_str).unwrap_or("btree");
            if !matches!(method, "gin" | "gist") {
                continue;
            }
            // A partial GIN index is modelled; a partial GiST one is not.
            let predicate = match opt("sqlPredicate") {
                None => None,
                Some(_) if method == "gist" => continue,
                Some(Bson::String(sql)) => {
                    match secantus_pgplan::plan_check_expression(&sql, def) {
                        Ok(p) => Some(p),
                        Err(_) => continue,
                    }
                }
                Some(_) => continue,
            };
            // A multi-column GiST index is not modelled.
            if method == "gist" && ix.keys.len() != 1 {
                continue;
            }
            // Each key's opclass, as `pg_index.indclass` holds it: the
            // column's default (0), or `jsonb_path_ops`.
            let explicit: Vec<i64> = match opt("sqlOpclasses") {
                Some(Bson::Array(a)) => a.iter().map(|v| crate::bson_i64(v).unwrap_or(0)).collect(),
                _ => Vec::new(),
            };
            let mut path_ops = Vec::with_capacity(ix.keys.len());
            for i in 0..ix.keys.len() {
                match explicit.get(i).copied().unwrap_or(0) {
                    0 => path_ops.push(false),
                    oid if method == "gin" => {
                        let named = secantus_pgplan::misc_alter::all_opclasses()
                            .into_iter()
                            .find(|o| o.oid == oid)
                            .map(|o| o.schema == "pg_catalog" && o.name == "jsonb_path_ops");
                        if named != Some(true) {
                            break;
                        }
                        path_ops.push(true);
                    }
                    _ => break,
                }
            }
            if path_ops.len() != ix.keys.len() {
                continue;
            }
            // An expression GIN index is modelled, each key evaluated from
            // its planned expression and typed as the expression is; an
            // expression GiST one is not.
            let exprs: Option<Vec<secantus_pgplan::ColumnExpr>> = match opt("sqlExpressions") {
                None if ix.keys.contains(&0) => continue,
                None => None,
                Some(_) if method == "gist" => continue,
                Some(Bson::Array(a)) => {
                    let planned = a
                        .iter()
                        .map(|e| {
                            e.as_str().and_then(|sql| {
                                secantus_pgplan::plan_check_expression(sql, def).ok()
                            })
                        })
                        .collect::<Option<Vec<_>>>();
                    match planned {
                        Some(p) if p.len() == ix.keys.len() => Some(p),
                        _ => continue,
                    }
                }
                Some(_) => continue,
            };
            // Each key's field (none for an expression), type, typmod, and
            // whether it carries a collation of its own.
            let keys: Vec<(String, String, i32, bool, Option<String>)> = match &exprs {
                Some(exprs) => {
                    // An expression's collation comes from its inputs.
                    let collated = def.columns.iter().any(|c| own_collation_not_bytewise(&c));
                    exprs
                        .iter()
                        .map(|e| {
                            (
                                String::new(),
                                secantus_pgplan::column_expr_type(e).to_string(),
                                -1,
                                collated,
                                None,
                            )
                        })
                        .collect()
                }
                None => {
                    let fields: Vec<String> = d
                        .get_document("key")
                        .map(|k| k.keys().cloned().collect())
                        .unwrap_or_default();
                    if fields.len() != ix.keys.len() {
                        continue;
                    }
                    let Some(cols) = fields
                        .iter()
                        .map(|f| def.columns.iter().find(|c| c.field() == *f))
                        .collect::<Option<Vec<_>>>()
                    else {
                        continue;
                    };
                    cols.iter()
                        .map(|c| {
                            (
                                c.field(),
                                c.pg_type.clone(),
                                c.typmod,
                                false,
                                own_collation(c),
                            )
                        })
                        .collect()
                }
            };
            let reloptions: Vec<String> = match opt("sqlReloptions") {
                Some(Bson::Array(a)) => a
                    .iter()
                    .filter_map(Bson::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
            let reloption = |name: &str| {
                reloptions.iter().find_map(|o| {
                    o.strip_prefix(&format!("{name}="))
                        .map(|v| v.trim().to_ascii_lowercase())
                })
            };
            let shape = if method == "gin" {
                let mut gin_cols = Vec::with_capacity(keys.len());
                let mut ops = Vec::with_capacity(keys.len());
                for ((field, pg_type, typmod, collated, collation), path_ops) in
                    keys.iter().zip(&path_ops)
                {
                    let elem = if *path_ops {
                        if pg_type != "jsonb" {
                            break;
                        }
                        "jsonb_path"
                    } else if matches!(pg_type.as_str(), "jsonb" | "tsvector") {
                        pg_type.as_str()
                    } else {
                        // An array under `array_ops`, or a scalar under
                        // `btree_gin`'s opclass for its type, whose one key
                        // is the value itself (`gin_extract_value_*`).
                        pg_type.strip_suffix("[]").unwrap_or(pg_type.as_str())
                    };
                    let mut elem_ops = ElemOps::new(elem, *typmod, None);
                    let collatable = elem_ops.collatable();
                    if !ElemOps::supported(elem) || (*collated && collatable) {
                        break;
                    }
                    // A key's collation must resolve to one the model can
                    // order by.
                    let collation = collation.clone().filter(|_| collatable);
                    if collation.as_deref().is_some_and(|c| {
                        !secantus_pgplan::collation::resolve(c).is_ok_and(|r| r.is_locale())
                    }) {
                        break;
                    }
                    elem_ops.collation = collation;
                    ops.push(elem_ops);
                    gin_cols.push((field.clone(), elem.to_string()));
                }
                if gin_cols.len() != keys.len() {
                    continue;
                }
                AmShape::Gin(Box::new(GinShape {
                    oid: ix.oid,
                    name: ix.name.clone(),
                    field: gin_cols[0].0.clone(),
                    elem: gin_cols[0].1.clone(),
                    cols: gin_cols,
                    ops: ops.into(),
                    fastupdate: !matches!(
                        reloption("fastupdate").as_deref(),
                        Some("off" | "false" | "no" | "0")
                    ),
                    pending_limit_kb: reloption("gin_pending_list_limit")
                        .and_then(|v| v.parse().ok()),
                    predicate,
                    exprs,
                }))
            } else {
                let opclass = match keys[0].1.as_str() {
                    "point" => Opclass::Point,
                    "box" => Opclass::Box,
                    _ => continue,
                };
                AmShape::Gist(GistShape {
                    oid: ix.oid,
                    name: ix.name.clone(),
                    field: keys[0].0.clone(),
                    opclass,
                    fillfactor: reloption("fillfactor")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(90),
                })
            };
            by_table.entry(def.name.clone()).or_default().push(shape);
        }
        if let Ok(path) = std::env::var("SECANTUS_AM_DIAG") {
            if !by_table.contains_key(table) {
                let stored = self
                    .storage
                    .list_indexes(self.db(), table)
                    .unwrap_or_default();
                let gin = stored.iter().any(|d| format!("{d}").contains("gin"));
                if gin {
                    use std::io::Write as _;
                    let bt = std::backtrace::Backtrace::force_capture().to_string();
                    let frames: Vec<&str> = bt
                        .lines()
                        .filter(|l| l.contains("secantus_pg::") && !l.contains("am_shapes"))
                        .take(8)
                        .collect();
                    let line = format!(
                        "AMDIAG table={table} version={version} now={} mid_ddl={mid_ddl} in_cat_stmt={} in_txn={} gen={:?} thread={:?} rels={:?} stored={:?} stack={:?}\n",
                        crate::catalog_cache().version.load(std::sync::atomic::Ordering::SeqCst),
                        self.in_catalog_statement(),
                        self.storage.in_user_txn(),
                        secantus_storage::planner_generation(),
                        std::thread::current().name(),
                        diag_rel,
                        stored.iter().map(|d| format!("{d}")).collect::<Vec<_>>(),
                        frames,
                    );
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        let _ = f.write_all(line.as_bytes());
                    }
                }
            }
        }
        let m = std::sync::Arc::new(by_table);
        if !mid_ddl {
            memo.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, (version, std::sync::Arc::clone(&m)));
        }
        m.get(table).cloned().unwrap_or_default()
    }

    /// The settings `cost_sort` reads: `work_mem` and `enable_sort`
    /// (RP-1315).
    pub(crate) fn sort_gucs(&self) -> crate::scan_estimate::SortGucs {
        crate::scan_estimate::SortGucs {
            work_mem_kb: self.kb_setting("work_mem", 4096),
            enabled: !self.setting_is("enable_sort", "off"),
        }
    }

    /// `cost_sort` of a join's rows ([`secantus_pgplan::joincost::cost_sort`]),
    /// with `disable_cost` when `enable_sort` is off (RP-1315).
    pub(crate) fn join_sort_cost(
        &self,
        input_total: f64,
        tuples: f64,
        width: i64,
        limit: Option<f64>,
    ) -> (f64, f64) {
        secantus_pgplan::joincost::cost_sort_disabled(
            input_total,
            tuples,
            width,
            limit,
            self.sort_gucs().disable_cost(),
        )
    }

    /// A kB setting of this session, or its default.
    pub(crate) fn kb_setting(&self, name: &str, default: usize) -> usize {
        let v = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned();
        let Some(v) = v else {
            return default;
        };
        let v = v.trim().to_ascii_lowercase();
        let (num, mult) = if let Some(n) = v.strip_suffix("gb") {
            (n, 1024 * 1024)
        } else if let Some(n) = v.strip_suffix("mb") {
            (n, 1024)
        } else if let Some(n) = v.strip_suffix("kb") {
            (n, 1)
        } else {
            (v.as_str(), 1)
        };
        num.trim().parse::<usize>().map_or(default, |n| n * mult)
    }

    /// `table`'s rows in heap order, each with its `ctid`.
    fn am_rows(&self, table: &str) -> Vec<(u64, Document)> {
        let mut rows: Vec<(u64, Document)> = self
            .table_docs(table)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|d| Some((crate::heap::ctid_of(&d)? as u64, d)))
            .collect();
        rows.sort_by_key(|(c, _)| *c);
        rows
    }

    /// CREATE INDEX's build of `shape` over `table` as it is now.
    fn am_build(&self, table: &str, shape: &AmShape) -> Model {
        let rows = self.am_rows(table);
        match shape {
            AmShape::Gin(s) => {
                let ops = GinOps::of(s);
                let keyed: Vec<(u64, Vec<GinKey>)> = rows
                    .iter()
                    .filter(|(_, d)| gin_admits(s, d))
                    .map(|(c, d)| (*c, ops.row_keys(s, d)))
                    .collect();
                Model::Gin(Gin::build(
                    &ops,
                    &keyed,
                    self.kb_setting("maintenance_work_mem", 65536),
                ))
            }
            AmShape::Gist(s) => {
                let keyed: Vec<(u64, gist_index::Key)> = rows
                    .iter()
                    .map(|(c, d)| (*c, gist_key(d.get(&s.field))))
                    .collect();
                Model::Gist(Gist::build(s.opclass, &keyed, s.fillfactor))
            }
        }
    }

    /// `shape`'s model, built over the rows now if it has none (one first
    /// met after a restart).
    fn with_am_model<T>(&self, table: &str, shape: &AmShape, f: impl FnOnce(&mut Model) -> T) -> T {
        let key = (self.am_store(), self.db().to_string(), shape.oid());
        let exists = models()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key);
        let fresh = (!exists).then(|| self.am_build(table, shape));
        let mut m = models().lock().unwrap_or_else(|e| e.into_inner());
        let model = m.entry(key).or_insert_with(|| fresh.expect("built"));
        f(model)
    }

    /// CREATE INDEX, REINDEX or a rewrite: the models of `table`'s GIN
    /// and GiST indexes (those `only` names, or every one) built afresh.
    pub(crate) fn am_built(&self, table: &str, only: Option<&[String]>) {
        for shape in self.am_shapes(table) {
            if only.is_some_and(|names| !names.iter().any(|n| n == shape.name())) {
                continue;
            }
            let model = self.am_build(table, &shape);
            models()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((self.am_store(), self.db().to_string(), shape.oid()), model);
        }
    }

    /// The pages of `table`'s GIN or GiST index `index` as its model has
    /// them, metapage and root included (what `RelationGetNumberOfBlocks`
    /// reads for `pg_relation_size`); `None` when it is not one of the
    /// modelled indexes.
    pub(crate) fn am_pages(&self, table: &str, index: &str) -> Option<u32> {
        let shape = self
            .am_shapes(table)
            .into_iter()
            .find(|s| s.name() == index)?;
        Some(self.with_am_model(table, &shape, |m| match m {
            Model::Gin(g) => g.pages(),
            Model::Gist(g) => g.pages(),
        }))
    }

    /// TRUNCATE: each index empty again.
    pub(crate) fn am_truncated(&self, table: &str) {
        for shape in self.am_shapes(table) {
            let model = match &shape {
                AmShape::Gin(_) => Model::Gin(Gin::empty()),
                AmShape::Gist(_) => Model::Gist(Gist::empty()),
            };
            models()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((self.am_store(), self.db().to_string(), shape.oid()), model);
        }
    }

    /// VACUUM's index pass: the dead TIDs leave each model. With none dead
    /// it is the cleanup VACUUM always makes (`amvacuumcleanup`), which
    /// moves a GIN index's pending list into its tree and counts its
    /// statistics afresh. A page that move splits keeps its SIREAD locks on
    /// both halves (`PredicateLockPageSplit`); VACUUM's own transaction is
    /// never serializable, so it conflicts with none.
    pub(crate) fn am_bulk_delete(&self, table: &str, dead: &std::collections::HashSet<i64>) {
        let work_mem = self.kb_setting("maintenance_work_mem", 65536);
        for shape in self.am_shapes(table) {
            let ops = match &shape {
                AmShape::Gin(s) => Some(GinOps::of(s)),
                AmShape::Gist(_) => None,
            };
            let events = self.with_am_model(table, &shape, |m| match (m, &ops) {
                (Model::Gin(g), Some(ops)) => {
                    g.vacuum(ops, &|t| dead.contains(&(t as i64)), work_mem)
                }
                (Model::Gist(g), _) => {
                    g.vacuum(&|t| dead.contains(&(t as i64)));
                    Vec::new()
                }
                _ => Vec::new(),
            });
            for e in events {
                if let gin_index::Event::Split(old, new) = e {
                    self.ssi_page_split(shape.oid(), old, new);
                }
            }
        }
    }

    /// New tuple versions of `table` that are not heap-only, into each GIN
    /// and GiST index (`gininsert`, `gistinsert`): the pages an insert
    /// changes checked for conflicts in, a split's locks copied on.
    pub(crate) fn am_insert_versions(
        &self,
        table: &str,
        versions: &[(&Document, Option<&Document>, i64)],
    ) -> PgWireResult<()> {
        if versions.is_empty() {
            return Ok(());
        }
        // A table with no GIN or GiST index (most) needs no setting read.
        let shapes = self.am_shapes(table);
        if shapes.is_empty() {
            return Ok(());
        }
        let work_mem = self.kb_setting("work_mem", 4096);
        let pending_limit = self.kb_setting("gin_pending_list_limit", 4096);
        for shape in shapes {
            let oid = shape.oid();
            for (doc, _, ctid) in versions {
                if let AmShape::Gin(s) = &shape {
                    if !gin_admits(s, doc) {
                        continue;
                    }
                }
                let tid = *ctid as u64;
                let events: Vec<(bool, u32, u32)> = match &shape {
                    AmShape::Gin(s) => {
                        let ops = GinOps::of(s);
                        let keys = ops.row_keys(s, doc);
                        self.with_am_model(table, &shape, |m| match m {
                            Model::Gin(g) => g
                                .insert(
                                    &ops,
                                    tid,
                                    &keys,
                                    s.fastupdate,
                                    s.pending_limit_kb.unwrap_or(pending_limit),
                                    work_mem,
                                )
                                .into_iter()
                                .map(|e| match e {
                                    gin_index::Event::ConflictIn(b) => (true, b, 0),
                                    gin_index::Event::Split(a, b) => (false, a, b),
                                })
                                .collect(),
                            Model::Gist(_) => Vec::new(),
                        })
                    }
                    AmShape::Gist(s) => {
                        let key = gist_key(doc.get(&s.field));
                        self.with_am_model(table, &shape, |m| match m {
                            Model::Gist(g) => g
                                .insert(tid, key)
                                .into_iter()
                                .map(|e| match e {
                                    gist_index::Event::ConflictIn(b) => (true, b, 0),
                                    gist_index::Event::Split(a, b) => (false, a, b),
                                })
                                .collect(),
                            Model::Gin(_) => Vec::new(),
                        })
                    }
                };
                for (conflict, a, b) in events {
                    if conflict {
                        self.ssi_index_insert(oid, a)?;
                    } else {
                        self.ssi_page_split(oid, a, b);
                    }
                }
            }
        }
        Ok(())
    }

    /// `arraycontsel` of an array column's qual, over the column's element
    /// statistics when ANALYZE recorded them; `None` for another type's, or
    /// when the column's statistics are not modelled.
    fn array_op_selectivity(&self, pt: &crate::PlannerTable, q: &OpQual) -> Option<f64> {
        use crate::array_selfuncs::{arraycontsel, ArrayOp, ColumnStats};
        let col = pt.def.columns.iter().find(|c| c.field() == q.field)?;
        if !col.pg_type.ends_with("[]") {
            return None;
        }
        let Bson::Array(elems) = &q.value else {
            return None;
        };
        let has_null = elems.iter().any(|e| matches!(e, Bson::Null));
        let mut vals: Vec<Bson> = elems
            .iter()
            .filter(|e| !matches!(e, Bson::Null))
            .cloned()
            .collect();
        let stats = Self::array_column_stats(pt, &q.field)?;
        if matches!(stats, ColumnStats::None) {
            // Only how many elements are distinct matters, so one too wide
            // for ANALYZE to key is no obstacle.
            vals.sort_by(crate::compare_values);
            vals.dedup_by(|a, b| crate::compare_values(a, b) == std::cmp::Ordering::Equal);
            return arraycontsel_default(&q.op, vals.len(), has_null);
        }
        let keys = self.array_element_keys(col, &vals)?;
        Some(arraycontsel(ArrayOp::of(&q.op)?, &keys, has_null, &stats))
    }

    /// The residual of the SELECT reading `table` priced for the planner,
    /// with the GIN and GiST paths its quals open; `None` when there is no
    /// residual, or one this cannot price.
    pub(crate) fn am_plan(
        &self,
        table: &str,
        pt: &crate::PlannerTable,
        rel: &secantus_pgplan::costsize::Rel,
        filter_quals: &[(String, secantus_pgplan::costsize::Qual)],
        rows_before: f64,
    ) -> Option<AmPlan> {
        use secantus_pgplan::costsize;
        let hint = hint_for(table)?;
        let residual = hint.residual.clone()?;
        let quals = residual_quals(&residual)?;
        let column_type = |f: &str| {
            pt.def
                .columns
                .iter()
                .find(|c| c.field() == f)
                .map(|c| c.pg_type.clone())
        };
        let mut sels = Vec::with_capacity(quals.len());
        for q in &quals {
            let ty = column_type(&q.field)?;
            sels.push(if matches!(ty.as_str(), "point" | "box") {
                geo_selectivity(&ty, &q.op)?
            } else {
                self.array_op_selectivity(pt, q)?
            });
        }
        let selectivity: f64 = sels.iter().product();
        let rows = (rows_before * selectivity).round().max(1.0);
        // Every qual is a filter operator on every path; the index serves
        // its own besides.
        let mut all_quals: Vec<(String, costsize::Qual)> = filter_quals.to_vec();
        all_quals.extend(
            quals
                .iter()
                .map(|_| (String::new(), costsize::Qual::Filter(1.0))),
        );
        let mut paths = Vec::new();
        for shape in self.am_shapes(table) {
            let (field, served): (&str, Vec<usize>) = match &shape {
                // A partial index serves a scan only when the WHERE implies
                // its predicate (`predicate_implied_by`), which is not
                // modelled; nor is a multi-column index's scan: such a
                // scan keeps the relation lock.
                AmShape::Gin(s)
                    if s.predicate.is_some() || s.exprs.is_some() || s.cols.len() > 1 =>
                {
                    (&s.field, Vec::new())
                }
                AmShape::Gin(s) => (
                    &s.field,
                    // `jsonb_ops`' and `tsvector_ops`' scans are not
                    // modelled: such a scan keeps the relation lock.
                    quals
                        .iter()
                        .enumerate()
                        .filter(|(_, q)| {
                            !matches!(s.elem.as_str(), "jsonb" | "jsonb_path" | "tsvector")
                                && q.field == s.field
                                && gin_strategy(&q.op).is_some()
                        })
                        .map(|(i, _)| i)
                        .collect(),
                ),
                AmShape::Gist(s) => (
                    &s.field,
                    quals
                        .iter()
                        .enumerate()
                        .filter(|(_, q)| {
                            q.field == s.field && gist_query(s.opclass, &q.op, &q.value).is_some()
                        })
                        .map(|(i, _)| i)
                        .collect(),
                ),
            };
            let _ = field;
            if served.is_empty() {
                continue;
            }
            let sel: f64 = served.iter().map(|i| sels[*i]).product();
            let pages = self.with_am_model(table, &shape, |m| match m {
                Model::Gin(g) => g.pages(),
                Model::Gist(g) => g.pages(),
            });
            let (bitmap, index) = match &shape {
                AmShape::Gin(_) => {
                    let stats = self.with_am_model(table, &shape, |m| match m {
                        Model::Gin(g) => g.stats(),
                        Model::Gist(_) => gin_index::Stats::default(),
                    });
                    let mut counts = costsize::GinCounts::default();
                    let mut normal = false;
                    for i in &served {
                        let q = &quals[*i];
                        let n = match &q.value {
                            Bson::Array(a) => a.len(),
                            _ => 1,
                        };
                        match (q.op.as_str(), n) {
                            ("@>", 0) => counts.full_scan = true,
                            ("<@", _) => {
                                counts.exact_entries += n as f64 + 1.0;
                                counts.search_entries += n as f64 + 1.0;
                                normal = true;
                            }
                            (_, 0) => counts.void = true,
                            _ => {
                                counts.exact_entries += n as f64;
                                counts.search_entries += n as f64;
                                normal = true;
                            }
                        }
                    }
                    if normal {
                        counts.full_scan = false;
                    }
                    let gstats = costsize::GinStats {
                        pending_pages: f64::from(stats.n_pending_pages),
                        total_pages: f64::from(stats.n_total_pages),
                        entry_pages: f64::from(stats.n_entry_pages),
                        data_pages: f64::from(stats.n_data_pages),
                        entries: stats.n_entries as f64,
                    };
                    let (_, total) = costsize::gin_index_cost(
                        f64::from(pages),
                        rel.tuples,
                        gstats,
                        counts,
                        sel,
                        served.len(),
                    );
                    (
                        costsize::bitmap_heap_over(rel, total, sel, rows, &all_quals),
                        None,
                    )
                }
                AmShape::Gist(_) => {
                    let (startup, total) =
                        costsize::gist_index_cost(f64::from(pages), rel.tuples, sel, served.len());
                    let mut others: Vec<(String, costsize::Qual)> = filter_quals.to_vec();
                    others.extend(
                        (0..quals.len())
                            .filter(|i| !served.contains(i))
                            .map(|_| (String::new(), costsize::Qual::Filter(1.0))),
                    );
                    (
                        costsize::bitmap_heap_over(rel, total, sel, rows, &all_quals),
                        Some(costsize::index_scan_over(rel, startup, total, sel, &others)),
                    )
                }
            };
            paths.push(AmPath {
                shape,
                quals: served,
                bitmap,
                index,
            });
        }
        Some(AmPlan {
            quals,
            selectivity,
            paths,
            limit: hint.limit,
            residual: Some(residual),
        })
    }

    /// The SERIALIZABLE scan of `table` through `path`: the index pages
    /// its scan reads, locked; then each heap tuple the scan fetches,
    /// visible ones locked, in TID order a heap page at a time for a
    /// bitmap scan and in the index's order for a plain one -- each to the
    /// row that completes the LIMIT.
    pub(crate) fn ssi_am_scan(
        &self,
        table: &str,
        rel: i64,
        filter: &Document,
        plan: &AmPlan,
        path: &AmPath,
        bitmap: bool,
    ) -> PgWireResult<()> {
        let pid = self.backend_pid.load(std::sync::atomic::Ordering::Relaxed);
        let db = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.db().hash(&mut h);
            h.finish()
        };
        let oid = path.shape.oid();
        // The scan's pages, and the TIDs it returns in its order.
        let (pages, tids): (Vec<u32>, Vec<u64>) = match &path.shape {
            AmShape::Gin(s) => self.with_am_model(table, &path.shape, |m| {
                let Model::Gin(g) = m else {
                    return (Vec::new(), Vec::new());
                };
                gin_scan(g, &s.ops[0], &plan.quals, &path.quals)
            }),
            AmShape::Gist(s) => {
                let queries: Vec<Query> = path
                    .quals
                    .iter()
                    .filter_map(|i| {
                        let q = &plan.quals[*i];
                        gist_query(s.opclass, &q.op, &q.value)
                    })
                    .collect();
                let steps = self.with_am_model(table, &path.shape, |m| match m {
                    Model::Gist(g) => g.scan(s.opclass, &queries),
                    Model::Gin(_) => Vec::new(),
                });
                let mut pages = Vec::new();
                let mut tids = Vec::new();
                for st in steps {
                    match st {
                        gist_index::Step::Page(b) => pages.push(b),
                        gist_index::Step::Tuple(t) => tids.push(t),
                    }
                }
                if bitmap {
                    tids.sort_unstable();
                    tids.dedup();
                }
                (pages, tids)
            }
        };
        // The visible rows, by ctid: what each TID fetches.
        let rows = self
            .storage
            .find_matching(self.db(), table, &Document::new())
            .map_err(|e| Self::storage_err("could not read", e))?;
        let top_xmin = self.top_xmin();
        let mut visible: HashMap<u64, (Option<u64>, Document)> = HashMap::new();
        for b in &rows {
            let Ok(d) = crate::decode_doc(b) else {
                continue;
            };
            let Some(c) = crate::heap::ctid_of(&d) else {
                continue;
            };
            visible.insert(c as u64, (top_xmin(&d), d));
        }
        let empty = secantus_core::vars::Vars::new();
        let passes = |d: &Document| {
            secantus_core::query::matches(d, filter, &empty, None).unwrap_or(false)
                && plan.residual.as_ref().is_none_or(|r| {
                    secantus_pgplan::apply_row_expr(r, d).is_ok_and(|v| v == Bson::Boolean(true))
                })
        };
        // The TIDs fetched before the LIMIT has its rows.
        let mut fetched: Vec<u64> = Vec::new();
        let mut returned = 0usize;
        let want = plan.limit.unwrap_or(usize::MAX);
        if bitmap {
            let mut i = 0;
            while i < tids.len() && returned < want {
                let blk = tids[i] >> 16;
                while i < tids.len() && tids[i] >> 16 == blk {
                    fetched.push(tids[i]);
                    if visible.get(&tids[i]).is_some_and(|(_, d)| passes(d)) {
                        returned += 1;
                    }
                    i += 1;
                }
            }
        } else {
            for t in &tids {
                if returned >= want {
                    break;
                }
                fetched.push(*t);
                if visible.get(t).is_some_and(|(_, d)| passes(d)) {
                    returned += 1;
                }
            }
        }
        // A plain scan stops reading index pages where the LIMIT stopped
        // it; the pages up to the last TID fetched are the ones it read.
        let pages: Vec<u32> = if bitmap || plan.limit.is_none() {
            pages
        } else {
            self.with_am_model(table, &path.shape, |m| match (m, &path.shape) {
                (Model::Gist(g), AmShape::Gist(s)) => {
                    let queries: Vec<Query> = path
                        .quals
                        .iter()
                        .filter_map(|i| {
                            gist_query(s.opclass, &plan.quals[*i].op, &plan.quals[*i].value)
                        })
                        .collect();
                    let mut out = Vec::new();
                    let mut n = 0usize;
                    for st in g.scan(s.opclass, &queries) {
                        match st {
                            gist_index::Step::Page(b) => {
                                if n >= fetched.len() && !fetched.is_empty() {
                                    break;
                                }
                                out.push(b);
                            }
                            gist_index::Step::Tuple(_) => n += 1,
                        }
                    }
                    out
                }
                _ => pages.clone(),
            })
        };
        let fetched_set: std::collections::HashSet<u64> = fetched.iter().copied().collect();
        let examined = |c: i64, _: Option<&Document>| fetched_set.contains(&(c as u64));
        let locks: Vec<(i64, Option<u64>)> = fetched
            .iter()
            .filter_map(|t| visible.get(t).map(|(x, _)| (*t as i64, *x)))
            .collect();
        self.ssi(|s| {
            for b in &pages {
                s.lock_page(pid, db, oid, *b);
            }
            let any = !locks.is_empty() || s.has_versions(db, rel, &examined);
            s.scan_conflicts_out(pid, db, rel, &examined, any)?;
            for (ctid, xmin) in &locks {
                s.lock_tuple(pid, db, rel, *ctid, *xmin);
            }
            Ok(())
        })
        .map_err(crate::serializable::failure)
    }
}

/// A GIN bitmap scan for the quals at `served`: the pages it locks, and
/// the TIDs its bitmap holds, sorted (`ginNewScanKey`'s entries, each
/// qual's consistent function over them).
fn gin_scan(g: &Gin, ops: &ElemOps, quals: &[OpQual], served: &[usize]) -> (Vec<u32>, Vec<u64>) {
    let mut entries: Vec<gin_index::ScanEntry> = Vec::new();
    let add = |k: GinKey, entries: &mut Vec<gin_index::ScanEntry>| {
        if !entries.iter().any(|e| {
            e.key.cat == k.cat
                && (k.cat != gin_index::Cat::Norm || ops.cmp(0, &e.key.val, &k.val).is_eq())
        }) {
            entries.push(gin_index::ScanEntry { key: k });
        }
    };
    let mut result: Option<std::collections::BTreeSet<u64>> = None;
    let mut full: Vec<usize> = Vec::new();
    let mut normal = false;
    for i in served {
        let q = &quals[*i];
        let elems: Vec<Bson> = match &q.value {
            Bson::Array(a) => a.clone(),
            other => vec![other.clone()],
        };
        let keys: Vec<GinKey> = elems
            .iter()
            .map(|e| match e {
                Bson::Null => GinKey::cat(gin_index::Cat::NullKey),
                v => GinKey::norm(ops.key_datum(v)),
            })
            .collect();
        for k in &keys {
            add(k.clone(), &mut entries);
        }
        let tid_sets: Vec<std::collections::BTreeSet<u64>> = keys
            .iter()
            .map(|k| g.key_tids(ops, k).into_iter().collect())
            .collect();
        let has_null = keys.iter().any(|k| k.cat != gin_index::Cat::Norm);
        let set: std::collections::BTreeSet<u64> = match q.op.as_str() {
            "@>" if keys.is_empty() => {
                full.push(*i);
                continue;
            }
            "@>" if has_null => std::collections::BTreeSet::new(),
            "@>" => {
                normal = true;
                let mut it = tid_sets.into_iter();
                let first = it.next().unwrap_or_default();
                it.fold(first, |acc, s| acc.intersection(&s).copied().collect())
            }
            "&&" => {
                normal = true;
                tid_sets.into_iter().flatten().collect()
            }
            _ => {
                // `<@`: any key, or an empty array (`INCLUDE_EMPTY`).
                normal = true;
                let empty = GinKey::cat(gin_index::Cat::EmptyItem);
                add(empty.clone(), &mut entries);
                let mut s: std::collections::BTreeSet<u64> =
                    tid_sets.into_iter().flatten().collect();
                s.extend(g.key_tids(ops, &empty));
                s
            }
        };
        result = Some(match result {
            None => set,
            Some(r) => r.intersection(&set).copied().collect(),
        });
    }
    if !full.is_empty() && !normal {
        // `GIN_SEARCH_MODE_ALL` with no other key on the column: the hidden
        // `GIN_CAT_EMPTY_QUERY` entry scans every non-NULL item.
        add(GinKey::cat(gin_index::Cat::EmptyQuery), &mut entries);
        let mut all = std::collections::BTreeSet::new();
        for t in g.all_tids(ops) {
            all.insert(t);
        }
        result = Some(match result {
            None => all,
            Some(r) => r.intersection(&all).copied().collect(),
        });
    }
    let pages = g.scan_locks(ops, &entries);
    (pages, result.unwrap_or_default().into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Vec<String> {
        keys_of("jsonb", text)
    }

    fn keys_of(elem: &str, text: &str) -> Vec<String> {
        let ops = ElemOps::new(elem, -1, None);
        gin_keys(&ops, Some(&Bson::String(text.into())))
            .into_iter()
            .map(|k| match (k.cat, k.val) {
                (gin_index::Cat::Norm, Bson::String(s)) => s,
                (cat, _) => format!("{cat:?}"),
            })
            .collect()
    }

    /// `btree_gin`'s `time_ops` orders its keys by `time_cmp`, the
    /// microseconds since midnight, not by the text a `time` is held as.
    #[test]
    fn time_keys_order_by_time_cmp() {
        let ops = ElemOps::new("time", -1, None);
        let t = |s: &str| Bson::String(s.into());
        let cmp = |a: &str, b: &str| ops.cmp(0, &t(a), &t(b));
        assert_eq!(
            cmp("10:00:00.5", "10:00:00.25"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(cmp("09:59:59.999999", "10:00:00"), std::cmp::Ordering::Less);
        assert_eq!(cmp("24:00:00", "23:59:59"), std::cmp::Ordering::Greater);
        assert_eq!(ops.key_size(0, &t("12:00:00")), 16);
        assert_eq!(ops.tuple_size(8 + 2, &t("12:00:00")), 24);
    }

    /// `btree_gin`'s `timetz_ops` orders its keys by
    /// `timetz_cmp_internal`: the time in UTC, then the zone (in seconds
    /// west of Greenwich), never by the text a `timetz` is held as.
    #[test]
    fn timetz_keys_order_by_timetz_cmp_internal() {
        let ops = ElemOps::new("timetz", -1, None);
        let t = |s: &str| Bson::String(s.into());
        let cmp = |a: &str, b: &str| ops.cmp(0, &t(a), &t(b));
        use std::cmp::Ordering::*;
        // 10:00+05 is 05:00 UTC, before 06:00+00.
        assert_eq!(cmp("10:00:00+05", "06:00:00+00"), Less);
        // The same instant: the zone further west (larger) sorts after.
        assert_eq!(cmp("10:00:00+05", "05:00:00+00"), Less);
        assert_eq!(cmp("05:00:00+00", "05:00:00+00"), Equal);
        assert_eq!(cmp("10:00:00.5+00", "10:00:00.25+00"), Greater);
        // No wrap at midnight: 23:00-02 is 25:00 UTC, after 00:30+00, and
        // 00:00-01 is 01:00 UTC, before 23:30+00.
        assert_eq!(cmp("23:00:00-02", "00:30:00+00"), Greater);
        assert_eq!(cmp("00:00:00-01", "23:30:00+00"), Less);
        assert_eq!(ops.key_size(0, &t("12:00:00+01")), 24);
        assert_eq!(ops.tuple_size(8 + 2, &t("12:00:00+01")), 32);
    }

    /// `btree_gin`'s other opclasses: each compares its keys as its type's
    /// B-tree comparison does, not by the form a value is held in.
    #[test]
    fn btree_gin_keys_order_as_their_types_do() {
        use std::cmp::Ordering::*;
        let cmp = |elem: &str, a: &str, b: &str| {
            let ops = ElemOps::new(elem, -1, None);
            let key = |s: &str| ops.key_datum(&Bson::String(s.into()));
            ops.cmp(0, &key(a), &key(b))
        };
        // `network_cmp`: the family, the common prefix, the prefix length,
        // then the whole address.
        assert_eq!(cmp("inet", "9.0.0.0/8", "10.0.0.0/8"), Less);
        assert_eq!(cmp("inet", "10.1.0.0/16", "10.0.0.0/8"), Greater);
        assert_eq!(cmp("inet", "10.9.0.0/8", "10.1.0.0/16"), Less);
        assert_eq!(cmp("inet", "10.0.0.2/8", "10.0.0.1/8"), Greater);
        assert_eq!(cmp("inet", "10.0.0.1", "10.0.0.1/32"), Equal);
        assert_eq!(cmp("cidr", "255.0.0.0/8", "::/0"), Less);
        // `bitcmp`: the packed bytes, then the shorter first.
        assert_eq!(cmp("varbit", "1", "01"), Greater);
        assert_eq!(cmp("varbit", "10", "1000"), Less);
        assert_eq!(cmp("varbit", "100", "11"), Less);
        // `bpcharcmp` leaves out trailing blanks; `bttextcmp` does not.
        assert_eq!(cmp("bpchar", "ab  ", "ab"), Equal);
        assert_eq!(cmp("text", "ab  ", "ab"), Greater);
        // `btcharcmp` is unsigned.
        assert_eq!(cmp("\"char\"", "é", "z"), Greater);
        // `cash_cmp`, over the decimal a `money` is held as.
        let ops = ElemOps::new("money", -1, None);
        let m = |s: &str| ops.key_datum(&Bson::Decimal128(s.parse().unwrap()));
        assert_eq!(ops.cmp(0, &m("-9.00"), &m("10.00")), Less);
        assert_eq!(ops.cmp(0, &m("9.00"), &m("10.00")), Less);
        assert_eq!(m("1.50"), Bson::Int64(150));
    }

    /// The tuple a key makes (alone, and after a multi-column index's
    /// attnum), and the bytes a build's accumulator allocates for it:
    /// nothing for a by-value key.
    #[test]
    fn btree_gin_keys_take_their_types_sizes() {
        let sizes = |elem: &str, typmod: i32, v: Bson| {
            let ops = ElemOps::new(elem, typmod, None);
            let k = ops.key_datum(&v);
            (
                ops.key_size(0, &k),
                ops.tuple_size(8 + 2, &k),
                ops.datum_size(0, &k),
            )
        };
        let t = |s: &str| Bson::String(s.into());
        let uuid = "5d41402a-bc4b-2a76-b971-9d911017c592";
        assert_eq!(sizes("uuid", -1, t(uuid)), (24, 32, Some(16)));
        assert_eq!(sizes("name", -1, t("a")), (72, 80, Some(64)));
        assert_eq!(sizes("\"char\"", -1, t("a")), (16, 16, None));
        assert_eq!(sizes("inet", -1, t("10.0.0.1")), (16, 24, Some(10)));
        assert_eq!(sizes("inet", -1, t("::1")), (32, 32, Some(22)));
        assert_eq!(
            sizes("macaddr", -1, t("08:00:2b:01:02:03")),
            (16, 24, Some(6))
        );
        // 8 bytes, yet by reference.
        let mac8 = t("08:00:2b:01:02:03:04:05");
        assert_eq!(sizes("macaddr8", -1, mac8), (16, 24, Some(8)));
        assert_eq!(sizes("varbit", -1, t("101010101")), (16, 24, Some(10)));
        // `char(20)`: 20 data bytes whatever its text.
        assert_eq!(sizes("bpchar", 24, t("ab")), (32, 32, Some(24)));
        let money = Bson::Decimal128("1.50".parse().unwrap());
        assert_eq!(sizes("money", -1, money), (16, 24, None));
        assert_eq!(sizes("timetz", -1, t("12:00:00+01")), (24, 32, Some(12)));
    }

    /// A type spelled as the grammar spells it makes the same tuple as by
    /// its `pg_type` name.
    #[test]
    fn a_key_types_spellings_take_the_same_size() {
        for (spelling, name) in [
            ("smallint", "int2"),
            ("integer", "int4"),
            ("bigint", "int8"),
            ("real", "float4"),
            ("double precision", "float8"),
            ("boolean", "bool"),
            ("character varying", "varchar"),
            ("decimal", "numeric"),
            ("timestamp without time zone", "timestamp"),
            ("timestamp with time zone", "timestamptz"),
            ("time without time zone", "time"),
            ("time with time zone", "timetz"),
            ("bit varying", "varbit"),
        ] {
            let sizes = |elem: &str| {
                let ops = ElemOps::new(elem, -1, None);
                // Long enough for a varlena's 4-byte header, which is
                // aligned.
                let v = Bson::String("1".repeat(1200));
                (
                    ops.tuple_size(8, &v),
                    ops.tuple_size(10, &v),
                    ops.datum_size(0, &v),
                )
            };
            assert!(ElemOps::supported(spelling) && ElemOps::supported(name));
            assert_eq!(sizes(spelling), sizes(name), "{spelling}");
        }
        let int2 = ElemOps::new("smallint", -1, None);
        assert_eq!(int2.tuple_size(8 + 2, &Bson::Int32(1)), 16);
        assert_eq!(int2.datum_size(0, &Bson::Int32(1)), None);
    }

    /// `gin_extract_jsonb` through `ginExtractEntries`: object keys flagged
    /// as keys, values by their type, a string ELEMENT flagged as a key,
    /// sorted by their bytes and deduplicated.
    #[test]
    fn jsonb_ops_keys_are_gin_extract_jsonbs() {
        assert_eq!(keys(r#"{"k": 5}"#), ["\u{1}k", "\u{4}5"]);
        assert_eq!(
            keys(r#"["a", null, 1.50, true, "a", {"a": "a"}]"#),
            ["\u{1}a", "\u{2}", "\u{3}t", "\u{4}1.5", "\u{5}a"]
        );
        assert_eq!(keys(r#""s""#), ["\u{1}s"]);
        assert_eq!(keys("{}"), ["EmptyItem"]);
        let ops = ElemOps::new("jsonb", -1, None);
        assert_eq!(gin_keys(&ops, None)[0].cat, gin_index::Cat::NullItem);
    }

    fn path_keys(text: &str) -> Vec<i32> {
        let ops = ElemOps::new("jsonb_path", -1, None);
        gin_keys(&ops, Some(&Bson::String(text.into())))
            .into_iter()
            .map(|k| match k.val {
                Bson::Int32(i) => i,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// `gin_extract_jsonb_path` through `ginExtractEntries`: each leaf
    /// keyed by its path's hash, sorted as int4. The values are 15.19's
    /// `JsonbHashScalarValue` folds of `hashtext` / `hash_numeric`
    /// (e.g. `{"k": 5}` is rotl(hashtext('k')) # hash_numeric(5)).
    #[test]
    fn jsonb_path_ops_keys_are_path_hashes() {
        assert_eq!(path_keys(r#"{"k": 5}"#), [1323579723]);
        assert_eq!(
            path_keys(r#"{"a": [1, {"b": null}], "c": true}"#),
            [-825163222, -487677322, -142180987]
        );
        assert_eq!(path_keys(r#""s""#), [-1559524521]);
    }

    /// A string over 125 bytes is keyed by `hash_any` (15.19's
    /// `hashtext(repeat('ab', 70))` is `eff4a7ef`), the hashed flag set.
    #[test]
    fn a_long_jsonb_string_is_keyed_by_its_hash() {
        let text = format!(r#"{{"{}": 1}}"#, "ab".repeat(70));
        assert_eq!(keys(&text), ["\u{4}1", "\u{11}eff4a7ef"]);
    }

    /// `gin_extract_tsvector`: each lexeme a key, positions and weights
    /// dropped, in `tsCompareString`'s byte order; an empty vector an
    /// `EmptyItem`.
    #[test]
    fn tsvector_ops_keys_are_its_lexemes() {
        assert_eq!(
            keys_of("tsvector", "'w10':1 'w1':3A 'x2':2 'ab' 'a'"),
            ["a", "ab", "w1", "w10", "x2"]
        );
        assert_eq!(keys_of("tsvector", ""), ["EmptyItem"]);
    }
}
