//! A join's large side read for the keys its small side holds: PostgreSQL's
//! Nested Loop over an index scan parameterized by the outer row
//! (`get_baserel_parampathinfo`). `orders JOIN customers ON customers.id =
//! orders.customer_id WHERE orders.id = 7` read every customer.
//!
//! Before a join's rows are made, each table of it whose own WHERE leaves a
//! few rows is read, and the values it holds of a joined column become a
//! condition on the table joined to it, where an index answers that
//! condition and a row it leaves out could not have reached the join's
//! output. That table, now of a few rows, may do the same for the next. The
//! join itself, its order and its ON are unchanged: they only see fewer rows.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use bson::{Bson, Document};
use pgwire::error::PgWireResult;
use secantus_pgcatalog::{Column, TableDef};
use secantus_pgplan::joins::{JoinKind, JoinNode, JoinRows, SEP};
use secantus_pgplan::{Select, Statement};
use secantus_storage::first_rows::IndexRows;

use crate::{decode_row, PgHandler};

/// A side that reads one table: its plan, the table, and the columns it gives.
type Leaf<'a> = (&'a Select, &'a TableDef, &'a [(String, String)]);

/// A table of no more rows than this is read whole.
const SMALL: usize = 1000;

/// The most rows of a table whose values are looked up in another.
const FEW: usize = 500;

/// Rows matching on several columns are looked up together, up to this many
/// of them; more are looked up by each column.
const TOGETHER: usize = 50;

/// What a table of the join (by its alias) is read for.
#[derive(Clone, Debug)]
pub(crate) enum Keys {
    /// The rows also meeting this filter.
    Only(Document),
    /// Nothing: no row of the table joined to it has a key.
    Nothing,
    /// The rows that meet a condition with one of these rows.
    Partners(std::sync::Arc<Partners>),
}

/// The rows of a join's one side, and the condition it is joined on.
#[derive(Debug)]
pub(crate) struct Partners {
    expr: secantus_pgplan::ColumnExpr,
    /// The joined keys the condition reads; `None` when that cannot be told.
    reads: Option<HashSet<String>>,
    /// The rows, each of the cells it reads alone, and once.
    rows: Vec<Document>,
    /// A joined key of the other side, and the integers one of which it
    /// equals in any row that meets the condition, when that is told: what
    /// PostgreSQL looks up in an index on it (`BitmapOr`).
    keys: Option<(String, HashSet<i64>)>,
}

/// One key all `arms` of an OR, or one of an AND, pin, with the integers
/// they pin it to.
fn pinned(
    e: &pg_query::protobuf::Node,
    slot: &dyn Fn(&pg_query::protobuf::Node) -> Option<String>,
    rows: &[Document],
) -> Option<(String, HashSet<i64>)> {
    use pg_query::protobuf::{AExprKind, BoolExprType};
    use pg_query::NodeEnum as N;
    match e.node.as_ref()? {
        N::BoolExpr(b) => match BoolExprType::try_from(b.boolop).ok()? {
            BoolExprType::AndExpr => b.args.iter().find_map(|a| pinned(a, slot, rows)),
            BoolExprType::OrExpr => {
                let mut arms = b.args.iter().map(|a| pinned(a, slot, rows));
                let (key, mut values) = arms.next()??;
                for arm in arms {
                    let (k, v) = arm?;
                    if k != key {
                        return None;
                    }
                    values.extend(v);
                }
                Some((key, values))
            }
            _ => None,
        },
        N::AExpr(a) => {
            let any = match AExprKind::try_from(a.kind).ok()? {
                AExprKind::AexprOp => false,
                AExprKind::AexprOpAny => true,
                _ => return None,
            };
            let [name] = a.name.as_slice() else {
                return None;
            };
            if !matches!(name.node.as_ref(), Some(N::String(s)) if s.sval == "=") {
                return None;
            }
            let (l, r) = (slot(a.lexpr.as_deref()?)?, slot(a.rexpr.as_deref()?)?);
            // Which side is the partners': the one their rows hold.
            let held = |k: &str| rows.iter().any(|d| d.contains_key(k));
            let (key, from) = match (held(&l), held(&r)) {
                (false, true) => (l, r),
                (true, false) if !any => (r, l),
                _ => return None,
            };
            let mut values = HashSet::new();
            for row in rows {
                match row.get(&from) {
                    None | Some(Bson::Null) => {}
                    Some(Bson::Array(items)) if any => {
                        for v in items {
                            match v {
                                Bson::Null => {}
                                v => {
                                    values.insert(integer(v)?);
                                }
                            }
                        }
                    }
                    Some(v) if !any => {
                        values.insert(integer(v)?);
                    }
                    Some(_) => return None,
                }
            }
            Some((key, values))
        }
        _ => None,
    }
}

