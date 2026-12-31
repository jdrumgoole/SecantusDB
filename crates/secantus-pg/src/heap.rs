//! The system columns of a stored table -- `ctid`, `xmin`, `cmin`, `xmax`,
//! `cmax` -- kept as PostgreSQL keeps them (RP-069, decided by Joe on
//! 2026-10-22: persist the per-row state).
//!
//! Each row carries hidden fields ([`secantus_pgcatalog::SYSTEM_FIELDS`])
//! the writer stamps on it: the xid of the transaction that wrote this
//! version (`xmin`), the command within it (`cmin` / `cmax`, one field, as
//! PostgreSQL's one `t_cid` is), a live row's `xmax` of 0, and the tuple's
//! place in the heap PostgreSQL would have built (`ctid`).
//!
//! The heap is PostgreSQL's layout, computed rather than stored: 8 kB pages
//! with a 24-byte header, each tuple taking its MAXALIGNed length
//! (`heap_compute_data_size`: a 23-byte header plus null bitmap, then each
//! attribute at its type's alignment, a varlena of up to 126 bytes with a
//! one-byte header and no alignment) and a 4-byte line pointer. The pages,
//! the free space map and their rules are [`crate::heap_page`] and
//! [`crate::fsm`] (RP-193): a new tuple goes where `RelationGetBufferForTuple`
//! puts it, an UPDATE's new version on its old page while it fits there (a
//! heap-only tuple when no indexed field changed), a page is pruned when a
//! scan meets it short of space, and VACUUM removes what no snapshot can
//! see. Deleted rows reach the heap through the store's delete observer;
//! whether their deleter committed is settled from the store once it is
//! older than every snapshot still held. A TRUNCATE starts the heap again.
//! Each table's heap is kept in this process, keyed by the store and the
//! table's oid (which a rename keeps and a new table never reuses), and
//! derived from the rows' ctids when a process first touches the table --
//! so a restart loses the dead tuples, the free space map and the target
//! blocks, which PostgreSQL keeps (RP-193).
//!
//! What is not modelled: TOAST (a tuple over 2 kB has its largest values
//! moved out of line here, where PostgreSQL first compresses them).

use bson::{Bson, Document};
use pgwire::error::PgWireResult;
use secantus_pgcatalog::TableDef;

use crate::heap_page::{tid, untid, Heap, Lp, Page, LINE_POINTER, PAGE_SPACE};
use crate::PgHandler;

/// `TOAST_TUPLE_THRESHOLD`.
const TOAST_THRESHOLD: usize = 2032;
/// An out-of-line value's pointer (`TOAST_POINTER_SIZE`, short header).
const TOAST_POINTER: usize = 18;

fn maxalign(n: usize) -> usize {
    (n + 7) & !7
}

/// `typbyval`: a fixed-length type of 1, 2, 4 or 8 bytes is passed by
/// value (a 64-bit build's `pg_type`), as a one-column sort of it sorts
/// bare datums (`ExecInitSort`'s `datumSort`, RP-1033).
///
/// `macaddr8` is the one 8-byte type that is not (`typbyval` false).
pub(crate) fn type_byval(pg_type: &str) -> bool {
    pg_type != "macaddr8" && matches!(layout(pg_type).0, 1 | 2 | 4 | 8)
}

fn align(n: usize, a: char) -> usize {
    let w = match a {
        'c' => 1,
        's' => 2,
        'i' => 4,
        _ => 8,
    };
    n.div_ceil(w) * w
}

/// A type's `(typlen, typalign)`: a built-in's as `pg_type` records it, a
/// user enum's 4 / `i`, any other user type a varlena aligned `d`.
fn layout(pg_type: &str) -> (i64, char) {
    let t = pg_type.trim();
    if t.ends_with("[]") {
        return (-1, 'i');
    }
    thread_local! {
        /// A built-in type's layout by the name it was asked by: fixed
        /// facts of PostgreSQL's `pg_type`, asked for every column of every
        /// row written (RP-014). A name no built-in has is not kept -- a
        /// user enum's answer depends on the catalog.
        static BUILTIN: std::cell::RefCell<Vec<(String, (i64, char))>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    if let Some(hit) = BUILTIN.with(|b| {
        b.borrow()
            .iter()
            .find(|(name, _)| name == t)
            .map(|(_, l)| *l)
    }) {
        return hit;
    }
    let Some(oid) = secantus_pgplan::pgtypes::oid_of_name(t) else {
        return if secantus_pgplan::is_user_enum(t) {
            (4, 'i')
        } else {
            (-1, 'd')
        };
    };
    let len = crate::pg_type_facts::builtin(oid, "typlen")
        .and_then(|v| match v {
            Bson::Int32(i) => Some(i64::from(i)),
            Bson::Int64(i) => Some(i),
            _ => None,
        })
        .unwrap_or(-1);
    let al = crate::pg_type_facts::builtin(oid, "typalign")
        .and_then(|v| match v {
            Bson::String(s) => s.chars().next(),
            _ => None,
        })
        .unwrap_or('i');
    BUILTIN.with(|b| {
        let mut b = b.borrow_mut();
        // Bounded: the names a server's columns use are few.
        if b.len() < 256 {
            b.push((t.to_string(), (len, al)));
        }
    });
    (len, al)
}

/// A value's text, for a varlena's length.
fn text_of(v: &Bson) -> String {
    match v {
        Bson::String(s) => s.clone(),
        Bson::Decimal128(d) => d.to_string(),
        Bson::Double(f) => f.to_string(),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Boolean(b) => b.to_string(),
        Bson::Binary(b) => String::from_utf8_lossy(&b.bytes).into_owned(),
        other => other.to_string(),
    }
}

/// A `numeric`'s stored bytes after its varlena header: the 2-byte short
/// header and its base-10000 digits, leading and trailing zero groups gone.
fn numeric_bytes(text: &str) -> usize {
    let t = text.trim().trim_start_matches(['-', '+']);
    if !t
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_digit() || b == b'.')
    {
        return 2; // NaN, Infinity
    }
    let (int, frac) = t.split_once('.').unwrap_or((t, ""));
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    // Groups of four digits about the decimal point.
    let int_groups = int.len().div_ceil(4);
    let frac_groups = frac.len().div_ceil(4);
    let digits: Vec<char> = {
        let pad_int = (4 - int.len() % 4) % 4;
        let mut s: String = "0".repeat(pad_int);
        s.push_str(int);
        s.push_str(frac);
        s.push_str(&"0".repeat((4 - frac.len() % 4) % 4));
        s.chars().collect()
    };
    let mut groups: Vec<&[char]> = digits.chunks(4).collect();
    debug_assert_eq!(groups.len(), int_groups + frac_groups);
    while groups.first().is_some_and(|g| g.iter().all(|c| *c == '0')) {
        groups.remove(0);
    }
    while groups.last().is_some_and(|g| g.iter().all(|c| *c == '0')) {
        groups.pop();
    }
    2 + 2 * groups.len()
}

/// An array's datum size, its 4-byte header included (`construct_md_array`):
/// the header (`ARR_OVERHEAD_NONULLS`, or `ARR_OVERHEAD_WITHNULLS` with a
/// NULL element) and each element at its type's alignment -- a varlena
/// element with its 4-byte header, never packed. `None` for an element
/// type whose storage is not modelled (RP-254).
pub(crate) fn array_datum_len(elem: &str, typmod: i32, v: &Bson) -> Option<usize> {
    let Bson::Array(top) = v else {
        return None;
    };
    // Dimensions: as deep as the first elements nest.
    let mut ndim = 0usize;
    let mut probe: Option<&Vec<Bson>> = Some(top);
    while let Some(a) = probe {
        if a.is_empty() {
            break;
        }
        ndim += 1;
        probe = match &a[0] {
            Bson::Array(inner) => Some(inner),
            _ => None,
        };
    }
    let mut items: Vec<&Bson> = Vec::new();
    let mut stack: Vec<&Bson> = top.iter().rev().collect();
    while let Some(x) = stack.pop() {
        match x {
            Bson::Array(inner) => stack.extend(inner.iter().rev()),
            other => items.push(other),
        }
    }
    let has_nulls = items.iter().any(|x| matches!(x, Bson::Null));
    let overhead = if has_nulls {
        maxalign(16 + 8 * ndim + items.len().div_ceil(8))
    } else {
        maxalign(16 + 8 * ndim)
    };
    let (len, al) = layout(elem);
    let varlena = matches!(
        elem,
        "text"
            | "varchar"
            | "character varying"
            | "bpchar"
            | "character"
            | "bytea"
            | "bit"
            | "varbit"
            | "bit varying"
            | "inet"
            | "cidr"
            | "numeric"
            | "jsonb"
    );
    if len <= 0 && !varlena {
        return None;
    }
    let mut off = overhead;
    for x in items {
        if matches!(x, Bson::Null) {
            continue;
        }
        off += if len > 0 {
            len as usize
        } else {
            4 + varlena_data(elem, typmod, x)
        };
        // `construct_md_array` pads after each element, the last one too.
        off = align(off, al);
    }
    Some(off)
}

/// A `jsonb` datum's size, its 4-byte header included, as `convertToJsonb`
/// (`jsonb_util.c`) builds it from the stored text: each container padded
/// to an int boundary, then its header and one `JEntry` a child (an
/// object's keys, then its values in key order), then the children --
/// strings as their bytes, a `numeric` padded to an int boundary with its
/// own 4-byte header, `null` and booleans as nothing. A bare scalar is a
/// one-element raw-scalar array. `None` when the text is not JSON.
pub(crate) fn jsonb_datum_len(text: &str) -> Option<usize> {
    use secantus_pgplan::json::{parse, render_jsonb, Json};
    // The normalised form: keys sorted, a duplicate's last value kept.
    let v = parse(&render_jsonb(&parse(text).ok()?)).ok()?;
    fn pad(n: usize) -> usize {
        (n + 3) & !3
    }
    fn value(v: &Json, mut off: usize) -> usize {
        match v {
            Json::Null | Json::Bool(_) => off,
            Json::Str(s) => off + server_len(s),
            Json::Number(n) => pad(off) + 4 + numeric_bytes(n),
            Json::Array(items) => {
                off = pad(off) + 4 + 4 * items.len();
                for i in items {
                    off = value(i, off);
                }
                off
            }
            Json::Object(members) => {
                off = pad(off) + 4 + 8 * members.len();
                for (k, _) in members {
                    off += server_len(k);
                }
                for (_, m) in members {
                    off = value(m, off);
                }
                off
            }
        }
    }
    Some(match &v {
        Json::Array(_) | Json::Object(_) => value(&v, 4),
        scalar => value(&Json::Array(vec![scalar.clone()]), 4),
    })
}