fn integer(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        _ => None,
    }
}

impl Partners {
    pub(crate) fn new(expr: secantus_pgplan::ColumnExpr, rows: &[Document]) -> Self {
        let mut keys = HashSet::new();
        let reads = secantus_pgplan::joins::expr_reads(&expr, &mut keys).then_some(keys);
        let mut out = Partners {
            expr,
            reads,
            rows: Vec::new(),
            keys: None,
        };
        for row in rows {
            let row = out.read_of(row);
            if !out.rows.contains(&row) {
                out.rows.push(row);
            }
        }
        if let secantus_pgplan::ColumnExpr::Row {
            expr,
            fields,
            params,
            ..
        } = &out.expr
        {
            // A field is the parameter numbered past the expression's own.
            let slot = |n: &pg_query::protobuf::Node| match n.node.as_ref()? {
                pg_query::NodeEnum::ParamRef(p) => {
                    let at = usize::try_from(p.number)
                        .ok()?
                        .checked_sub(params.len() + 1)?;
                    fields.get(at).map(|(_, key, _)| key.clone())
                }
                _ => None,
            };
            out.keys = pinned(expr, &slot, &out.rows);
        }
        out
    }

    /// The cells of `row` the condition reads.
    fn read_of(&self, row: &Document) -> Document {
        row.iter()
            .filter(|(k, _)| JoinRows::carries(self.reads.as_ref(), k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Can `row` be joined to one of the rows? The join decides what this
    /// cannot: a condition that fails fails there.
    pub(crate) fn has(&self, row: &Document) -> bool {
        if let Some((key, values)) = &self.keys {
            if row
                .get(key)
                .and_then(integer)
                .is_some_and(|v| !values.contains(&v))
            {
                return false;
            }
        }
        let row = self.read_of(row);
        self.rows.iter().any(|partner| {
            let mut pair = row.clone();
            pair.extend(partner.iter().map(|(k, v)| (k.clone(), v.clone())));
            secantus_pgplan::apply_row_expr_in_place(&self.expr, &mut pair)
                .map_or(true, |v| matches!(v, Bson::Boolean(true)))
        })
    }
}

pub(crate) type JoinKeys = HashMap<String, Keys>;

thread_local! {
    /// Those of the join whose rows are being made on this thread.
    static KEYS: RefCell<std::sync::Arc<JoinKeys>> = RefCell::default();
}

/// Run `f`, which makes a join's rows, reading its tables for `keys`.
pub(crate) fn with_keys<T>(keys: std::sync::Arc<JoinKeys>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::sync::Arc<JoinKeys>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(k) = self.0.take() {
                KEYS.with(|c| *c.borrow_mut() = k);
            }
        }
    }
    let _restore = Restore(Some(KEYS.with(|c| c.replace(keys))));
    f()
}

/// [`with_keys`] with `alias` read for `key` besides.
pub(crate) fn with_key<T>(alias: String, key: Keys, f: impl FnOnce() -> T) -> T {
    let mut keys = KEYS.with(|c| JoinKeys::clone(&c.borrow()));
    keys.insert(alias, key);
    with_keys(keys.into(), f)
}

fn alias_of(columns: &[(String, String)]) -> Option<&str> {
    columns.first().and_then(|(k, _)| k.split(SEP).next())
}

/// What the leaf producing `columns` is to be read for, if anything.
pub(crate) fn keys_of(columns: &[(String, String)]) -> Option<Keys> {
    KEYS.with(|c| {
        let keys = c.borrow();
        if keys.is_empty() {
            return None;
        }
        keys.get(alias_of(columns)?).cloned()
    })
}

/// `sel` reading only the rows that also meet `extra`.
pub(crate) fn narrowed(sel: &Select, extra: &Document) -> Select {
    let mut sel = sel.clone();
    sel.filter = both(&sel.filter, extra);
    sel
}

fn both(filter: &Document, extra: &Document) -> Document {
    if filter.is_empty() {
        return extra.clone();
    }
    let mut out = Document::new();
    out.insert(
        "$and",
        vec![
            Bson::Document(filter.clone()),
            Bson::Document(extra.clone()),
        ],
    );
    out
}

/// A type whose equal values are stored equal, so a stored value may be
/// looked up in another column of the same class. Not a number that may be a
/// `numeric`, nor text whose padding or collation `=` ignores.
fn class(c: &Column) -> Option<&str> {
    if c.is_written_bpchar_key() || secantus_pgplan::collation::column_collation(c).is_some() {
        return None;
    }
    match c.pg_type.trim_start_matches("pg_catalog.") {
        "int2" | "int4" | "int8" => Some("int"),
        "text" | "varchar" => Some("text"),
        // To the millisecond: the join's own condition decides the rest.
        t @ ("uuid" | "date" | "timestamp" | "timestamptz") => Some(match t {
            "uuid" => "uuid",
            "date" => "date",
            "timestamp" => "timestamp",
            _ => "timestamptz",
        }),
        _ => None,
    }
}

/// One stored table of the join, read plainly.
struct Table<'a> {
    alias: &'a str,
    sel: &'a Select,
    def: TableDef,
    leaf: &'a TableDef,
    columns: &'a [(String, String)],
}

impl Table<'_> {
    /// The stored field a joined row's `key` is, and its class.
    fn field(&self, key: &str) -> Option<(String, String)> {
        let (_, output) = self.columns.iter().find(|(k, _)| k == key)?;
        let at = self
            .leaf
            .columns
            .iter()
            .position(|c| c.field() == *output)?;
        if self.sel.casts.get(at).is_some_and(Option::is_some) {
            return None;
        }
        let (_, stored) = self.sel.columns.get(at)?;
        let column = self.def.columns.iter().find(|c| c.field() == *stored)?;
        Some((stored.clone(), class(column)?.to_string()))
    }
}

/// `(from, to)` joined keys: the rows of `to`'s table whose value equals none
/// of `from`'s cannot reach the join's output.
type Edge<'a> = (&'a str, &'a str);

fn walk<'a>(node: &'a JoinNode, leaves: &mut Vec<Leaf<'a>>, edges: &mut Vec<Edge<'a>>) {
    match node {
        JoinNode::Leaf { plan, def, columns } => {
            if let Statement::Select(sel) = plan.as_ref() {
                leaves.push((sel, def, columns));
            }
        }
        JoinNode::Lateral { .. } => {}
        JoinNode::Join {
            kind,
            left,
            right,
            equi,
            ..
        } => {
            walk(left, leaves, edges);
            walk(right, leaves, edges);
            for (l, r) in equi {
                if matches!(kind, JoinKind::Inner | JoinKind::Left) {
                    edges.push((l, r));
                }
                if matches!(kind, JoinKind::Inner | JoinKind::Right) {
                    edges.push((r, l));
                }
            }
        }
    }
}