/// The bytes a varlena value holds, header aside.
fn varlena_data(pg_type: &str, typmod: i32, v: &Bson) -> usize {
    if let Some(elem) = pg_type.strip_suffix("[]") {
        if let Some(n) = array_datum_len(elem, typmod, v) {
            return n - 4;
        }
    }
    match (pg_type, v) {
        (_, v) if secantus_pgplan::vector::is_vector(v) => {
            secantus_pgplan::vector::varlena_data(v).unwrap_or_default()
        }
        (_, Bson::Binary(b)) => b.bytes.len(),
        // Its plain digits: a Decimal128 spells 110 `1.1E+2`, and one too wide
        // for it is a document.
        ("numeric" | "decimal", v) => match secantus_pgplan::numeric::numeric_text(v) {
            Some(t) => secantus_pgplan::datum_size::numeric_size(&t) - 4,
            None => numeric_bytes(&text_of(v)),
        },
        ("jsonb", Bson::String(t)) => match jsonb_datum_len(t) {
            Some(n) => n - 4,
            None => server_len(t),
        },
        ("tsvector", Bson::String(t)) => {
            secantus_pgplan::datum_size::tsvector_size(t).unwrap_or_else(|| server_len(t))
        }
        // `inet_struct`: the family, the prefix length, and the address.
        ("inet" | "cidr", Bson::String(t)) => 2 + if t.contains(':') { 16 } else { 4 },
        // `VarBit`: the int32 bit count, then the bits packed.
        ("bit" | "varbit" | "bit varying", Bson::String(t)) => 4 + t.len().div_ceil(8),
        // A `char(n)` is stored padded to n characters.
        ("bpchar", v) => {
            let s = text_of(v);
            let n = usize::try_from(typmod - 4).unwrap_or(0);
            let chars = s.chars().count();
            server_len(&s) + n.saturating_sub(chars)
        }
        (_, Bson::Array(items)) => {
            // ARR_OVERHEAD for one dimension, then 4-byte-headed elements.
            24 + items
                .iter()
                .map(|i| align(4 + server_len(&text_of(i)), 'i'))
                .sum::<usize>()
        }
        (_, v) => server_len(&text_of(v)),
    }
}

/// A text's length in the server encoding's bytes, as the tuple holds it
/// (RP-064).
fn server_len(s: &str) -> usize {
    secantus_pgplan::server_encoding::bytes(s).len()
}

/// `compute_scalar_stats` of a vector column whose every value is wider than
/// it compares (`WIDTH_THRESHOLD`): the null fraction and average width.
/// `None` for any other column. A vector that TOAST moves out of its row on
/// its own is as wide as its pointer.
pub(crate) fn too_wide_vectors(
    c: &secantus_pgcatalog::Column,
    values: &[Option<&Bson>],
) -> Option<(f32, i32)> {
    if !secantus_pgplan::vector::is_vector_type(&c.pg_type) {
        return None;
    }
    let (mut wide, mut width) = (0usize, 0f64);
    for v in values.iter().flatten().filter(|v| ***v != Bson::Null) {
        let size = 4 + crate::extstats::width_only(v)
            .or_else(|| secantus_pgplan::vector::varlena_data(v))?;
        if size <= 1024 {
            return None;
        }
        wide += 1;
        width += if maxalign(24) + size > TOAST_THRESHOLD {
            TOAST_POINTER as f64
        } else {
            size as f64
        };
    }
    (wide > 0).then(|| {
        let nulls = (values.len() - wide) as f64 / values.len() as f64;
        (nulls as f32, (width / wide as f64) as i32)
    })
}

/// The length `heap_form_tuple` gives a row of `def`: header and null
/// bitmap, then each column in attnum order.
pub(crate) fn tuple_len(def: &TableDef, doc: &Document) -> usize {
    // Every attnum counts toward the bitmap, a dropped column's (NULL) too.
    let natts = def
        .columns
        .iter()
        .enumerate()
        .map(|(i, _)| def.attnum(i) as usize)
        .max()
        .unwrap_or(0);
    let has_dropped = natts > def.columns.len();
    let values: Vec<(&secantus_pgcatalog::Column, Option<&Bson>)> = def
        .columns
        .iter()
        .map(|c| {
            let v = doc.get(c.field()).filter(|v| !matches!(v, Bson::Null));
            (c, v)
        })
        .collect();
    let has_nulls = has_dropped || values.iter().any(|(_, v)| v.is_none());
    let bitmap = if has_nulls { natts.div_ceil(8) } else { 0 };
    let hoff = maxalign(23 + bitmap);
    let (off, mut varlenas) = data_layout(&values);
    let mut total = hoff + off;
    // TOAST: the largest values go out of line until the tuple fits.
    varlenas.sort_unstable_by(|a, b| b.cmp(a));
    for v in varlenas {
        if total <= TOAST_THRESHOLD {
            break;
        }
        total = total - v + TOAST_POINTER;
    }
    maxalign(total)
}

/// `heap_compute_data_size` over `values` in order, a NULL taking no
/// space: the data's length, and each 4-byte-headed varlena's size (the
/// candidates TOAST moves out of line).
fn data_layout(values: &[(&secantus_pgcatalog::Column, Option<&Bson>)]) -> (usize, Vec<usize>) {
    let mut varlenas: Vec<usize> = Vec::new();
    let mut off = 0usize;
    for (c, v) in values {
        let Some(v) = v else {
            continue;
        };
        let (len, al) = layout(&c.pg_type);
        if len > 0 {
            off = align(off, al) + len as usize;
        } else if len == -2 {
            off += text_of(v).len() + 1;
        } else {
            let data = varlena_data(&c.pg_type, c.typmod, v);
            if data < 127 {
                off += 1 + data;
            } else {
                off = align(off, al) + 4 + data;
                varlenas.push(4 + data);
            }
        }
    }
    (off, varlenas)
}

/// The `t_len` `heap_form_minimal_tuple` gives the stored fields `fields`
/// of a row of `def`, in that order (a scan's projected target list, as a
/// Hash node stores it, RP-386): `SizeofMinimalTupleHeader` and a null
/// bitmap, MAXALIGNed, then the data, unpadded. `None` for a row the heap
/// stores toasted, whose projected datums this does not model, or a field
/// `def` does not have.
pub(crate) fn minimal_tuple_len(
    def: &TableDef,
    doc: &Document,
    fields: &[String],
) -> Option<usize> {
    minimal_tuple_len_with(def, doc, fields, &[])
}

/// [`minimal_tuple_len`] of a row no table stored as one -- a join's,
/// projected -- so with no check of whether a table would toast it: each
/// datum is laid out whole. `fields` are followed by computed columns,
/// each a column of its own type read from the row by its field: a
/// join's Sort tuple, whose expression key the join's projection computes
/// after the columns it names (`prepare_sort_from_pathkeys`). `None` for
/// a field `def` does not have.
pub(crate) fn minimal_tuple_len_projected(
    def: &TableDef,
    doc: &Document,
    fields: &[String],
    computed: &[(secantus_pgcatalog::Column, String)],
) -> Option<usize> {
    let mut values: Vec<(&secantus_pgcatalog::Column, Option<&Bson>)> = fields
        .iter()
        .map(|f| {
            let c = def.columns.iter().find(|c| c.field() == *f)?;
            Some((c, doc.get(f).filter(|v| !matches!(v, Bson::Null))))
        })
        .collect::<Option<_>>()?;
    values.extend(
        computed
            .iter()
            .map(|(c, f)| (c, doc.get(f.as_str()).filter(|v| !matches!(v, Bson::Null)))),
    );
    let bitmap = if values.iter().any(|(_, v)| v.is_none()) {
        values.len().div_ceil(8)
    } else {
        0
    };
    let (off, _) = data_layout(&values);
    Some(maxalign(15 + bitmap) + off)
}

/// [`minimal_tuple_len`] of `fields` followed by computed columns, each
/// of a type and value of its own: a Sort's input, whose sort key an
/// expression computes into a column of the scan's target list after the
/// columns it reads (`prepare_sort_from_pathkeys`, RP-1033).
pub(crate) fn minimal_tuple_len_with(
    def: &TableDef,
    doc: &Document,
    fields: &[String],
    computed: &[(secantus_pgcatalog::Column, Option<Bson>)],
) -> Option<usize> {
    let all: Vec<(&secantus_pgcatalog::Column, Option<&Bson>)> = def
        .columns
        .iter()
        .map(|c| (c, doc.get(c.field()).filter(|v| !matches!(v, Bson::Null))))
        .collect();
    let (whole, _) = data_layout(&all);
    if maxalign(23 + def.columns.len().div_ceil(8)) + whole > TOAST_THRESHOLD {
        return None;
    }
    let mut values: Vec<(&secantus_pgcatalog::Column, Option<&Bson>)> = fields
        .iter()
        .map(|f| {
            let c = def.columns.iter().find(|c| c.field() == *f)?;
            Some((c, doc.get(f).filter(|v| !matches!(v, Bson::Null))))
        })
        .collect::<Option<_>>()?;
    values.extend(
        computed
            .iter()
            .map(|(c, v)| (c, v.as_ref().filter(|v| !matches!(v, Bson::Null)))),
    );
    let has_nulls = values.iter().any(|(_, v)| v.is_none());
    // `SizeofMinimalTupleHeader`: `offsetof(MinimalTupleData, t_bits)`.
    let bitmap = if has_nulls {
        values.len().div_ceil(8)
    } else {
        0
    };
    let (off, _) = data_layout(&values);
    Some(maxalign(15 + bitmap) + off)
}

/// A column's type as a tuple lays it out: its name and typmod, and its
/// `(typlen, typalign)`, looked up once.
#[derive(Debug, Clone)]
pub(crate) struct Laid {
    pub(crate) pg_type: String,
    typmod: i32,
    len: i64,
    align: char,
}

impl Laid {
    pub(crate) fn of(pg_type: &str, typmod: i32) -> Self {
        let (len, align) = layout(pg_type);
        Laid {
            pg_type: pg_type.to_string(),
            typmod,
            len,
            align,
        }
    }