impl PgHandler {
    fn join_table<'a>(&self, (sel, leaf, columns): Leaf<'a>) -> Option<Table<'a>> {
        let plain = sel.sub.is_none()
            && sel.join.is_none()
            && sel.series.is_none()
            && sel.windows.is_empty()
            && sel.distinct == secantus_pgplan::Distinct::None
            && sel.limit.is_none()
            && sel.offset == 0
            && !sel.table.is_empty()
            && Self::virtual_table(&sel.table).is_none();
        if !plain {
            return None;
        }
        let def = self.lookup(&sel.table)?;
        (def.column("is_called").is_none()).then_some(Table {
            alias: alias_of(columns)?,
            sel,
            def,
            leaf,
            columns,
        })
    }

    fn is_small(&self, table: &str) -> PgWireResult<bool> {
        Ok(self
            .storage
            .collection_count_at_most(self.db(), table, SMALL)
            .map_err(|e| Self::storage_err("could not read", e))?
            .is_some())
    }

    /// `table`'s rows matching `filter`: `None` past `most` of them, or where
    /// no index finds them and the table is not `small`.
    fn few_rows(
        &self,
        table: &str,
        filter: &Document,
        most: usize,
        small: bool,
    ) -> PgWireResult<Option<Vec<Document>>> {
        let failed = |e| Self::storage_err("could not read", e);
        let rows = if small {
            let (rows, _) = self
                .storage
                .scan_batch_after(self.db(), table, filter, None, most + 1)
                .map_err(failed)?;
            rows
        } else {
            match self
                .storage
                .rows_by_index(self.db(), table, filter, most)
                .map_err(failed)?
            {
                IndexRows::Rows(rows) => rows,
                IndexRows::NoIndex | IndexRows::TooMany => return Ok(None),
            }
        };
        if rows.len() > most {
            return Ok(None);
        }
        rows.iter()
            .map(|b| decode_row(b).map_err(|e| Self::storage_err("could not decode a row", e)))
            .collect::<PgWireResult<Vec<_>>>()
            .map(Some)
    }

    /// What each table of `join` need be read for (the module doc). Reads
    /// that lock what they read (SERIALIZABLE) and a correlated subquery's
    /// (whose tables are read once for all its runs) are left as they are.
    pub(crate) fn join_keys(&self, join: &JoinRows) -> PgWireResult<std::sync::Arc<JoinKeys>> {
        let mut keys = JoinKeys::new();
        if self.ssi_tracking() || secantus_pgplan::with_scan_cache(|_| ()).is_some() {
            return Ok(keys.into());
        }
        let (mut leaves, mut edges) = (Vec::new(), Vec::new());
        walk(&join.tree, &mut leaves, &mut edges);
        // A WHERE equality drops the rows of both its sides.
        for (a, b) in &join.where_equalities {
            edges.push((a, b));
            edges.push((b, a));
        }
        if edges.is_empty() {
            return Ok(keys.into());
        }
        let tables: Vec<Table<'_>> = leaves
            .into_iter()
            .filter_map(|l| self.join_table(l))
            .collect();
        let owner = |key: &str| {
            let alias = key.split(SEP).next().unwrap_or_default();
            tables.iter().position(|t| t.alias == alias)
        };
        // The joined columns of each two tables, as stored fields.
        type Pairs = Vec<(String, String)>;
        let mut joined: Vec<(usize, usize, Pairs)> = Vec::new();
        for (from, to) in edges {
            let (Some(f), Some(t)) = (owner(from), owner(to)) else {
                continue;
            };
            let (Some((ff, fc)), Some((tf, tc))) = (tables[f].field(from), tables[t].field(to))
            else {
                continue;
            };
            if f == t || fc != tc {
                continue;
            }
            match joined.iter_mut().find(|(a, b, _)| (*a, *b) == (f, t)) {
                Some((_, _, pairs)) => {
                    if !pairs.contains(&(ff.clone(), tf.clone())) {
                        pairs.push((ff, tf));
                    }
                }
                None => joined.push((f, t, vec![(ff, tf)])),
            }
        }
        if joined.is_empty() {
            return Ok(keys.into());
        }
        let small: Vec<bool> = tables
            .iter()
            .map(|t| self.is_small(&t.def.name))
            .collect::<PgWireResult<_>>()?;
        // A table read for its rows is read once.
        let mut read: HashMap<usize, Option<Vec<Document>>> = HashMap::new();
        loop {
            let mut changed = false;
            for (f, t, pairs) in &joined {
                let (f, t) = (*f, *t);
                if small[t]
                    || keys.contains_key(tables[t].alias)
                    // Few rows already, by its own WHERE.
                    || matches!(read.get(&t), Some(Some(_)))
                {
                    continue;
                }
                let filter = match keys.get(tables[f].alias) {
                    Some(Keys::Nothing) => {
                        keys.insert(tables[t].alias.to_string(), Keys::Nothing);
                        changed = true;
                        continue;
                    }
                    Some(Keys::Only(extra)) => both(&tables[f].sel.filter, extra),
                    // Only a catalog has partners, which is no such table.
                    Some(Keys::Partners(_)) => continue,
                    None => tables[f].sel.filter.clone(),
                };
                if let std::collections::hash_map::Entry::Vacant(e) = read.entry(f) {
                    let table = &tables[f].def.name;
                    e.insert(self.few_rows(table, &filter, FEW, small[f])?);
                }
                let Some(Some(rows)) = read.get(&f) else {
                    continue;
                };
                let found = values(rows, pairs);
                if found.is_empty() {
                    keys.insert(tables[t].alias.to_string(), Keys::Nothing);
                    changed = true;
                    continue;
                }
                let extra = condition(&found, pairs);
                // Through an index, and only where it leaves out most of the
                // table: a row at a time through one costs more than the scan.
                let whole = both(&tables[t].sel.filter, &extra);
                let table = &tables[t].def.name;
                let sizes = self
                    .storage
                    .collection_sizes(self.db(), table)
                    .map_err(|e| Self::storage_err("could not read", e))?;
                let most = usize::try_from(sizes.records.max(0) / 10)
                    .unwrap_or(0)
                    .clamp(SMALL / 2, 20_000);
                let Some(rows) = self.few_rows(table, &whole, most, false)? else {
                    continue;
                };
                read.insert(t, (rows.len() <= FEW).then_some(rows));
                keys.insert(tables[t].alias.to_string(), Keys::Only(extra));
                changed = true;
            }
            if !changed {
                return Ok(keys.into());
            }
        }
    }
}