    /// Where a value of this type ends in a tuple's data, what comes before
    /// it ending at `off` (`heap_compute_data_size`): a fixed-length one
    /// and a varlena too long for the 1-byte header aligned as the type
    /// is, a short varlena packed unaligned.
    pub(crate) fn end(&self, off: usize, v: &Bson) -> usize {
        if self.len > 0 {
            align(off, self.align) + self.len as usize
        } else if self.len == -2 {
            off + text_of(v).len() + 1
        } else {
            self.varlena_end(off, varlena_data(&self.pg_type, self.typmod, v))
        }
    }

    /// [`Laid::end`] of a varlena of `data` bytes, its header aside.
    fn varlena_end(&self, off: usize, data: usize) -> usize {
        if data < 127 {
            off + 1 + data
        } else {
            align(off, self.align) + 4 + data
        }
    }

    /// The bytes `datumCopy` allocates for a value of this type, a varlena
    /// with its 4-byte header; `None` for one passed by value.
    pub(crate) fn by_reference_size(&self, v: &Bson) -> Option<usize> {
        if type_byval(&self.pg_type) {
            None
        } else if self.len > 0 {
            Some(self.len as usize)
        } else {
            Some(4 + varlena_data(&self.pg_type, self.typmod, v))
        }
    }
}

/// The length `index_form_tuple` gives an index tuple of these
/// attributes, `types` each one's layout (`None` for an expression's,
/// sized by its value): an 8-byte header, 16 with a null bitmap, then each
/// attribute aligned as its type is.
pub(crate) fn index_tuple_len(types: &[Option<Laid>], values: &[Bson]) -> usize {
    let has_nulls = values.iter().any(|v| matches!(v, Bson::Null));
    let hoff = if has_nulls { maxalign(8 + 4) } else { 8 };
    let mut off = 0usize;
    for (t, v) in types.iter().zip(values) {
        if matches!(v, Bson::Null) {
            continue;
        }
        let guessed;
        let l = match t {
            Some(l) => l,
            None => {
                guessed = Laid::of(value_type(v), -1);
                &guessed
            }
        };
        off = l.end(off, v);
    }
    maxalign(hoff + off)
}

/// The type an expression's stored value has, for its index tuple's size.
fn value_type(v: &Bson) -> &'static str {
    match v {
        Bson::Int32(_) => "int4",
        Bson::Int64(_) => "int8",
        Bson::Double(_) => "float8",
        Bson::Boolean(_) => "bool",
        Bson::DateTime(_) => "timestamptz",
        _ => "text",
    }
}

/// How many command ids a statement other than a row write consumes in
/// PostgreSQL 15.19, measured inside a transaction block: the catalog
/// changes a DDL statement makes advance the command counter as many times
/// as its steps do. A statement this table does not list counts one, and
/// one that counts its own steps (`counts_its_steps`) none here.
fn ddl_command_ids(stmt: &secantus_pgplan::Statement) -> u32 {
    use secantus_pgplan::Statement as S;
    match stmt {
        S::Select(_)
        | S::SelectConstant(_)
        | S::ValuesConstant(_)
        | S::Aggregate(_)
        | S::SetOp(_)
        | S::JoinRows(_)
        | S::CteScan(_)
        | S::Set { .. }
        | S::SetLocal { .. }
        | S::SetDefault { .. }
        | S::Reset(_)
        | S::SetTransaction(_)
        | S::SetSessionCharacteristics(_)
        | S::SetConstraints { .. }
        | S::Show { .. }
        | S::DeclareCursor { .. }
        | S::Fetch { .. }
        | S::CloseCursor(_)
        | S::SqlPrepare { .. }
        | S::Deallocate(_)
        | S::DeallocateAll
        | S::Discard(_)
        | S::Notify { .. }
        | S::Listen(_)
        | S::Unlisten(_)
        | S::LockTable { .. }
        | S::CopyTo(_)
        | S::Transaction(_) => 0,
        // What these run counts for itself.
        S::Explain { .. } | S::SqlExecute { .. } | S::Call { .. } | S::Do { .. } => 0,
        // VACUUM and ANALYZE count each relation's (`PgHandler::vacuum`).
        S::Maintenance { command, .. }
            if matches!(command.as_str(), "CHECKPOINT" | "VACUUM" | "ANALYZE") =>
        {
            0
        }
        _ if counts_its_steps(stmt) => 0,
        _ => 1,
    }
}

/// The statements whose catalog changes move the command counter where
/// they are made (`command_counter.rs`), and so need no count here: only
/// the increment that ends them.
pub(crate) fn counts_its_steps(stmt: &secantus_pgplan::Statement) -> bool {
    use secantus_pgplan::Statement as S;
    matches!(
        stmt,
        S::CreateTable(..)
            | S::CreateTableAs { .. }
            | S::CreateSequence { .. }
            | S::CreateIndex(_)
            | S::Truncate { .. }
            | S::DropTable(_)
            | S::DropView { .. }
            | S::DropMatView { .. }
            | S::DropSequence { .. }
            | S::DropIndex { .. }
            | S::AlterTable { .. }
            | S::CreateView(_)
            | S::RefreshMatView {
                concurrent: false,
                ..
            }
    )
}

/// A row a DELETE removed, as the store's delete path reported it: its
/// table, place, `_id` and tuple length (or the row, when the length needs
/// a definition the statement did not name).
struct Deleted {
    table: String,
    ctid: i64,
    id: Bson,
    len: Option<u32>,
    row: Option<Document>,
    /// The row, kept while a serializable transaction runs here: SSI
    /// tracks the version for other transactions' conflicts out.
    ssi: Option<Document>,
}

thread_local! {
    /// What this thread's deletes removed since the statement began.
    static DELETED: std::cell::RefCell<Vec<Deleted>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The definitions a delete's length is computed by, the statement's
    /// own table's among them.
    static DELETE_DEFS: std::cell::RefCell<std::collections::HashMap<String, TableDef>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Nonzero while a table's rows are replaced wholesale (a rewrite, a
    /// TRUNCATE): those removals are the old heap's, not dead tuples.
    static DELETES_SUPPRESSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The store's delete observer (installed once per thread).
fn observe_delete(_db: &str, coll: &str, blob: &[u8]) {
    if coll.starts_with("__") || DELETES_SUPPRESSED.with(std::cell::Cell::get) > 0 {
        return;
    }
    let Ok(doc) = crate::decode_doc(blob) else {
        return;
    };
    let Some(ctid) = ctid_of(&doc) else {
        return;
    };
    let id = crate::row_id(&doc);
    let def = DELETE_DEFS.with(|d| d.borrow().get(coll).cloned());
    let ssi = crate::serializable::SSI_CAPTURE
        .with(std::cell::Cell::get)
        .then(|| doc.clone());
    let (len, row) = match def {
        Some(def) if !crate::partition::is_partitioned(&def) => {
            (Some(tuple_len(&def, &doc) as u32), None)
        }
        _ => (None, Some(doc)),
    };
    DELETED.with(|d| {
        d.borrow_mut().push(Deleted {
            table: coll.to_string(),
            ctid,
            id,
            len,
            row,
            ssi,
        })
    });
}

/// Run `f` with the deletes it makes not taken as dead tuples.
pub(crate) fn without_dead_tuples<T>(f: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            DELETES_SUPPRESSED.with(|c| c.set(c.get() - 1));
        }
    }
    DELETES_SUPPRESSED.with(|c| c.set(c.get() + 1));
    let _restore = Restore;
    f()
}

type Heaps = std::collections::HashMap<(usize, String), Heap>;

fn heaps() -> &'static std::sync::Mutex<Heaps> {
    static HEAPS: std::sync::OnceLock<std::sync::Mutex<Heaps>> = std::sync::OnceLock::new();
    HEAPS.get_or_init(Default::default)
}

/// The heaps this process has had: what is saved of one is not the table's
/// from then on, but what it was at the last checkpoint.
fn touched() -> std::sync::MutexGuard<'static, std::collections::HashSet<(usize, String)>> {
    static TOUCHED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(usize, String)>>,
    > = std::sync::OnceLock::new();
    TOUCHED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A store is opened: one closed before at the same address left its heaps.
pub(crate) fn forget_store(store: usize) {
    touched().retain(|(s, _)| *s != store);
    heaps()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(s, _), _| *s != store);
}

/// The xids still running, and the removal horizon (`GlobalVisState`): no
/// tuple a transaction from it on deleted may be removed yet.
fn visibility() -> (std::collections::HashSet<u64>, u64) {
    let running: std::collections::HashSet<u64> =
        crate::xids::running().into_iter().map(|(_, x)| x).collect();
    (running, crate::xids::horizon())
}

/// Forget backend `pid`'s target blocks (its session ended).
pub(crate) fn forget_backend(pid: i32) {
    for heap in heaps()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values_mut()
    {
        heap.targets.remove(&pid);
    }
}

impl PgHandler {
    /// A heap's key: its store, then its database and table oid (each
    /// database draws its oids from a counter of its own, so an oid alone
    /// names a table in every database at once -- RP-233).
    fn heap_key(&self, table: &str) -> (usize, String) {
        (
            std::sync::Arc::as_ptr(&self.storage) as usize,
            format!(
                "heap:{}:{}",
                self.db(),
                self.relation_oid(table).unwrap_or(0)
            ),
        )
    }

    /// A table's heap as its stored rows show it, what a process knows when
    /// it first touches a table: each live tuple's length on its block, the
    /// line pointers up to the highest offset in use -- one between them
    /// that no row holds being dead -- and whether the places follow the
    /// stored order. (After a restart, then, a dead tuple's space is free,
    /// its line pointer not, and the free space map is empty.)
    /// On the first touch, a saved heap may be the table's as it is.
    fn derive_heap(&self, table: &str, first_touch: bool) -> PgWireResult<Heap> {
        // A heap a checkpoint wrote, made true to the rows (RP-193).
        if let Some((saved, current)) = self.saved_heap(table) {
            if current && first_touch {
                return Ok(saved);
            }
            let rows = self.heap_row_places(table)?;
            let mut heap = crate::heap_store::reconcile(saved, &rows);
            heap.dirty = true;
            return Ok(heap);
        }
        let mut heap = Heap::default();
        let mut last = -1;
        let mut held: std::collections::HashMap<u32, Vec<u16>> = Default::default();
        for (block, off, len) in self.heap_row_places(table)? {
            let ctid = tid(block, off);
            heap.disordered |= ctid < last;
            last = ctid;
            if heap.pages.len() <= block as usize {
                heap.pages.resize(block as usize + 1, Page::default());
            }
            let page = &mut heap.pages[block as usize];
            page.free += len;
            page.nlp = page.nlp.max(off);
            held.entry(block).or_default().push(off);
        }
        for (b, page) in heap.pages.iter_mut().enumerate() {
            let used = page.free;
            page.free = PAGE_SPACE.saturating_sub(used + u32::from(page.nlp) * LINE_POINTER);
            let have = held.remove(&(b as u32)).unwrap_or_default();
            for off in 1..=page.nlp {
                if !have.contains(&off) {
                    page.lps.insert(off, Lp::Dead);
                }
            }
        }
        Ok(heap)
    }

    /// `BLCKSZ * (100 - fillfactor) / 100`: the bytes an INSERT leaves free
    /// on a page of `table`.
    fn heap_reserve(&self, table: &str) -> u32 {
        let ff = self
            .reloption(table, "fillfactor")
            .and_then(|n| n.trim().parse::<u32>().ok())
            .unwrap_or(100)
            .clamp(10, 100);
        8192 * (100 - ff) / 100
    }

    /// A table's storage parameter, as `WITH (...)` set it.
    pub(crate) fn reloption(&self, table: &str, name: &str) -> Option<String> {
        let def = self.lookup_ref(table)?;
        let opts = def.extra.get_array("reloptions").ok()?;
        opts.iter().find_map(|v| {
            let (k, val) = v.as_str()?.split_once('=')?;
            (k.trim() == name).then(|| val.trim().to_string())
        })
    }

    /// Work on `table`'s heap. The heap is not transactional in PostgreSQL
    /// -- a rolled-back row's place stays taken, an aborted tuple still on
    /// its page, and ROLLBACK TO leaves it so too -- so it is kept outside
    /// any transaction: in this process, per store and table, never
    /// committed to the store (a commit there would be another session's
    /// commit to a REPEATABLE READ snapshot). One writer at a time, as a
    /// page's buffer lock makes it.
    pub(crate) fn with_heap<T>(
        &self,
        table: &str,
        f: impl FnOnce(&mut Heap) -> T,
    ) -> PgWireResult<T> {
        self.heap_access(table, true, f)
    }

    /// [`Self::with_heap`] for a look that changes nothing: the heap is not
    /// marked for the next checkpoint.
    pub(crate) fn with_heap_read<T>(
        &self,
        table: &str,
        f: impl FnOnce(&mut Heap) -> T,
    ) -> PgWireResult<T> {
        self.heap_access(table, false, f)
    }