/// The distinct values `rows` hold of the joined columns: a row with a NULL
/// joins to nothing.
fn values(rows: &[Document], pairs: &[(String, String)]) -> Vec<Vec<Bson>> {
    let mut out: Vec<Vec<Bson>> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for d in rows {
        let row: Option<Vec<Bson>> = pairs
            .iter()
            .map(|(f, _)| d.get(f).filter(|v| **v != Bson::Null).cloned())
            .collect();
        let Some(row) = row else { continue };
        if seen.insert(format!("{row:?}")) {
            out.push(row);
        }
    }
    out
}

/// The condition on the other table: a superset of the rows equal to one of
/// `found`.
fn condition(found: &[Vec<Bson>], pairs: &[(String, String)]) -> Document {
    let one = |row: &Vec<Bson>| -> Document {
        pairs
            .iter()
            .zip(row)
            .map(|((_, t), v)| (t.clone(), Bson::Document(bson::doc! { "$eq": v.clone() })))
            .collect()
    };
    if let [row] = found {
        return one(row);
    }
    if pairs.len() > 1 && found.len() <= TOGETHER {
        let any: Vec<Bson> = found.iter().map(|r| Bson::Document(one(r))).collect();
        return bson::doc! { "$or": any };
    }
    pairs
        .iter()
        .enumerate()
        .map(|(i, (_, t))| {
            let mut vals: Vec<Bson> = Vec::new();
            for r in found {
                if !vals.contains(&r[i]) {
                    vals.push(r[i].clone());
                }
            }
            (t.clone(), Bson::Document(bson::doc! { "$in": vals }))
        })
        .collect()
}