    fn heap_access<T>(
        &self,
        table: &str,
        writes: bool,
        f: impl FnOnce(&mut Heap) -> T,
    ) -> PgWireResult<T> {
        let key = self.heap_key(table);
        let reserve = self.heap_reserve(table);
        let known = heaps()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key);
        // Read before the lock is taken: deriving reads the store.
        let derived = if known {
            None
        } else {
            let first = !touched().contains(&key);
            let derived = self.derive_heap(table, first)?;
            touched().insert(key.clone());
            Some(derived)
        };
        // The running xids alone: the removal horizon `visibility` also
        // takes is not needed to forget ended inserts. Few run at once, so a
        // list serves as well as a set.
        let running: Vec<u64> = crate::xids::running().into_iter().map(|(_, x)| x).collect();
        let mut all = heaps().lock().unwrap_or_else(|e| e.into_inner());
        let heap = all
            .entry(key)
            .or_insert_with(|| derived.unwrap_or_default());
        heap.reserve = reserve;
        heap.forget_ended(&|x| running.contains(&x));
        heap.dirty |= writes;
        Ok(f(heap))
    }

    /// A new relation file (a TRUNCATE): an empty heap and free space map.
    pub(crate) fn reset_heap(&self, table: &str) -> PgWireResult<()> {
        self.with_heap(table, |h| *h = Heap::default())
    }

    /// Must a sequential scan of `table` sort its stored rows by ctid to
    /// read them in heap order? Only once a tuple has moved (see `Heap`). A
    /// partitioned table's rows are in its leaves' heaps, each with places
    /// of its own, so a ctid does not order them across leaves.
    pub(crate) fn heap_scan_disordered(&self, table: &str) -> bool {
        if !self.has_heap(table) {
            return false;
        }
        self.with_heap_read(table, |h| h.disordered)
            .unwrap_or(false)
    }

    /// Does `table`'s heap hold a HOT chain?
    pub(crate) fn heap_has_hot(&self, table: &str) -> bool {
        self.has_heap(table) && self.with_heap_read(table, |h| h.has_hot()).unwrap_or(false)
    }

    /// The HOT chain root of each of `ctids` (`Heap::hot_root`).
    pub(crate) fn hot_roots(&self, table: &str, ctids: &[i64]) -> PgWireResult<Vec<i64>> {
        self.with_heap_read(table, |h| ctids.iter().map(|c| h.hot_root(*c)).collect())
    }

    /// A stored table with a heap of its own (not a catalog, a view or a
    /// partitioned parent).
    pub(crate) fn has_heap(&self, table: &str) -> bool {
        if table.starts_with("__") || Self::virtual_table(table).is_some() {
            return false;
        }
        matches!(self.lookup(table), Some(def) if !crate::partition::is_partitioned(&def))
    }

    fn pid(&self) -> i32 {
        self.backend_pid.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The writing transaction's xid8 (assigned now, as PostgreSQL assigns
    /// it at the first write) and the command's id.
    /// Whether `row` is a version the running command wrote: its xmin is
    /// this transaction's xid and its cmin this command's.
    pub(crate) fn written_by_this_command(&self, row: &Document) -> bool {
        let (xid, cid) = self.writer();
        let field = |k: &str| match row.get(k) {
            Some(Bson::Int64(v)) => Some(*v),
            Some(Bson::Int32(v)) => Some(i64::from(*v)),
            _ => None,
        };
        field("__sys_xmin") == Some((xid & 0xFFFF_FFFF) as i64) && field("__sys_cid") == Some(cid)
    }

    pub(crate) fn writer(&self) -> (u64, i64) {
        let pid = self.pid();
        // The xid as the planner's hook (`xids::answer`) assigns it.
        let (xid, cid) = crate::xids::writer(&self.storage, pid);
        let xid = xid.unwrap_or(u64::from(crate::xids::FROZEN_XID));
        (xid, i64::from(cid))
    }

    /// The heap a row of `table` lives in: a partitioned table's rows are
    /// in their leaf partition's, each partition being a relation of its
    /// own in PostgreSQL.
    fn heap_of(&self, table: &str, def: &TableDef, row: &Document) -> PgWireResult<String> {
        if crate::partition::is_partitioned(def) {
            if let Some(leaf) = self.leaf_for(def, row)? {
                return Ok(leaf);
            }
        }
        Ok(table.to_string())
    }

    /// The fields an index of `table` reads -- its keys, an expression's
    /// columns, a partial index's predicate -- which an UPDATE must leave
    /// unchanged to be HOT (`INDEX_ATTR_BITMAP_ALL`).
    fn indexed_fields(&self, table: &str, def: &TableDef) -> Vec<String> {
        let Ok(indexes) = self.storage.list_indexes(self.db(), table) else {
            return Vec::new();
        };
        let mut out: Vec<String> = Vec::new();
        let mut add = |f: &str| {
            if !out.iter().any(|o| o == f) {
                out.push(f.to_string());
            }
        };
        for ix in &indexes {
            if let Ok(key) = ix.get_document("key") {
                for (f, _) in key {
                    add(f);
                }
            }
            if let Ok(partial) = ix.get_document("partialFilterExpression") {
                let mut stack = vec![Bson::Document(partial.clone())];
                while let Some(v) = stack.pop() {
                    match v {
                        Bson::Document(d) => {
                            for (k, v) in d {
                                if !k.starts_with('$') {
                                    add(&k);
                                }
                                stack.push(v);
                            }
                        }
                        Bson::Array(a) => stack.extend(a),
                        _ => {}
                    }
                }
            }
            // A predicate kept as SQL (RP-236) reads the columns it names.
            let predicate_sql = ix.get_str("sqlPredicate").ok().or_else(|| {
                ix.get_document("options")
                    .ok()
                    .and_then(|o| o.get_str("sqlPredicate").ok())
            });
            if let Some(sql) = predicate_sql {
                for c in &def.columns {
                    if sql
                        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                        .any(|w| w.eq_ignore_ascii_case(&c.name))
                    {
                        add(&c.field());
                    }
                }
            }
            if let Some((exprs, _)) = Self::index_expressions(ix) {
                for c in &def.columns {
                    let named = exprs.iter().any(|e| {
                        e.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                            .any(|w| w.eq_ignore_ascii_case(&c.name))
                    });
                    if named {
                        add(&c.field());
                    }
                }
            }
        }
        out
    }

    /// Stamp new rows of `table`: this transaction's xid and command, and
    /// each tuple's place, as `RelationGetBufferForTuple` finds it.
    pub(crate) fn stamp_inserted(
        &self,
        table: &str,
        def: &TableDef,
        rows: &mut [Document],
    ) -> PgWireResult<()> {
        // The rows are moved in and back, not copied (RP-014). Every caller
        // drops them on an error, so what an error leaves in them is unseen.
        let mut versions: Vec<(Option<Document>, Document)> =
            rows.iter_mut().map(|r| (None, std::mem::take(r))).collect();
        let out = self.stamp_versions(table, def, &mut versions);
        for (r, (_, v)) in rows.iter_mut().zip(versions) {
            *r = v;
        }
        out
    }

    /// Stamp new versions of updated rows: `(old row, new row)` each, the
    /// old row as it was stored (its place, its values).
    pub(crate) fn stamp_updated(
        &self,
        table: &str,
        def: &TableDef,
        rows: &mut [(Option<Document>, Document)],
    ) -> PgWireResult<()> {
        self.stamp_versions(table, def, rows)
    }

    /// Stamp row versions: `(old row, row)`. A new row (no old one) goes
    /// where an INSERT's would; a new version of an updated one on its old
    /// page while it fits, as a heap-only tuple when no indexed field
    /// changed.
    fn stamp_versions(
        &self,
        table: &str,
        def: &TableDef,
        rows: &mut [(Option<Document>, Document)],
    ) -> PgWireResult<()> {
        if rows.is_empty() || table.starts_with("__") {
            return Ok(());
        }
        let (xid, cid) = self.writer();
        let pid = self.pid();
        let indexed = if rows.iter().any(|(old, _)| old.is_some()) {
            self.indexed_fields(table, def)
        } else {
            Vec::new()
        };
        // By heap, in the rows' order within each.
        let mut heaps: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, (_, r)) in rows.iter().enumerate() {
            let h = self.heap_of(table, def, r)?;
            match heaps.iter_mut().find(|(n, _)| *n == h) {
                Some((_, v)) => v.push(i),
                None => heaps.push((h, vec![i])),
            }
        }
        for (heap_table, idx) in heaps {
            struct Version {
                old: Option<(Option<i64>, u32, bool, Bson)>,
                len: u32,
            }
            let versions: Vec<Version> = idx
                .iter()
                .map(|i| {
                    let (old, new) = &rows[*i];
                    let len = tuple_len(def, new) as u32;
                    let old = old.as_ref().map(|o| {
                        let hot = indexed.iter().all(|f| o.get(f) == new.get(f));
                        (ctid_of(o), tuple_len(def, o) as u32, hot, crate::row_id(o))
                    });
                    Version { old, len }
                })
                .collect();
            // The UPDATE's scan read the old rows' pages first.
            let pages: Vec<i64> = versions
                .iter()
                .filter_map(|v| v.old.as_ref().and_then(|o| o.0))
                .collect();
            if !pages.is_empty() {
                self.prune_pages(&heap_table, Some(&pages))?;
            }
            // What each version is, for the statistics (RP-070): an
            // insert, or an update -- heap-only when it stayed on its page
            // with no indexed field changed.
            let olds: Vec<Option<(Option<i64>, bool)>> = versions
                .iter()
                .map(|v| v.old.as_ref().map(|o| (o.0, o.2)))
                .collect();
            // The partition a row is routed into is opened with ROW
            // EXCLUSIVE as the first row reaches it (`ExecInitPartitionInfo`;
            // RP-1459): the statement named only its parent.
            if heap_table != table {
                self.lock_reached_relation(&heap_table, crate::table_locks::ROW_EXCLUSIVE)?;
            }
            // SSI's check of each write, before it is made: an insert
            // against the table, an update against its old version too.
            for v in &versions {
                self.ssi_write(&heap_table, v.old.as_ref().and_then(|o| o.0))?;
            }
            let (ctids, accessed) = self.with_heap(&heap_table, |heap| {
                let ctids = versions
                    .into_iter()
                    .map(|v| match v.old {
                        Some((old, old_len, hot, id)) => {
                            heap.update(pid, old, old_len, v.len, hot, xid, id)
                        }
                        None => heap.insert(pid, xid, v.len),
                    })
                    .collect::<Vec<_>>();
                (ctids, std::mem::take(&mut heap.accessed))
            })?;
            let (mut inserted, mut updated, mut hot) = (0, 0, 0);
            for (old, ctid) in olds.iter().zip(&ctids) {
                match old {
                    None => inserted += 1,
                    Some((old_ctid, indexed_same)) => {
                        updated += 1;
                        if *indexed_same && old_ctid.is_some_and(|o| o / 65536 == ctid / 65536) {
                            hot += 1;
                        }
                    }
                }
            }
            // The buffers the writes read, as `RelationGetBufferForTuple`,
            // `heap_update` and the free space map read them (RP-239).
            // The table's oid, asked once for both (RP-014).
            let rel = (self.tracking() && !heap_table.starts_with("__"))
                .then(|| self.relation_oid(&heap_table));
            self.stat_pages_of(&heap_table, rel, accessed);
            self.stat_writes_of(&heap_table, rel, inserted, updated, hot);
            // Every version that is not heap-only takes a tuple in each of
            // the table's B-trees (RP-196).
            // With the old version, so an index can tell its key was left
            // unchanged (`indexUnchanged`, which allows bottom-up deletion).
            let indexed: Vec<(&Document, Option<&Document>, i64)> = idx
                .iter()
                .zip(olds.iter().zip(&ctids))
                .filter(|(_, (old, ctid))| match old {
                    None => true,
                    Some((old_ctid, same)) => {
                        !(*same && old_ctid.is_some_and(|o| o / 65536 == **ctid / 65536))
                    }
                })
                .map(|(i, (_, ctid))| (&rows[*i].1, rows[*i].0.as_ref(), *ctid))
                .collect();
            self.btree_insert_versions(&heap_table, &indexed)?;
            self.hash_insert_versions(&heap_table, &indexed)?;
            self.am_insert_versions(&heap_table, &indexed)?;
            // The versions this transaction made, for others' conflicts
            // out: each new one, and each old one it deleted.
            for (i, ctid) in idx.iter().zip(&ctids) {
                let (old, new) = &rows[*i];
                if let Some(old) = old {
                    if let Some(c) = ctid_of(old) {
                        self.ssi_version(&heap_table, c, false, Some(old));
                    }
                }
                self.ssi_version(&heap_table, *ctid, true, Some(new));
            }
            for (i, ctid) in idx.into_iter().zip(ctids) {
                self.check_cancel()?;
                // An xid is 32 bits (the low half of the xid8).
                stamp(&mut rows[i].1, (xid & 0xFFFF_FFFF) as i64, cid, ctid);
            }
        }
        Ok(())
    }

    /// `VACUUM FULL` / `CLUSTER`: the rows, in `rows`' order, copied to a
    /// new heap (`rewrite_heap_tuple`, which fills each page in turn and
    /// keeps no free space map): each keeps its xmin and command, and takes
    /// the next place.
    pub(crate) fn rewrite_heap(
        &self,
        table: &str,
        def: &TableDef,
        rows: &mut [Document],
    ) -> PgWireResult<()> {
        if table.starts_with("__") {
            return Ok(());
        }
        let mut heaps: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let h = self.heap_of(table, def, r)?;
            match heaps.iter_mut().find(|(n, _)| *n == h) {
                Some((_, v)) => v.push(i),
                None => heaps.push((h, vec![i])),
            }
        }
        self.reset_heap(table)?;
        for (heap_table, idx) in heaps {
            let needs: Vec<u32> = idx
                .iter()
                .map(|i| tuple_len(def, &rows[*i]) as u32)
                .collect();
            let ctids = self.with_heap(&heap_table, |heap| {
                *heap = Heap {
                    reserve: heap.reserve,
                    ..Heap::default()
                };
                // CLUSTER's order is an index's, not the stored one.
                heap.disordered = true;
                let ctids = needs
                    .iter()
                    .map(|n| {
                        let (b, o) = heap.place(i32::MIN, *n, false);
                        tid(b, o)
                    })
                    .collect::<Vec<_>>();
                heap.targets.clear();
                // A rewrite writes its new heap past the buffers.
                heap.accessed.clear();
                heap.fsm.touched.clear();
                ctids
            })?;
            for (i, ctid) in idx.into_iter().zip(ctids) {
                rows[i].insert("__sys_ctid", Bson::Int64(ctid));
            }
        }
        Ok(())
    }

    /// Give back the place a row took that was never written: an INSERT
    /// ... ON CONFLICT whose arbiter found the key, which PostgreSQL checks
    /// BEFORE inserting (`ExecCheckIndexConstraints`), so no tuple is made.
    pub(crate) fn release_inserted(
        &self,
        table: &str,
        def: &TableDef,
        row: &Document,
    ) -> PgWireResult<()> {
        let Some(ctid) = ctid_of(row) else {
            return Ok(());
        };
        let len = tuple_len(def, row) as u32;
        let heap_table = self.heap_of(table, def, row)?;
        self.with_heap(&heap_table, |heap| heap.release(ctid, len))
    }

    /// The rows the statement's deletes removed (since `mark`, what
    /// [`Self::watch_deletes`] returned) are dead tuples of its
    /// transaction's: each page pruned first, as the DELETE's scan read it.
    /// `checked`: the statement succeeded, so SSI checks its deletes (a
    /// failed one's are rolled back).
    pub(crate) fn note_deleted(&self, mark: usize, checked: bool) -> PgWireResult<()> {
        let deleted: Vec<Deleted> = DELETED.with(|d| {
            let mut d = d.borrow_mut();
            let from = mark.min(d.len());
            d.drain(from..).collect()
        });
        if deleted.is_empty() {
            return Ok(());
        }
        let (xid, _) = self.writer();
        // Each heap's dead tuples: `(ctid, length, _id)`.
        type Dead = Vec<(i64, u32, Bson)>;
        let mut by_heap: Vec<(String, Dead)> = Vec::new();
        // SSI's check of each delete, and the version it leaves.
        let mut ssi_deleted: Vec<(String, i64, Option<Document>)> = Vec::new();
        for d in deleted {
            let Some(def) = self.lookup(&d.table) else {
                continue;
            };
            let (heap_table, len) = match (d.len, &d.row) {
                (Some(len), _) => (d.table.clone(), len),
                (None, Some(row)) => (
                    self.heap_of(&d.table, &def, row)?,
                    tuple_len(&def, row) as u32,
                ),
                (None, None) => continue,
            };
            if checked && d.ssi.is_some() {
                ssi_deleted.push((heap_table.clone(), d.ctid, d.ssi.clone()));
            }
            match by_heap.iter_mut().find(|(t, _)| *t == heap_table) {
                Some((_, v)) => v.push((d.ctid, len, d.id)),
                None => by_heap.push((heap_table, vec![(d.ctid, len, d.id)])),
            }
        }
        for (table, ctid, doc) in &ssi_deleted {
            self.ssi_write(table, Some(*ctid))?;
            self.ssi_version(table, *ctid, false, doc.as_ref());
        }
        for (heap_table, tuples) in by_heap {
            // A partition a DELETE through its parent removed rows from is
            // one of its result relations (RP-1459).
            if checked {
                self.lock_reached_relation(&heap_table, crate::table_locks::ROW_EXCLUSIVE)?;
            }
            let ctids: Vec<i64> = tuples.iter().map(|(c, _, _)| *c).collect();
            self.prune_pages(&heap_table, Some(&ctids))?;
            self.stat_deletes(&heap_table, tuples.len() as i64);
            // `heap_delete` reads each row's page (RP-239).
            self.stat_pages(&heap_table, ctids.iter().map(|c| c / 65536));
            self.with_heap(&heap_table, |heap| {
                for (ctid, len, id) in tuples {
                    heap.delete(ctid, len, xid, id);
                }
            })?;
        }
        Ok(())
    }

    /// Before a statement: the store reports its deletes here, with the
    /// definition of the table it names. Returns the mark
    /// [`Self::note_deleted`] takes (a statement a trigger runs is inside
    /// another's).
    pub(crate) fn watch_deletes(&self, table: Option<&str>) -> usize {
        thread_local! {
            static ON_THIS_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if !ON_THIS_THREAD.with(std::cell::Cell::get) {
            secantus_storage::set_delete_observer(Some(Box::new(observe_delete)));
            ON_THIS_THREAD.with(|c| c.set(true));
        }
        let mark = DELETED.with(|d| d.borrow().len());
        // The outermost statement: definitions an earlier one held may have
        // changed since.
        if mark == 0 {
            DELETE_DEFS.with(|defs| defs.borrow_mut().clear());
        }
        if let Some(t) = table.filter(|t| self.has_heap(t)) {
            if let Some(def) = self.lookup(t) {
                DELETE_DEFS.with(|defs| defs.borrow_mut().insert(t.to_string(), def));
            }
        }
        mark
    }

    /// The TIDs of `table`'s heap whose HOT chains are dead to every
    /// snapshot, for bottom-up index deletion (RP-196): each ended deleter
    /// settled first, as [`Self::prune_pages`] settles them, without a
    /// prune. Taken before the indexes are written, so no B-tree is held
    /// while the heap is read.
    pub(crate) fn dead_index_tids(
        &self,
        table: &str,
    ) -> PgWireResult<std::collections::HashSet<i64>> {
        if !self.has_heap(table) {
            return Ok(Default::default());
        }
        let (running, horizon) = visibility();
        let is_running = |x: u64| running.contains(&x);
        let candidates: Vec<(u32, Vec<(u16, Bson)>)> = self.with_heap(table, |heap| {
            (0..heap.nblocks())
                .map(|b| (b, heap.unsettled(b, horizon, &is_running)))
                .filter(|(_, u)| !u.is_empty())
                .collect()
        })?;
        let ids: Vec<Bson> = candidates
            .iter()
            .flat_map(|(_, u)| u.iter().map(|(_, id)| id.clone()))
            .collect();
        let present: std::collections::HashMap<String, i64> = if ids.is_empty() {
            Default::default()
        } else {
            self.storage
                .find_matching(self.db(), table, &crate::ids_filter(ids))
                .map_err(|e| Self::storage_err("could not read", e))?
                .iter()
                .filter_map(|raw| {
                    let d = crate::decode_doc(raw).ok()?;
                    Some((crate::stored_row_id(&d)?.to_string(), ctid_of(&d)?))
                })
                .collect()
        };
        self.with_heap(table, |heap| {
            for (block, unsettled) in candidates {
                let outcome: Vec<(u16, bool)> = unsettled
                    .iter()
                    .map(|(off, id)| {
                        let here = present.get(&id.to_string()) == Some(&tid(block, *off));
                        (*off, !here)
                    })
                    .collect();
                heap.settle(block, &outcome);
            }
            heap.vacuumable_tids(horizon, &is_running)
        })
    }

    /// Whether [`Self::dead_index_tids`] would find none, told from the heap
    /// alone.
    pub(crate) fn heap_none_dead(&self, table: &str) -> PgWireResult<bool> {
        if !self.has_heap(table) {
            return Ok(true);
        }
        let (running, horizon) = visibility();
        self.with_heap_read(table, |h| h.none_dead(horizon, &|x| running.contains(&x)))
    }

    /// [`Self::dead_index_tids`] among `roots` only -- the heap TIDs one
    /// index key's entries hold -- settling only their pages: what a
    /// primary-key lookup's index scan learns of the versions it passes,
    /// without reading the whole heap for every lookup (RP-196).
    pub(crate) fn dead_index_tids_among(
        &self,
        table: &str,
        roots: &[i64],
    ) -> PgWireResult<std::collections::HashSet<i64>> {
        if roots.is_empty() || !self.has_heap(table) {
            return Ok(Default::default());
        }
        let (running, horizon) = visibility();
        let is_running = |x: u64| running.contains(&x);
        let blocks: std::collections::BTreeSet<u32> = roots
            .iter()
            .filter_map(|t| untid(*t).map(|(b, _)| b))
            .collect();
        let candidates: Vec<(u32, Vec<(u16, Bson)>)> = self.with_heap(table, |heap| {
            blocks
                .iter()
                .map(|&b| (b, heap.unsettled(b, horizon, &is_running)))
                .filter(|(_, u)| !u.is_empty())
                .collect()
        })?;
        let ids: Vec<Bson> = candidates
            .iter()
            .flat_map(|(_, u)| u.iter().map(|(_, id)| id.clone()))
            .collect();
        let present: std::collections::HashMap<String, i64> = if ids.is_empty() {
            Default::default()
        } else {
            self.storage
                .find_matching(self.db(), table, &crate::ids_filter(ids))
                .map_err(|e| Self::storage_err("could not read", e))?
                .iter()
                .filter_map(|raw| {
                    let d = crate::decode_doc(raw).ok()?;
                    Some((crate::stored_row_id(&d)?.to_string(), ctid_of(&d)?))
                })
                .collect()
        };
        self.with_heap(table, |heap| {
            for (block, unsettled) in candidates {
                let outcome: Vec<(u16, bool)> = unsettled
                    .iter()
                    .map(|(off, id)| {
                        let here = present.get(&id.to_string()) == Some(&tid(block, *off));
                        (*off, !here)
                    })
                    .collect();
                heap.settle(block, &outcome);
            }
            heap.vacuumable_among(roots, horizon, &is_running)
        })
    }

    /// `heap_page_prune_opt` on the pages a read of `table` met: every
    /// page (a sequential scan, `ctids` None) or the given rows' pages.
    /// A tuple whose deleter has ended is settled first -- committed if its
    /// row is gone from the store or has moved, rolled back if it is still
    /// here. Only a deleter older than the removal horizon is settled: it
    /// ended before any snapshot still held was taken, this statement's
    /// own among them, so the store's answer here is its outcome.
    pub(crate) fn prune_pages(&self, table: &str, ctids: Option<&[i64]>) -> PgWireResult<()> {
        if !self.has_heap(table) {
            return Ok(());
        }
        let (running, horizon) = visibility();
        let is_running = |x: u64| running.contains(&x);
        // The pages a prune could act on, and their unsettled tuples.
        let candidates: Vec<(u32, Vec<(u16, Bson)>)> = self.with_heap(table, |heap| {
            let blocks: Vec<u32> = match ctids {
                None => heap.prunable_blocks(),
                Some(c) => {
                    let mut b: Vec<u32> = c.iter().filter_map(|c| untid(*c).map(|t| t.0)).collect();
                    b.sort_unstable();
                    b.dedup();
                    b
                }
            };
            blocks
                .into_iter()
                .filter(|b| heap.may_prune(*b, horizon))
                .map(|b| (b, heap.unsettled(b, horizon, &is_running)))
                .collect()
        })?;
        if candidates.is_empty() {
            return Ok(());
        }
        let ids: Vec<Bson> = candidates
            .iter()
            .flat_map(|(_, u)| u.iter().map(|(_, id)| id.clone()))
            .collect();
        let present: std::collections::HashMap<String, i64> = if ids.is_empty() {
            Default::default()
        } else {
            self.storage
                .find_matching(self.db(), table, &crate::ids_filter(ids))
                .map_err(|e| Self::storage_err("could not read", e))?
                .iter()
                .filter_map(|raw| {
                    let d = crate::decode_doc(raw).ok()?;
                    Some((crate::stored_row_id(&d)?.to_string(), ctid_of(&d)?))
                })
                .collect()
        };
        self.with_heap(table, |heap| {
            for (block, unsettled) in candidates {
                let outcome: Vec<(u16, bool)> = unsettled
                    .iter()
                    .map(|(off, id)| {
                        let here = present.get(&id.to_string()) == Some(&tid(block, *off));
                        (*off, !here)
                    })
                    .collect();
                heap.settle(block, &outcome);
                heap.prune_opt(block, horizon, &is_running);
            }
        })
    }

    /// Plain VACUUM of `table`'s heap (`heap_vacuum_rel`): each page
    /// pruned, its dead tuples removed, its free space recorded, the empty
    /// pages at the end truncated away. Its scan reads every row, which
    /// settles every deleter.
    pub(crate) fn vacuum_heap(&self, table: &str) -> PgWireResult<()> {
        let Some(def) = self.lookup(table) else {
            return Ok(());
        };
        // A partition's rows, and its indexes, are kept in its tree's
        // root's collection (`partition_rows`): VACUUM of a partition reads
        // them there and keeps its own (`expand_vacuum_rel` makes each
        // partition a relation of the command, RP-1421).
        let partition = crate::partition::parent_of(&def).is_some();
        let heaps: Vec<String> = if crate::partition::is_partitioned(&def) {
            self.leaf_partitions(table)?
        } else if partition || self.has_heap(table) {
            vec![table.to_string()]
        } else {
            Vec::new()
        };
        if heaps.is_empty() {
            return Ok(());
        }
        let (source, def) = if partition {
            let root = self.partition_root(&def);
            (root.name.clone(), root)
        } else {
            (table.to_string(), def)
        };
        // Which heap each row is in, where, and how long it is.
        let failed = std::cell::RefCell::new(None);
        let rows = self.map_rows(&source, |_, def, row| {
            let ctid = ctid_of(row)?;
            let heap = self.heap_of(&source, def, row);
            let heap = match heap {
                Ok(heap) => heaps.iter().position(|h| *h == heap)?,
                Err(e) => {
                    failed.borrow_mut().get_or_insert(e);
                    return None;
                }
            };
            Some((heap, ctid, tuple_len(def, row) as u32))
        })?;
        if let Some(e) = failed.into_inner() {
            return Err(e);
        }
        // A table without a primary key has no index the row id's `_id_`
        // stands for.
        let has_indexes = def.columns.iter().any(|c| c.pk)
            || self
                .storage
                .list_indexes(self.db(), &source)
                .is_ok_and(|ix| ix.iter().any(|i| i.get_str("name") != Ok("_id_")));
        let truncate = self.reloption(table, "vacuum_truncate").is_none_or(|v| {
            !matches!(
                v.to_ascii_lowercase().as_str(),
                "false" | "off" | "no" | "0"
            )
        });
        let (running, horizon) = visibility();
        for (n, heap_table) in heaps.iter().enumerate() {
            let here = rows.iter().filter(|(heap, ..)| *heap == n);
            let live: std::collections::HashMap<i64, u32> =
                here.map(|(_, ctid, len)| (*ctid, *len)).collect();
            let index_pass = self.with_heap(heap_table, |heap| {
                heap.settle_all(&|c| live.contains_key(&c), &|x| running.contains(&x));
                heap.vacuum(
                    horizon,
                    &|x| running.contains(&x),
                    &live,
                    has_indexes,
                    truncate,
                )
            })?;
            // The index pass: each B-tree loses the dead TIDs, and records
            // its pages and the TIDs left (`btvacuumcleanup`, RP-196).
            let visited = match index_pass {
                Some(dead) => {
                    let dead: std::collections::HashSet<i64> = dead.into_iter().collect();
                    self.btree_bulk_delete(heap_table, &dead)?
                }
                None => self.btree_cleanup(heap_table)?,
            };
            for (index, pages, tuples) in visited {
                self.record_index_size(heap_table, &index, pages, tuples as f64)?;
            }
        }
        Ok(())
    }

    /// The partitions of `table` that hold rows, at any depth.
    pub(crate) fn leaf_partitions(&self, table: &str) -> PgWireResult<Vec<String>> {
        let mut out = Vec::new();
        let mut todo = vec![table.to_string()];
        while let Some(t) = todo.pop() {
            for p in self.partitions_of(&t)? {
                if crate::partition::is_partitioned(&p) {
                    todo.push(p.name);
                } else {
                    out.push(p.name);
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// The pages `table`'s heap has (`RelationGetNumberOfBlocks`).
    /// The heap's tuples a VACUUM or ANALYZE counts dead: deleted (by a
    /// committed or a running transaction) or inserted by one that rolled
    /// back, still on their pages.
    pub(crate) fn dead_tuple_count(&self, table: &str) -> i64 {
        if !self.has_heap(table) {
            return 0;
        }
        self.with_heap_read(table, |heap| {
            heap.pages
                .iter()
                .flat_map(|p| p.lps.values())
                .filter(|lp| matches!(lp, Lp::Normal(t) if t.xmax.is_some() || t.xmin_aborted))
                .count() as i64
        })
        .unwrap_or(0)
    }

    /// The tuples on the heap's pages, live or dead: what a B-tree over
    /// the table holds an entry for until VACUUM.
    pub(crate) fn heap_tuple_count(&self, table: &str) -> i64 {
        if !self.has_heap(table) {
            return 0;
        }
        self.with_heap_read(table, |heap| {
            heap.pages
                .iter()
                .flat_map(|p| p.lps.values())
                .filter(|lp| matches!(lp, Lp::Normal(_)))
                .count() as i64
        })
        .unwrap_or(0)
    }

    /// The heap's heap-only tuples, which no index points at.
    pub(crate) fn heap_only_tids(&self, table: &str) -> std::collections::HashSet<i64> {
        if !self.has_heap(table) {
            return Default::default();
        }
        self.with_heap_read(table, |heap| {
            heap.pages
                .iter()
                .enumerate()
                .flat_map(|(b, p)| {
                    p.lps.iter().filter_map(move |(o, lp)| match lp {
                        Lp::Normal(t) if t.heap_only => Some(tid(b as u32, *o)),
                        _ => None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
    }

    pub(crate) fn heap_blocks(&self, table: &str) -> PgWireResult<u32> {
        self.with_heap_read(table, |h| h.nblocks())
    }

    /// ANALYZE updates the relation's statistics in place, which
    /// invalidates every backend's target block.
    pub(crate) fn heap_invalidate(&self, table: &str) -> PgWireResult<()> {
        if !self.has_heap(table) {
            return Ok(());
        }
        self.with_heap(table, |h| h.targets.clear())
    }
}

/// The command ids a statement consumes: a row write (INSERT, UPDATE,
/// DELETE, MERGE) one, whether or not it wrote a row
/// (`ExecInitModifyTable` takes it), and so a SELECT that locks rows
/// (`standard_ExecutorStart`); DDL its measured count, or none here when
/// it counts its steps as it makes them (`counts_its_steps`). A COPY FROM
/// takes its one at CopyDone (`on_copy_done`): the statement returns at
/// CopyInResponse, before any row loads, and advancing then stamped the
/// rows with the NEXT statement's command id (RP-1069).
pub(crate) fn command_ids(stmt: &secantus_pgplan::Statement) -> u32 {
    use secantus_pgplan::Statement as S;
    match stmt {
        S::Insert(_) | S::Update(_) | S::Delete(_) | S::RuleRewrite(_) => 1,
        S::Select(_) if PgHandler::row_write(stmt) => 1,
        S::CopyFrom(_) => 0,
        _ => ddl_command_ids(stmt),
    }
}

/// The hidden system fields on a row version.
pub(crate) fn stamp(doc: &mut Document, xmin: i64, cid: i64, ctid: i64) {
    doc.insert("__sys_xmin", Bson::Int64(xmin));
    doc.insert("__sys_cid", Bson::Int64(cid));
    doc.insert("__sys_xmax", Bson::Int64(0));
    doc.insert("__sys_ctid", Bson::Int64(ctid));
}

/// Stored rows in heap order, as a sequential scan reads them: by ctid,
/// a row without one first. This server stamps every row it writes; one
/// without a ctid was written into the table by another server (the
/// SQL-to-MongoDB hand-off, which can return), so it is kept, not an
/// old-store path.
pub(crate) fn in_ctid_order(mut rows: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    rows.sort_by_cached_key(|b| {
        bson::RawDocument::from_bytes(b)
            .ok()
            .and_then(|d| d.get_i64("__sys_ctid").ok())
            .unwrap_or(-1)
    });
    rows
}

/// The sort key that reads rows in heap order (`in_ctid_order`), for a
/// streamed scan's bounded-memory sort.
pub(crate) fn ctid_order_key() -> secantus_pgplan::OrderKey {
    secantus_pgplan::OrderKey {
        junk: false,
        field: "__sys_ctid".to_string(),
        ascending: true,
        nulls: secantus_pgplan::Nulls::First,
        jsonb: false,
        bpchar: false,
        expr: None,
    }
}

/// A stored row's ctid, if it was stamped.
pub(crate) fn ctid_of(doc: &Document) -> Option<i64> {
    match doc.get("__sys_ctid")? {
        Bson::Int64(v) => Some(*v),
        Bson::Int32(v) => Some(i64::from(*v)),
        _ => None,
    }
}

/// The blocks `rows` of `def` fill when inserted one after another into an
/// empty heap, as `initdb` lays out a catalog (RP-214, Joe 2026-10-24):
/// each tuple takes its MAXALIGNed length and a 4-byte line pointer on a
/// page whose header is 24 bytes, a catalog's fillfactor being 100, and at
/// most `MaxHeapTuplesPerPage` (291) tuples go on a page.
pub(crate) fn fresh_blocks(def: &TableDef, rows: &[Document]) -> u32 {
    const PAGE: usize = 8192;
    const HEADER: usize = 24;
    const MAX_TUPLES: usize = 291;
    let mut blocks = 0u32;
    let (mut free, mut on_page) = (0usize, MAX_TUPLES);
    for r in rows {
        let need = maxalign(tuple_len(def, r)) + 4;
        if on_page == MAX_TUPLES || need > free {
            blocks += 1;
            free = PAGE - HEADER;
            on_page = 0;
        }
        free -= need.min(free);
        on_page += 1;
    }
    blocks
}

impl PgHandler {
    /// The heap the last checkpoint wrote for `table`, if any (RP-193).
    /// The saved heap of `table`, and whether nothing was written since.
    fn saved_heap(&self, table: &str) -> Option<(Heap, bool)> {
        let oid = self.relation_oid(table)?;
        let docs = self
            .storage
            .find_matching(
                self.db(),
                crate::heap_store::COLLECTION,
                &bson::doc! { "_id": oid.to_string() },
            )
            .ok()?;
        let d = crate::decode_doc(docs.first()?).ok()?;
        let of = d.get_i64(crate::heap_store::SAVED_IN).ok();
        let run = crate::heap_store::run(&self.storage, self.db()).ok()?;
        Some((crate::heap_store::heap_from(&d)?, of.is_some() && of == run))
    }

    /// Each stored row of `table`'s place and length, `(block, offset,
    /// length)`, in the stored order.
    fn heap_row_places(&self, table: &str) -> PgWireResult<Vec<(u32, u16, u32)>> {
        self.map_rows(table, |_, def, row| {
            let (b, o) = ctid_of(row).and_then(untid)?;
            Some((b, o, tuple_len(def, row) as u32))
        })
    }

    /// What `f` makes of each stored row of `table`, in the stored order,
    /// given a number that says where in it the row is. The rows themselves
    /// may be more than there is memory for.
    pub(crate) fn map_rows<T>(
        &self,
        table: &str,
        f: impl Fn(usize, &TableDef, &Document) -> Option<T>,
    ) -> PgWireResult<Vec<T>> {
        let Some(def) = self.lookup(table) else {
            return Ok(Vec::new());
        };
        // A partition's rows are in its tree's root, under the root's fields.
        let (def, within) = match crate::partition::parent_of(&def) {
            Some(_) => {
                let cond = self.partition_path_condition(&def)?;
                (self.partition_root(&def), Some(cond))
            }
            None => (def, None),
        };
        let stored = within.as_ref().map_or(table, |_| &def.name);
        let make = |i: usize, b: Vec<u8>| {
            let row = crate::decode_doc(&b)
                .map_err(|e| Self::storage_err("could not decode a row", e))?;
            if let Some(cond) = &within {
                if !self.row_satisfies(&def, cond, &row)? {
                    return Ok(None);
                }
            }
            Ok(f(i, &def, &row))
        };
        let mut failed = None;
        let made = self
            .storage
            .map_documents(self.db(), stored, |i, b| {
                make(i, b).unwrap_or_else(|e| {
                    failed.get_or_insert(e);
                    None
                })
            })
            .map_err(|e| Self::storage_err("could not read", e))?;
        failed.map_or(Ok(made), Err)
    }

    /// Start (`Some(use_fsm)`) or end (`None`) this backend's bulk insert
    /// into `table`'s heap (`GetBulkInsertState`, RP-239): COPY keeps the
    /// free space map, CREATE TABLE AS does not (`TABLE_INSERT_SKIP_FSM`),
    /// and each holds the page it writes, which it does not read again.
    pub(crate) fn bulk_insert(&self, table: &str, use_fsm: Option<bool>) {
        if table.starts_with("__") || !self.has_heap(table) {
            return;
        }
        let pid = self.pid();
        let _ = self.with_heap(table, |heap| match use_fsm {
            Some(use_fsm) => {
                heap.bulk.insert(
                    pid,
                    crate::heap_page::Bulk {
                        use_fsm,
                        current: None,
                    },
                );
            }
            None => {
                heap.bulk.remove(&pid);
            }
        });
    }

    /// Write this store's changed heaps (RP-193): at most once a second
    /// from the end of a message cycle, every one at a clean shutdown.
    ///
    /// On a thread of its own, as PostgreSQL's checkpointer is a process of
    /// its own: run in the message cycle, its writes -- durable, and slow on
    /// a disk that syncs -- held back the answer of whichever statement came
    /// due, a cancelled one's included (0.7 s on CI).
    pub(crate) fn checkpoint_heaps(&self, force: bool) {
        if force {
            flush_store(&self.storage, true);
            return;
        }
        let store = std::sync::Arc::as_ptr(&self.storage) as usize;
        if !crate::heap_store::due(store, false) {
            return;
        }
        let storage = self.storage.clone();
        CHECKPOINTS_LIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let spawned = std::thread::Builder::new()
            .name("secantusd-pg checkpointer".into())
            .spawn(move || {
                let running = CHECKPOINTER.lock().unwrap_or_else(|e| e.into_inner());
                flush_changed(&storage, false);
                // The store's last handle may be waiting at shutdown.
                drop(storage);
                drop(running);
                CHECKPOINTS_LIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            });
        if let Err(e) = spawned {
            CHECKPOINTS_LIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            eprintln!("secantusd-pg: could not start a checkpoint: {e}");
        }
    }

    /// A table is dropped: its heap leaves this process. The saved copy
    /// stays -- a DROP rolled back reads it back -- and an oid is never
    /// drawn twice in a database, so nothing else finds it.
    pub(crate) fn forget_heap(&self, table: &str) {
        let key = self.heap_key(table);
        heaps()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
}

/// A database is gone (DROP DATABASE): every heap of its tables (RP-233).
pub(crate) fn forget_database(storage: &std::sync::Arc<secantus_storage::Storage>, db: &str) {
    let store = std::sync::Arc::as_ptr(storage) as usize;
    let prefix = format!("heap:{db}:");
    heaps()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(s, k), _| !(*s == store && k.starts_with(&prefix)));
}

/// Write `storage`'s changed heaps, each in its database's saved-heap
/// collection, outside any user transaction. A write that fails is reported
/// and the heap left marked, for the next checkpoint; false then.
pub(crate) fn flush_store(
    storage: &std::sync::Arc<secantus_storage::Storage>,
    force: bool,
) -> bool {
    // A clean shutdown's: after every background checkpoint has ended and
    // let go of the store, which then closes.
    if force {
        while CHECKPOINTS_LIVE.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    // After a checkpoint still running, whose writes this one follows.
    let _running = CHECKPOINTER.lock().unwrap_or_else(|e| e.into_inner());
    let store = std::sync::Arc::as_ptr(storage) as usize;
    if !crate::heap_store::due(store, force) {
        return true;
    }
    flush_changed(storage, force)
}

/// One checkpoint at a time: a background one, or the clean shutdown's.
static CHECKPOINTER: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Background checkpoints started and not yet ended.
static CHECKPOINTS_LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `flush_store`'s writes, once due.
fn flush_changed(storage: &std::sync::Arc<secantus_storage::Storage>, force: bool) -> bool {
    let mut all_written = true;
    let store = std::sync::Arc::as_ptr(storage) as usize;
    // Every changed heap, and whether its document is the whole of it.
    type Changed = ((usize, String), String, i64, Document, bool);
    let running: Vec<u64> = crate::xids::running().into_iter().map(|(_, x)| x).collect();
    let changed: Vec<Changed> = {
        let mut all = heaps().lock().unwrap_or_else(|e| e.into_inner());
        all.iter_mut()
            .filter(|((s, _), h)| *s == store && h.dirty)
            .filter_map(|(key, h)| {
                let rest = key.1.strip_prefix("heap:")?;
                let (db, oid) = rest.rsplit_once(':')?;
                let oid: i64 = oid.parse().ok()?;
                // One a running transaction inserts into changes as it
                // ends, unseen: it is saved again then.
                h.forget_ended(&|x| running.contains(&x));
                h.dirty = !h.inserting.is_empty();
                Some((
                    key.clone(),
                    db.to_string(),
                    oid,
                    crate::heap_store::heap_doc(oid, h),
                    !h.dirty,
                ))
            })
            .collect()
    };
    for (key, db, oid, mut d, whole) in changed {
        if oid == 0 {
            continue;
        }
        // The checkpointer's write, which no snapshot reads: not a commit
        // a REPEATABLE READ transaction must see (`without_commit_count`).
        let _all = secantus_core::process_memory::unrefused();
        let written = secantus_storage::without_commit_count(|| {
            storage.outside_user_transaction(|| -> secantus_storage::Result<()> {
                if !storage.collection_exists(&db, crate::heap_store::COLLECTION)? {
                    storage.create_collection(&db, crate::heap_store::COLLECTION)?;
                }
                let run = crate::heap_store::begin_run(storage, &db)?;
                if whole {
                    d.insert(crate::heap_store::SAVED_IN, run);
                }
                let bytes = crate::encode_doc(&d)
                    .map_err(|e| secantus_storage::StorageError::Bson(e.to_string()))?;
                storage.delete_matching(
                    &db,
                    crate::heap_store::COLLECTION,
                    &bson::doc! { "_id": oid.to_string() },
                    0,
                    &secantus_core::vars::Vars::new(),
                    None,
                )?;
                storage.insert(&db, crate::heap_store::COLLECTION, vec![bytes], true)?;
                Ok(())
            })
        });
        if let Err(e) = written {
            all_written = false;
            eprintln!("secantusd-pg: could not write the heap of table {oid} in {db}: {e}");
            if let Some(h) = heaps()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&key)
            {
                h.dirty = true;
            }
        }
    }
    // The indexes' pages, on a checkpoint of their own (RP-196).
    let indexes_written = crate::btree::flush_store(storage, force);
    all_written && indexes_written
}

#[cfg(test)]
mod tests {
    use super::*;
    use secantus_pgcatalog::Column;

    /// `pg_column_size` of each value cast to jsonb, PostgreSQL 15.19.
    #[test]
    fn jsonb_datums_are_sized_as_convert_to_jsonb_builds_them() {
        for (text, size) in [
            (r#"{"k": 5}"#, 28),
            ("1", 20),
            (r#""abc""#, 15),
            (r#"[1, "a", null, true]"#, 33),
            (r#"{"a": {"b": 1.50}, "bb": "x"}"#, 55),
            ("{}", 8),
            ("[]", 8),
            (r#"{"a": 1, "a": "zz"}"#, 19),
        ] {
            assert_eq!(jsonb_datum_len(text), Some(size), "{text}");
        }
        assert_eq!(jsonb_datum_len("not json"), None);
    }

    /// `(a int, b text)` with 100-byte text: PostgreSQL 15.19 puts 58 such
    /// tuples on a page (a=70 at (1,12), a=200 at (3,26)).
    #[test]
    fn tuples_fill_pages_as_postgresql_does() {
        let def = TableDef::new(
            "t",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
        );
        let doc = bson::doc! {"a": 1, "b": "x".repeat(100)};
        let need = tuple_len(&def, &doc) as u32;
        let mut heap = Heap::default();
        let ctids: Vec<i64> = (1..=200).map(|_| heap.insert(1, 800, need)).collect();
        assert_eq!(ctids[69], tid(1, 12));
        assert_eq!(ctids[199], tid(3, 26));
    }

    /// `(a int)`: 226 tuples a page (28 bytes, MAXALIGNed to 32, plus 4).
    #[test]
    fn small_tuples() {
        let def = TableDef::new("t", vec![Column::new("a", "int4", false)]);
        assert_eq!(tuple_len(&def, &bson::doc! {"a": 1}), 32);
        assert_eq!(numeric_bytes("1.50"), 6);
        assert_eq!(numeric_bytes("0"), 2);
    }

    /// An INSERT the free space map puts on an earlier page lands before
    /// tuples stored ahead of it (RP-1170): page 0 is left with 152 bytes
    /// when a 2,000-byte tuple goes past it, page 1 fills, and a 100-byte
    /// tuple that page 1 cannot hold goes back to page 0, as
    /// `RelationGetBufferForTuple` places it; a scan then sorts by ctid.
    #[test]
    fn an_insert_the_free_space_map_places_earlier_disorders_the_heap() {
        let mut heap = Heap::default();
        for _ in 0..4 {
            heap.insert(1, 800, 2000);
        }
        for _ in 0..4 {
            heap.insert(1, 800, 2000);
        }
        assert_eq!(heap.insert(1, 800, 140), tid(1, 5));
        assert!(!heap.disordered);
        assert_eq!(heap.insert(1, 800, 100), tid(0, 5));
        assert!(heap.disordered);
    }

    /// An UPDATE moves a tuple out of the stored order; a scan then sorts
    /// by ctid, a row without one first.
    #[test]
    fn an_update_disorders_the_heap() {
        let mut heap = Heap::default();
        let first = heap.insert(1, 800, 32);
        heap.insert(1, 800, 32);
        assert!(!heap.disordered);
        assert_eq!(
            heap.update(1, Some(first), 32, 32, true, 800, Bson::Int32(1)),
            3
        );
        assert!(heap.disordered);
        let row = |ctid: Option<i64>| {
            let mut d = bson::doc! {"a": 1};
            if let Some(c) = ctid {
                d.insert("__sys_ctid", c);
            }
            bson::to_vec(&d).unwrap()
        };
        let sorted = in_ctid_order(vec![row(Some(3)), row(Some(2)), row(None)]);
        assert_eq!(sorted, vec![row(None), row(Some(2)), row(Some(3))]);
    }
}
