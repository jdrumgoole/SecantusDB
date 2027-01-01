//! Joins read in bounded memory (batch 65).
//!
//! A join used to reach its consumer only as a fully materialised row set:
//! every side read whole (`join_rows` / `join_docs_with`), every joined row
//! built, and only then the outer select or aggregate run over them. Here
//! the common shape -- joins of stored tables, each right side small enough
//! to hold -- is read the other way round: every RIGHT side is read and
//! hashed first, within `join_inner_bytes` in all, and the leftmost table is
//! then read a batch at a time on the statement's own thread, each batch
//! joined, filtered and handed on. Memory is the hashed right sides plus a
//! batch; a right side past the bound declines BEFORE any row is handed on,
//! and the caller falls back to the materialised path.
//!
//! Everything runs while the statement runs, on its thread, so the ON and
//! WHERE expressions see the session state that thread has installed. A
//! select's joined rows go to `external_sort`'s runs (written to disk past
//! 16 MB), which pgwire then reads a batch per poll; an aggregate's go to
//! the bounded aggregates (`ungrouped_in_bounded_memory` /
//! `grouped_in_bounded_memory`).
//!
//! The rows, and their order, are the materialised path's: each left row in
//! scan order with its matching right rows in theirs, built by the same
//! code (`join_docs_core` / `join_rows_core`). Inside a transaction block
//! (batch 66) a stored table is read a batch at a time through the
//! block's own session (`scan_batch_after`), where its WHERE would be a
//! collection scan anyway. A subquery, function or LATERAL side, and a
//! right side past the bound (`grace_join`), stream too (batch 66). Not
//! with a row lock, under row-level security, or for a correlated
//! subquery's re-scan.

use super::*;
use secantus_pgplan::SubSource;

/// The bytes of right-side rows a streamed join holds in memory.
pub(crate) fn join_inner_bytes() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("SECANTUS_PG_JOIN_INNER_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64 << 20)
    })
}

/// `SECANTUS_PG_JOIN_STREAM=0` switches streamed joins off, so a test can
/// compare their rows with the materialised path's.
fn join_streaming_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SECANTUS_PG_JOIN_STREAM").ok().as_deref() != Some("0"))
}

/// The rows a streamed join hands on at a time.
const JOIN_BATCH: usize = 256;

fn narrow_num(v: &Bson) -> Option<i64> {
    secantus_pgplan::regtype_oid(v)
        .or_else(|| secantus_pgplan::regclass_oid(v))
        .or(match v {
            Bson::Int32(x) => Some(i64::from(*x)),
            Bson::Int64(x) => Some(*x),
            _ => None,
        })
}

/// A float8 / numeric value, which a join compares by number with an int.
fn non_int_number(v: &Bson) -> bool {
    matches!(v, Bson::Double(_) | Bson::Decimal128(_))
        || matches!(v, Bson::Document(d) if d.contains_key(secantus_pgplan::numeric::WIDE_NUMERIC_KEY))
}

/// The narrow join's ON equality: numerically across int widths, a regtype
/// / regclass by its oid, a float8 / numeric by its value against any
/// number (batch 66: `float8_col = int_col` matched nothing -- the values
/// were compared structurally), anything else structurally.
pub(crate) fn narrow_eq(a: &Bson, b: &Bson) -> bool {
    if (non_int_number(a) || non_int_number(b))
        && (non_int_number(a) || narrow_num(a).is_some())
        && (non_int_number(b) || narrow_num(b).is_some())
    {
        return secantus_pgplan::compare_values(a, b) == Some(std::cmp::Ordering::Equal);
    }
    match (narrow_num(a), narrow_num(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// A value's class under `narrow_eq`: two values with keys are equal
/// exactly when their keys are; a value with none (a double, a document
/// that is no oid ...) is compared by `narrow_eq` itself.
#[derive(Hash, PartialEq, Eq)]
enum NarrowKey {
    Num(i64),
    Str(String),
    Bool(bool),
    Null,
}

fn narrow_key(v: &Bson) -> Option<NarrowKey> {
    if let Some(n) = narrow_num(v) {
        return Some(NarrowKey::Num(n));
    }
    // An integral float8 is equal to the int of its value (`narrow_eq`).
    if let Bson::Double(x) = v {
        if x.fract() == 0.0 && x.abs() < 9.0e15 {
            return Some(NarrowKey::Num(*x as i64));
        }
    }
    match v {
        Bson::String(s) => Some(NarrowKey::Str(s.clone())),
        Bson::Boolean(b) => Some(NarrowKey::Bool(*b)),
        Bson::Null => Some(NarrowKey::Null),
        _ => None,
    }
}

/// The right rows of a narrow join by their ON value.
pub(crate) struct NarrowIndex {
    buckets: HashMap<NarrowKey, Vec<usize>>,
    unhashable: Vec<usize>,
}

impl NarrowIndex {
    pub(crate) fn new(rows: &[Document], field: &str) -> Self {
        let mut buckets: HashMap<NarrowKey, Vec<usize>> = HashMap::new();
        let mut unhashable = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            // A row without the field never matches, nor one whose key is
            // NULL: `=` is strict (RP-2037).
            let Some(v) = r.get(field).filter(|v| **v != Bson::Null) else {
                continue;
            };
            match narrow_key(v) {
                Some(k) => buckets.entry(k).or_default().push(i),
                None => unhashable.push(i),
            }
        }
        NarrowIndex {
            buckets,
            unhashable,
        }
    }

    /// The rows `narrow_eq` matches `value` to, in their order: none for a
    /// NULL, which `=` matches to nothing (RP-2037).
    pub(crate) fn matches(
        &self,
        rows: &[Document],
        field: &str,
        value: Option<&Bson>,
    ) -> Vec<usize> {
        let Some(value) = value.filter(|v| **v != Bson::Null) else {
            return Vec::new();
        };
        let equal = |i: &usize| rows[*i].get(field).is_some_and(|r| narrow_eq(value, r));
        let mut out: Vec<usize> = match narrow_key(value) {
            Some(k) => self.buckets.get(&k).cloned().unwrap_or_default(),
            None => self
                .buckets
                .values()
                .flatten()
                .copied()
                .filter(|i| equal(i))
                .collect(),
        };
        out.extend(self.unhashable.iter().copied().filter(|i| equal(i)));
        out.sort_unstable();
        out
    }
}

/// A general join prepared to stream: its right sides read and held (or,
/// past the bound, partitioned to disk).
enum Prepared<'a> {
    /// A stored table read a batch at a time.
    Leaf {
        sel: &'a secantus_pgplan::Select,
        def: &'a TableDef,
        columns: &'a [(String, String)],
    },
    /// Any other leftmost item (a subquery, a function, a table whose WHERE
    /// a block reads through an index): its rows built whole when it is
    /// fed, as the materialised path builds them.
    Rows(&'a secantus_pgplan::joins::JoinNode),
    /// A leftmost item already read: a system catalog read for its join's
    /// other side's key (`PgHandler::catalog_probe_rows`, RP-1768), or the
    /// side read before it for that.
    Held(Vec<Document>),
    /// `node`, `join`'s tree or a left side within it, in its plan's order
    /// (`PgHandler::plan_orders`): with three to eight tables the one
    /// PostgreSQL's search picks (`three_table_rows`, `four_table_rows`),
    /// its last join streamed, else built whole.
    Planned {
        join: &'a secantus_pgplan::joins::JoinRows,
        node: &'a secantus_pgplan::joins::JoinNode,
    },
    Join {
        node: &'a secantus_pgplan::joins::JoinNode,
        left: Box<Prepared<'a>>,
        right: Vec<Document>,
    },
    /// A right side past the bound: partitioned (`grace_join`), or read
    /// again a chunk at a time against a left side held whole
    /// (`left_built_join`).
    Grace {
        node: &'a secantus_pgplan::joins::JoinNode,
        left: Box<Prepared<'a>>,
        right: GraceSide<'a>,
    },
    /// A left side read ahead to a spool (or nothing, where it is held in
    /// `GraceSide::LeftBuilt`).
    Spooled(Option<crate::grace_join::Spool>),
    /// A join whose tables are read for the keys of those joined to them
    /// (`join_keys`), which those still to be read are read for too.
    Keyed {
        keys: std::sync::Arc<crate::join_keys::JoinKeys>,
        join: Box<Prepared<'a>>,
    },
    /// A LATERAL right side, run for each left batch's rows.
    Lateral {
        node: &'a secantus_pgplan::joins::JoinNode,
        left: Box<Prepared<'a>>,
    },
}

/// The order a join's plan puts its rows in (`PgHandler::plan_orders`).
#[derive(PartialEq, Eq)]
enum PlanOrder {
    /// Each left row in turn with its matches, as a streamed join does.
    AsWritten,
    /// That of the plan PostgreSQL's join order search picks.
    Searched,
    /// That of a join method which reads a side in another order.
    Reordered,
}

/// A right side past the bound.
enum GraceSide<'a> {
    /// Partitioned to disk (`grace_join`).
    Parted(crate::grace_join::GraceRight),
    /// The left side fitted: held here, and the right table read again a
    /// chunk at a time when the join is fed (`left_built_join`).
    LeftBuilt {
        left: Vec<Document>,
        sel: &'a secantus_pgplan::Select,
        def: &'a TableDef,
        columns: &'a [(String, String)],
    },
}

/// A narrow join's prepared right side.
enum NarrowRight {
    Held(Vec<Document>),
    /// Partitioned, the left side spooled ahead of it.
    Grace(crate::grace_join::GraceRight, crate::grace_join::Spool),
    /// Past the bound with the left side held: the right table is read
    /// again a chunk at a time (`left_built_join`).
    LeftBuilt(Vec<Document>),
}

/// A left side read ahead of a right side past the bound.
enum LeftRead {
    Held(Vec<Document>),
    Spooled(crate::grace_join::Spool),
}

/// Read a left side whole, held while it fits `budget` (which it then
/// takes from), else written to a spool.
fn hold_or_spool(
    budget: &mut usize,
    feed: &mut dyn FnMut(Sink<'_>) -> PgWireResult<()>,
) -> PgWireResult<LeftRead> {
    let mut held: Vec<Document> = Vec::new();
    let mut bytes = 0usize;
    let mut spool: Option<crate::grace_join::Spool> = None;
    feed(&mut |docs| {
        for d in docs {
            if let Some(sp) = spool.as_mut() {
                sp.push(&d)?;
                continue;
            }
            bytes += doc_bytes(&d);
            held.push(d);
            if bytes > *budget {
                let mut sp = crate::grace_join::Spool::default();
                for r in held.drain(..) {
                    sp.push(&r)?;
                }
                spool = Some(sp);
            }
        }
        Ok(true)
    })?;
    Ok(match spool {
        Some(sp) => LeftRead::Spooled(sp),
        None => {
            *budget -= bytes;
            LeftRead::Held(held)
        }
    })
}

/// A narrow join row's key class (`NarrowIndex` buckets): a value with a
/// `narrow_key` partitions by it (NULL included -- the narrow join decides
/// NULL itself, and matches it to nothing), any other is compared with
/// every row.
fn narrow_class(d: &Document, field: &str) -> crate::grace_join::KeyClass {
    use crate::grace_join::KeyClass;
    match d.get(field) {
        None => KeyClass::Null,
        Some(v) => match narrow_key(v) {
            Some(NarrowKey::Num(n)) => KeyClass::Key(vec![format!("n{n}")]),
            Some(NarrowKey::Str(s)) => KeyClass::Key(vec![format!("s{s}")]),
            Some(NarrowKey::Bool(b)) => KeyClass::Key(vec![format!("b{b}")]),
            Some(NarrowKey::Null) => KeyClass::Key(vec!["z".into()]),
            None => KeyClass::Other,
        },
    }
}

/// A `Feed` hands a side's rows to its sink a batch at a time.
type Sink<'s> = &'s mut dyn FnMut(Vec<Document>) -> PgWireResult<bool>;

impl PgHandler {
    /// May a join stream at all here? Not inside a transaction (a side would
    /// read outside it), not for a locking select or a correlated
    /// subquery's re-scan, not under row-level security, and not while a
    /// DECLARE captures the rows.
    fn join_may_stream(&self) -> bool {
        join_streaming_enabled()
            && secantus_pgplan::with_scan_cache(|_| ()).is_none()
            && !LOCK_ROW_IDS.with(|c| c.get())
            && self.rls_enabled_docs().is_empty()
            && self
                .cursor_capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
    }

    /// A stored table this module reads a batch at a time: an ordinary
    /// table (not virtual, a sequence or temporary) of built-in types.
    fn stream_table(&self, table: &str) -> Option<TableDef> {
        if table.is_empty() || Self::virtual_table(table).is_some() {
            return None;
        }
        let def = self.lookup(table)?;
        let builtin = def
            .columns
            .iter()
            .all(|c| secantus_pgplan::pgtypes::oid_of_name(&c.pg_type).is_some());
        (builtin && !def.temp && def.column("is_called").is_none()).then_some(def)
    }

    /// A join leaf's select: one stored table, read as written.
    fn plain_leaf(&self, sel: &secantus_pgplan::Select) -> bool {
        sel.sub.is_none()
            && sel.join.is_none()
            && sel.series.is_none()
            && sel.windows.is_empty()
            && sel.residual.is_none()
            && sel.casts.iter().all(Option::is_none)
            && sel.order.is_empty()
            && sel.distinct == secantus_pgplan::Distinct::None
            && sel.limit.is_none()
            && sel.offset == 0
            && sel.lock.is_none()
            && sel.lock_clauses.is_empty()
            && self.stream_table(&sel.table).is_some()
    }

    /// A plain leaf this reads a batch at a time HERE: inside a transaction
    /// (`table_batches` then reads in RecordId order, through the block's
    /// session) only where `find_matching` would scan the collection too,
    /// so the order is the materialised path's.
    fn batched_leaf(&self, sel: &secantus_pgplan::Select) -> bool {
        self.plain_leaf(sel)
            && (!self.storage.in_user_txn()
                || sel.filter.is_empty()
                || matches!(
                    self.storage
                        .explain_plan(self.db(), &sel.table, &sel.filter),
                    Ok(secantus_storage::ExplainPlan::CollScan)
                ))
    }

    /// `table`'s rows matching `filter`, a batch at a time, in the order
    /// `find_matching` returns them; `false` from `sink` stops. Inside a
    /// transaction (a block, or a statement run apart from one) the rows
    /// are read on the current session, so they see its snapshot and its
    /// own writes (`scan_batch_after`).
    pub(crate) fn table_batches(
        &self,
        table: &str,
        filter: &Document,
        sink: &mut dyn FnMut(Vec<Vec<u8>>) -> PgWireResult<bool>,
    ) -> PgWireResult<()> {
        // SSI's view of the scan (RP-061), whichever way it reads.
        self.ssi_scan(table, filter)?;
        let seq = self.collection_scan(table, filter);
        // A sequential scan prunes the pages it reads (RP-193).
        if seq {
            self.prune_pages(table, None)?;
        }
        // A heap whose tuples have moved is read in ctid order, as a
        // sequential scan reads it (RP-192): sorted in bounded memory.
        if seq && self.heap_scan_disordered(table) {
            let mut failed: Option<PgWireError> = None;
            let sorted = crate::external_sort::sort_runs_with(
                |sorter| {
                    self.stored_batches(table, filter, &mut |blobs| Ok(sorter(blobs)))
                        .map_err(|e| {
                            let text = e.to_string();
                            failed = Some(e);
                            text
                        })
                },
                &[crate::heap::ctid_order_key()],
                0,
                None,
                JOIN_BATCH,
                None,
                None,
                &mut |_| Ok(()),
            );
            if let Some(e) = failed {
                return Err(e);
            }
            let mut sorted = sorted.map_err(crate::external_sort::error)?;
            loop {
                let docs = sorted.next_batch().map_err(crate::external_sort::error)?;
                if docs.is_empty() {
                    return Ok(());
                }
                let blobs = docs
                    .iter()
                    .map(bson::to_vec)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| Self::user_error("XX000", e.to_string()))?;
                if !sink(blobs)? {
                    return Ok(());
                }
            }
        }
        self.stored_batches(table, filter, sink)
    }

    /// `table_batches` in the order the store holds the rows.
    fn stored_batches(
        &self,
        table: &str,
        filter: &Document,
        sink: &mut dyn FnMut(Vec<Vec<u8>>) -> PgWireResult<bool>,
    ) -> PgWireResult<()> {
        if self.storage.in_user_txn() {
            let mut after = None;
            loop {
                self.check_cancel()?;
                let (blobs, next) = self
                    .storage
                    .scan_batch_after(self.db(), table, filter, after, JOIN_BATCH)
                    .map_err(|e| Self::storage_err("could not read", e))?;
                if !sink(blobs)? || next.is_none() {
                    return Ok(());
                }
                after = next;
            }
        }
        let mut failed: Option<PgWireError> = None;
        let scan_stat = self.scan_stat(table, filter);
        let mut scanned_rows = 0i64;
        let scanned =
            self.storage
                .scan_routed_batches(self.db(), table, filter, JOIN_BATCH, |blobs| {
                    if let Err(e) = self.check_cancel() {
                        failed = Some(e);
                        return false;
                    }
                    scanned_rows += blobs.len() as i64;
                    match sink(blobs) {
                        Ok(go) => go,
                        Err(e) => {
                            failed = Some(e);
                            false
                        }
                    }
                });
        if let Some(s) = scan_stat {
            s.finish(scanned_rows);
        }
        if let Some(e) = failed {
            return Err(e);
        }
        scanned.map_err(|e| Self::storage_err("could not read", e))
    }

    /// A leaf's rows as `materialise_sub` builds them (each column through
    /// `resolve_cell`, keyed by the leaf def's fields) and then keyed by the
    /// joined row's keys, as `join_rows`' leaf arm does.
    fn leaf_docs(
        &self,
        sel: &secantus_pgplan::Select,
        leaf_def: &TableDef,
        columns: &[(String, String)],
        blobs: &[Vec<u8>],
    ) -> PgWireResult<Vec<Document>> {
        let table_def = self
            .lookup(&sel.table)
            .ok_or_else(|| Self::err(&PlanError::UndefinedTable(sel.table.clone())))?;
        let schema = self.row_schema(&table_def, &sel.columns, &sel.casts);
        let tz = self.session_timezone();
        let mut out = Vec::with_capacity(blobs.len());
        for b in blobs {
            let d = decode_row(b).map_err(|e| Self::storage_err("could not decode a row", e))?;
            let mut row = Document::new();
            for (i, c) in leaf_def.columns.iter().enumerate() {
                let v = match sel.columns.get(i) {
                    Some((_, field)) => resolve_cell(&d, field, None, schema[i].datatype(), &tz)?,
                    None => None,
                };
                let (field, v) = (c.field(), v.unwrap_or(Bson::Null));
                let v = secantus_pgplan::carry_subms(&mut row, &field, v);
                row.insert(field, v);
            }
            let mut keyed = Document::new();
            for (key, field) in columns {
                let v = secantus_pgplan::field_value(&row, field);
                let v = secantus_pgplan::carry_subms(&mut keyed, key, v);
                keyed.insert(key.clone(), v);
            }
            out.push(keyed);
        }
        Ok(out)
    }

    /// Read every right side of `node`'s left spine, within `budget` bytes
    /// in all (a stored table past it is partitioned to disk instead);
    /// `None` when the shape is not one this streams or a right side that
    /// cannot be partitioned is past the bound.
    ///
    /// `planned`, for a join planned for every row, is the source `node` is
    /// part of: a join on its left spine whose plan orders its rows
    /// (`plan_orders`) is run by that plan, as `join_rows` runs it.
    fn prepare_join<'a>(
        &self,
        node: &'a secantus_pgplan::joins::JoinNode,
        planned: Option<&'a secantus_pgplan::joins::JoinRows>,
        budget: &mut usize,
    ) -> PgWireResult<Option<Prepared<'a>>> {
        use secantus_pgplan::joins::JoinNode;
        match node {
            JoinNode::Leaf { plan, def, columns } => match plan.as_ref() {
                Statement::Select(sel)
                    if crate::join_keys::keys_of(columns).is_none() && self.batched_leaf(sel) =>
                {
                    Ok(Some(Prepared::Leaf { sel, def, columns }))
                }
                _ => Ok(Some(Prepared::Rows(node))),
            },
            JoinNode::Lateral { .. } => Ok(None),
            JoinNode::Join {
                kind,
                left,
                right,
                equi,
                ..
            } => {
                // A right side read again for each left row is the
                // materialised path's (`parameterised_join`).
                if match right.as_ref() {
                    JoinNode::Lateral { .. } => !matches!(
                        kind,
                        secantus_pgplan::joins::JoinKind::Inner
                            | secantus_pgplan::joins::JoinKind::Left
                    ),
                    _ => !secantus_pgplan::joins::outer_keys(right).is_empty(),
                } {
                    return Ok(None);
                }
                let left = match planned {
                    Some(join) if self.plan_orders(join, left) != PlanOrder::AsWritten => {
                        Prepared::Planned { join, node: left }
                    }
                    _ => match self.prepare_join(left, planned, budget)? {
                        Some(left) => left,
                        None => return Ok(None),
                    },
                };
                let left = Box::new(left);
                if let JoinNode::Lateral { .. } = right.as_ref() {
                    return Ok(Some(Prepared::Lateral { node, left }));
                }
                // A stored table: read a batch at a time, partitioned to
                // disk if it passes the bound.
                if let JoinNode::Leaf { plan, def, columns } = right.as_ref() {
                    if let Statement::Select(rsel) = plan.as_ref() {
                        if crate::join_keys::keys_of(columns).is_none() && self.batched_leaf(rsel) {
                            let rk: Vec<&String> = equi.iter().map(|(_, r)| r).collect();
                            let mut held: Vec<Document> = Vec::new();
                            let mut held_bytes = 0usize;
                            let mut over = false;
                            self.table_batches(&rsel.table, &rsel.filter, &mut |batch| {
                                let bytes: usize = batch.iter().map(Vec::len).sum();
                                if bytes > *budget {
                                    over = true;
                                    return Ok(false);
                                }
                                *budget -= bytes;
                                held_bytes += bytes;
                                held.extend(self.leaf_docs(rsel, def, columns, &batch)?);
                                Ok(true)
                            })?;
                            if !over {
                                // The top join of a select whose plan
                                // hashes this side (RP-1598).
                                if let (Some(hashed), true, [(_, rk)]) = (
                                    crate::general_join_hashed(),
                                    planned.is_some_and(|j| std::ptr::eq(node, &j.tree))
                                        && matches!(
                                            kind,
                                            secantus_pgplan::joins::JoinKind::Inner
                                                | secantus_pgplan::joins::JoinKind::Left
                                        ),
                                    equi.as_slice(),
                                ) {
                                    crate::order_hashed_inner(
                                        &hashed,
                                        rk,
                                        &mut held,
                                        self.hash_mem_bytes(),
                                    );
                                }
                                return Ok(Some(Prepared::Join {
                                    node,
                                    left,
                                    right: held,
                                }));
                            }
                            if equi.is_empty() {
                                return Ok(None);
                            }
                            // Past the bound: the left side is read first
                            // (batch 68). Held whole, the right side is read
                            // again a chunk at a time and joined with it
                            // (`left_built_join`), never written to disk.
                            *budget += held_bytes;
                            drop(held);
                            let mut once = Some(*left);
                            let left_read = hold_or_spool(budget, &mut |s| match once.take() {
                                Some(l) => self.feed_join(l, s),
                                None => Ok(()),
                            })?;
                            let left = match left_read {
                                LeftRead::Held(rows) => {
                                    return Ok(Some(Prepared::Grace {
                                        node,
                                        left: Box::new(Prepared::Spooled(None)),
                                        right: GraceSide::LeftBuilt {
                                            left: rows,
                                            sel: rsel,
                                            def,
                                            columns,
                                        },
                                    }));
                                }
                                LeftRead::Spooled(spool) => {
                                    Box::new(Prepared::Spooled(Some(spool)))
                                }
                            };
                            // Neither fits: the right side partitioned to disk
                            // (`grace_join`), the left read back from its spool.
                            let mut grace = crate::grace_join::GraceRight::new(*budget);
                            let mut declined = false;
                            self.table_batches(&rsel.table, &rsel.filter, &mut |batch| {
                                let docs = self.leaf_docs(rsel, def, columns, &batch)?;
                                if !grace.add(docs, &|d| crate::grace_join::general_key(d, &rk))? {
                                    declined = true;
                                    return Ok(false);
                                }
                                Ok(true)
                            })?;
                            if declined {
                                return Ok(None);
                            }
                            return Ok(Some(Prepared::Grace {
                                node,
                                left,
                                right: GraceSide::Parted(grace),
                            }));
                        }
                    }
                }
                // A system catalog on a side whose unmatched rows the join
                // drops, beside a left side built whole anyway: read for the
                // other side's key, as `join_rows` reads it (RP-1768).
                if let Prepared::Rows(lnode) = left.as_ref() {
                    if Self::is_catalog_key_leaf(lnode) || Self::is_catalog_key_leaf(right) {
                        let (lrows, probed) =
                            self.catalog_probed_sides(*kind, lnode, right, equi)?;
                        let rows = match probed {
                            Some(rows) => rows,
                            None => self.join_rows(right)?,
                        };
                        let bytes: usize = rows.iter().map(doc_bytes).sum();
                        if bytes > *budget {
                            return Ok(None);
                        }
                        *budget -= bytes;
                        return Ok(Some(Prepared::Join {
                            node,
                            left: Box::new(Prepared::Held(lrows)),
                            right: rows,
                        }));
                    }
                }
                // Anything else (a subquery, a function, a join): built
                // whole, as the materialised path builds it, and held only
                // within the bound.
                let rows = self.join_rows(right)?;
                let bytes: usize = rows.iter().map(doc_bytes).sum();
                if bytes > *budget {
                    return Ok(None);
                }
                *budget -= bytes;
                Ok(Some(Prepared::Join {
                    node,
                    left,
                    right: rows,
                }))
            }
        }
    }

    /// Hand a prepared join's rows to `sink` a batch at a time.
    fn feed_join(&self, prepared: Prepared<'_>, sink: Sink<'_>) -> PgWireResult<()> {
        // A streamed join carries every key (`join_search::with_projection`).
        crate::join_search::with_projection(None, || self.feed_join_inner(prepared, sink))
    }

    fn feed_join_inner(&self, prepared: Prepared<'_>, sink: Sink<'_>) -> PgWireResult<()> {
        use secantus_pgplan::joins::JoinNode;
        match prepared {
            Prepared::Leaf { sel, def, columns } => {
                self.table_batches(&sel.table, &sel.filter, &mut |blobs| {
                    let docs = self.leaf_docs(sel, def, columns, &blobs)?;
                    sink(docs)
                })
            }
            Prepared::Keyed { keys, join } => {
                crate::join_keys::with_keys(keys, || self.feed_join_inner(*join, sink))
            }
            Prepared::Spooled(spool) => {
                let Some(spool) = spool else {
                    return Ok(());
                };
                let mut r = spool.reader()?;
                loop {
                    let rows = r.next_batch(JOIN_BATCH)?;
                    if rows.is_empty() || !sink(rows)? {
                        return Ok(());
                    }
                }
            }
            Prepared::Held(rows) => {
                for chunk in rows.chunks(JOIN_BATCH) {
                    if !sink(chunk.to_vec())? {
                        break;
                    }
                }
                Ok(())
            }
            Prepared::Rows(node) => {
                let rows = self.join_rows(node)?;
                for chunk in rows.chunks(JOIN_BATCH) {
                    if !sink(chunk.to_vec())? {
                        break;
                    }
                }
                Ok(())
            }
            Prepared::Planned { join, node } => {
                use crate::join_search::{outside_join_where, with_join_where};
                let ran = with_join_where(join, || -> PgWireResult<bool> {
                    let emit: Sink<'_> = &mut |docs| outside_join_where(|| sink(docs));
                    Ok(self.three_table_rows(node, emit)? || self.four_table_rows(node, emit)?)
                })?;
                if ran {
                    return Ok(());
                }
                // Not searched, or its plan's order was not one this
                // reproduces, which it says before any row: whatever else
                // `join_rows` picks.
                let mut rows = with_join_where(join, || self.join_rows(node))?.into_iter();
                loop {
                    let chunk: Vec<Document> = rows.by_ref().take(JOIN_BATCH).collect();
                    if chunk.is_empty() || !sink(chunk)? {
                        return Ok(());
                    }
                }
            }
            Prepared::Lateral { node, left } => {
                let JoinNode::Join {
                    kind,
                    right,
                    on,
                    merged,
                    left_keys,
                    right_keys,
                    ..
                } = node
                else {
                    return Err(Self::err(&PlanError::Internal("a prepared join".into())));
                };
                let JoinNode::Lateral {
                    sql,
                    params,
                    keys,
                    columns,
                    scan,
                } = right.as_ref()
                else {
                    return Err(Self::err(&PlanError::Internal("a LATERAL side".into())));
                };
                // The item's rows per distinct left key, as the materialised
                // path memoises them -- dropped when they pass the bound.
                let mut cache: HashMap<String, Vec<Document>> = HashMap::new();
                let mut cached = 0usize;
                self.feed_join(*left, &mut |lrows| {
                    let before = cache.len();
                    let out = self.lateral_rows(
                        &mut cache,
                        &lrows,
                        sql,
                        params,
                        keys,
                        columns,
                        scan.as_deref(),
                        *kind,
                        on.as_ref(),
                        merged,
                        left_keys,
                        right_keys,
                    )?;
                    if cache.len() != before {
                        cached = cache.values().flatten().map(doc_bytes).sum();
                    }
                    if cached > join_inner_bytes() {
                        cache.clear();
                        cached = 0;
                    }
                    sink(out)
                })
            }
            Prepared::Grace { node, left, right } => {
                let JoinNode::Join {
                    kind,
                    on,
                    equi,
                    merged,
                    left_keys,
                    right_keys,
                    ..
                } = node
                else {
                    return Err(Self::err(&PlanError::Internal("a prepared join".into())));
                };
                let mut lk = left_keys.clone();
                lk.push(crate::grace_join::LSEQ.to_string());
                let mut rk = right_keys.clone();
                rk.push(crate::grace_join::RSEQ.to_string());
                let spec = crate::grace_join::JoinSpec {
                    kind: *kind,
                    on: on.as_ref(),
                    equi,
                    merged,
                    left_keys: lk,
                    right_keys: rk,
                };
                use crate::grace_join::{general_key, GraceOps};
                let lkeys: Vec<&String> = equi.iter().map(|(l, _)| l).collect();
                let rkeys: Vec<&String> = equi.iter().map(|(_, r)| r).collect();
                let left_key = |d: &Document| general_key(d, &lkeys);
                let right_key = |d: &Document| general_key(d, &rkeys);
                let join = |rrows: Vec<Document>,
                            feed: &mut dyn FnMut(Sink<'_>) -> PgWireResult<()>,
                            emit: Sink<'_>,
                            as_left: bool|
                 -> PgWireResult<()> {
                    let kind = if as_left {
                        secantus_pgplan::joins::JoinKind::Left
                    } else {
                        spec.kind
                    };
                    self.join_rows_core(
                        kind,
                        spec.on,
                        spec.equi,
                        spec.merged,
                        &spec.left_keys,
                        &spec.right_keys,
                        feed,
                        rrows,
                        emit,
                    )
                };
                use secantus_pgplan::joins::JoinKind;
                let ops = GraceOps {
                    left_key: &left_key,
                    right_key: &right_key,
                    join: &join,
                    outer_left: matches!(kind, JoinKind::Left | JoinKind::Full),
                    outer_right: matches!(kind, JoinKind::Right | JoinKind::Full),
                };
                match right {
                    GraceSide::Parted(right) => {
                        let mut left = Some(*left);
                        self.grace_join(
                            &ops,
                            right,
                            &mut |inner_sink| match left.take() {
                                Some(l) => self.feed_join(l, inner_sink),
                                None => Ok(()),
                            },
                            sink,
                        )
                    }
                    GraceSide::LeftBuilt {
                        left,
                        sel,
                        def,
                        columns,
                    } => self.left_built_join(
                        &ops,
                        left,
                        join_inner_bytes(),
                        &mut |inner_sink| {
                            self.table_batches(&sel.table, &sel.filter, &mut |blobs| {
                                inner_sink(self.leaf_docs(sel, def, columns, &blobs)?)
                            })
                        },
                        sink,
                    ),
                }
            }
            Prepared::Join {
                node,
                left,
                mut right,
            } => {
                let JoinNode::Join {
                    kind,
                    on,
                    equi,
                    merged,
                    left_keys,
                    right_keys,
                    expr_keys,
                    ..
                } = node
                else {
                    return Err(Self::err(&PlanError::Internal("a prepared join".into())));
                };
                // A join on one expression equality (`a.x % 200 = b.y %
                // 200`) is keyed by each side's value of its expression,
                // computed once for each row, as PostgreSQL's Sort or Hash
                // computes it (`MJEvalOuterValues`, `ExecHashGetHashValue`):
                // the held side's here, each streamed batch's as it comes.
                // Without it the ON was evaluated for every pair (RP-2130).
                // Over an empty held side an inner join reads no streamed
                // key, as PostgreSQL's ends at an empty inner; a LEFT or
                // FULL join still keys each streamed row it emits
                // (`10 / n1.a` over an empty side is 22012 there).
                let emits_left = matches!(
                    kind,
                    secantus_pgplan::joins::JoinKind::Left | secantus_pgplan::joins::JoinKind::Full
                );
                let key = match (&equi[..], &merged[..], &expr_keys[..]) {
                    ([], [], [e])
                        if (emits_left || !right.is_empty())
                            && crate::expr_key_values(&mut right, &e.right) =>
                    {
                        Some(&e.left)
                    }
                    _ => None,
                };
                let expr_equi: Vec<(String, String)>;
                let equi: &[(String, String)] = match key {
                    Some(_) => {
                        expr_equi = vec![(
                            crate::EXPR_JOIN_KEY.to_string(),
                            crate::EXPR_JOIN_KEY.to_string(),
                        )];
                        &expr_equi
                    }
                    None => equi,
                };
                let mut left = Some(*left);
                self.join_rows_core(
                    *kind,
                    on.as_ref(),
                    equi,
                    merged,
                    left_keys,
                    right_keys,
                    &mut |inner_sink| match (left.take(), key) {
                        (Some(l), Some(expr)) => self.feed_join(l, &mut |mut docs| {
                            for d in &mut docs {
                                let v = secantus_pgplan::apply_row_expr(expr, d)
                                    .map_err(|e| Self::err(&e))?;
                                d.insert(crate::EXPR_JOIN_KEY, v);
                            }
                            inner_sink(docs)
                        }),
                        (Some(l), None) => self.feed_join(l, inner_sink),
                        (None, _) => Ok(()),
                    },
                    right,
                    sink,
                )
            }
        }
    }

    /// A general join (`Statement::JoinRows`) prepared to stream, or `None`.
    ///
    /// `every_row`: whether the join is planned for all its rows, in no
    /// order of the query's. Only then is a join whose order is searched
    /// streamed, as a LIMIT's search may pick another plan.
    fn prepared_join_rows<'a>(
        &self,
        plan: &'a Statement,
        every_row: bool,
    ) -> PgWireResult<Option<Prepared<'a>>> {
        crate::join_search::with_projection(None, || self.prepared_join_rows_inner(plan, every_row))
    }

    fn prepared_join_rows_inner<'a>(
        &self,
        plan: &'a Statement,
        every_row: bool,
    ) -> PgWireResult<Option<Prepared<'a>>> {
        let Statement::JoinRows(join) = plan else {
            return Ok(None);
        };
        if !matches!(join.tree, secantus_pgplan::joins::JoinNode::Join { .. })
            || !self.join_may_stream()
            // An inner join hashing its left side swaps them, read whole
            // (RP-2027).
            || crate::general_join_hashed().is_some_and(|h| h.left)
        {
            return Ok(None);
        }
        // A join whose plan reorders its sides (RP-028) is read whole, where
        // the materialised path puts them in that plan's order. One whose
        // join order is searched runs that plan here, its last join
        // streamed, where it is planned for every row.
        let searched = match self.plan_orders(join, &join.tree) {
            PlanOrder::Searched if every_row => true,
            PlanOrder::Searched | PlanOrder::Reordered => return Ok(None),
            PlanOrder::AsWritten => false,
        };
        let keys = self.join_keys(join)?;
        let prepared = if searched {
            Some(Prepared::Planned {
                join,
                node: &join.tree,
            })
        } else {
            let mut budget = join_inner_bytes();
            crate::join_keys::with_keys(keys.clone(), || {
                self.prepare_join(&join.tree, every_row.then_some(join), &mut budget)
            })?
        };
        Ok(prepared.map(|p| Prepared::Keyed {
            keys,
            join: Box::new(p),
        }))
    }

    /// Whether the plan of `node`, `join`'s tree or a join within it, for
    /// all its rows puts them in an order of its own, as `join_rows` would.
    fn plan_orders(
        &self,
        join: &secantus_pgplan::joins::JoinRows,
        node: &secantus_pgplan::joins::JoinNode,
    ) -> PlanOrder {
        let secantus_pgplan::joins::JoinNode::Join {
            kind,
            on_other,
            left,
            right,
            equi,
            expr_keys,
            ec,
            ..
        } = node
        else {
            return PlanOrder::AsWritten;
        };
        if crate::join_search::with_join_where(join, || {
            self.three_table_plan(node).is_some() || self.four_table_plan_applies(node)
        }) {
            return PlanOrder::Searched;
        }
        // A join with a CTE Scan for a side, its pick read off the join
        // source's WHERE as the run reads it (RP-1738).
        let method =
            crate::join_search::with_join_where(join, || self.cte_general_join_method(node, None))
                .or_else(|| {
                    self.general_join_method(
                        *kind,
                        *on_other,
                        left,
                        right,
                        equi,
                        expr_keys,
                        ec.as_ref(),
                        None,
                    )
                });
        if method.is_some_and(|g| {
            !matches!(
                g.method,
                secantus_pgplan::joincost::JoinMethod::Other
                    | secantus_pgplan::joincost::JoinMethod::MergeRightB { .. }
            )
        }) {
            PlanOrder::Reordered
        } else {
            PlanOrder::AsWritten
        }
    }

    /// A narrow join (`JoinSelect`) prepared to stream: its right side
    /// held -- a stored table's rows, partitioned to disk past the bound,
    /// or a subquery's built whole within it -- or `None`.
    fn prepared_narrow(
        &self,
        join: &secantus_pgplan::JoinSelect,
    ) -> PgWireResult<Option<NarrowRight>> {
        let table_or_sub = |sub: &Option<Box<Statement>>, table: &str| {
            sub.is_some() || self.stream_table(table).is_some()
        };
        use secantus_pgplan::joincost::JoinMethod;
        let method = self.narrow_join_method(join, None).map(|(m, _, _, _)| m);
        // A hash join hashing the right side, as written, holds it newest
        // first, the order its bucket returns a key's rows in (RP-2027).
        let newest_first = method == Some(JoinMethod::HashOuterA);
        if join.order.is_some()
            || !self.join_may_stream()
            // A join whose plan reorders its sides is read whole (RP-028),
            // a merge right join's too (RP-1617).
            || method.is_some_and(|m| m != JoinMethod::Other && m != JoinMethod::HashOuterA)
            || !table_or_sub(&join.left_sub, &join.left.0)
            || !table_or_sub(&join.right_sub, &join.right.0)
        {
            return Ok(None);
        }
        let mut budget = join_inner_bytes();
        if let Some(stmt) = join.right_sub.as_ref() {
            let mut rows = self.sub_plan_rows(stmt)?;
            if newest_first {
                rows.reverse();
            }
            let bytes: usize = rows.iter().map(doc_bytes).sum();
            return Ok((bytes <= budget).then_some(NarrowRight::Held(rows)));
        }
        let right_key = self.narrow_on_fields(join).map(|(_, r)| r);
        let mut held: Vec<Document> = Vec::new();
        let mut over = false;
        let decode = |batch: &[Vec<u8>]| -> PgWireResult<Vec<Document>> {
            batch
                .iter()
                .map(|b| decode_row(b))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| Self::storage_err("could not decode a row", e))
        };
        self.table_batches(&join.right.0, &Document::new(), &mut |batch| {
            let bytes: usize = batch.iter().map(Vec::len).sum();
            if bytes > budget {
                over = true;
                return Ok(false);
            }
            budget -= bytes;
            held.extend(decode(&batch)?);
            Ok(true)
        })?;
        if !over {
            if newest_first {
                held.reverse();
            }
            return Ok(Some(NarrowRight::Held(held)));
        }
        let Some(right_key) = right_key else {
            return Ok(None);
        };
        drop(held);
        // Past the bound: the left side is read first (batch 68); held
        // whole, the right table is read again a chunk at a time against it.
        let mut budget = join_inner_bytes();
        let spool = match hold_or_spool(&mut budget, &mut |s| self.narrow_left(join, s))? {
            LeftRead::Held(rows) => return Ok(Some(NarrowRight::LeftBuilt(rows))),
            LeftRead::Spooled(spool) => spool,
        };
        let key = |d: &Document| narrow_class(d, &right_key);
        let mut grace = crate::grace_join::GraceRight::new(join_inner_bytes());
        let mut declined = false;
        self.table_batches(&join.right.0, &Document::new(), &mut |batch| {
            if !grace.add(decode(&batch)?, &key)? {
                declined = true;
                return Ok(false);
            }
            Ok(true)
        })?;
        if declined {
            return Ok(None);
        }
        Ok(Some(NarrowRight::Grace(grace, spool)))
    }

    /// A narrow join's left rows, a batch at a time.
    fn narrow_left(
        &self,
        join: &secantus_pgplan::JoinSelect,
        inner_sink: Sink<'_>,
    ) -> PgWireResult<()> {
        if let Some(stmt) = join.left_sub.as_ref() {
            let rows = self.sub_plan_rows(stmt)?;
            for chunk in rows.chunks(JOIN_BATCH) {
                if !inner_sink(chunk.to_vec())? {
                    break;
                }
            }
            return Ok(());
        }
        self.table_batches(&join.left.0, &Document::new(), &mut |blobs| {
            let docs = blobs
                .iter()
                .map(|b| decode_row(b))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| Self::storage_err("could not decode a row", e))?;
            inner_sink(docs)
        })
    }

    /// The stored fields a narrow join's ON compares, (left, right), as
    /// `join_docs_core` resolves them; `None` for a cross join.
    fn narrow_on_fields(&self, join: &secantus_pgplan::JoinSelect) -> Option<(String, String)> {
        let ((la, lc), (_, rc)) = match join.on.as_ref()? {
            (a, b) if a.0 == join.left.1 => (a, b),
            (a, b) => (b, a),
        };
        let _ = la;
        let field = |sub: &Option<Box<Statement>>, table: &str, col: &str| {
            if sub.is_some() {
                Some(col.to_string())
            } else {
                self.lookup(table).and_then(|d| d.field_of(col))
            }
        };
        Some((
            field(&join.left_sub, &join.left.0, lc)?,
            field(&join.right_sub, &join.right.0, rc)?,
        ))
    }

    /// Hand a narrow join's rows to `sink` a batch at a time.
    fn feed_narrow(
        &self,
        join: &secantus_pgplan::JoinSelect,
        right: NarrowRight,
        sink: Sink<'_>,
    ) -> PgWireResult<()> {
        let mut feed_left = |inner_sink: Sink<'_>| self.narrow_left(join, inner_sink);
        match right {
            NarrowRight::Held(rows) => self.join_docs_core(join, &mut feed_left, rows, sink),
            NarrowRight::Grace(..) | NarrowRight::LeftBuilt(_) => {
                let (lf, rf) = self
                    .narrow_on_fields(join)
                    .ok_or_else(|| Self::err(&PlanError::Internal("a narrow ON".into())))?;
                let left_key = |d: &Document| narrow_class(d, &lf);
                let right_key = |d: &Document| narrow_class(d, &rf);
                let run = |rrows: Vec<Document>,
                           feed: &mut dyn FnMut(Sink<'_>) -> PgWireResult<()>,
                           emit: Sink<'_>,
                           _as_left: bool|
                 -> PgWireResult<()> {
                    self.join_docs_core(join, feed, rrows, emit)
                };
                let ops = crate::grace_join::GraceOps {
                    left_key: &left_key,
                    right_key: &right_key,
                    join: &run,
                    outer_left: join.left_join,
                    outer_right: false,
                };
                match right {
                    NarrowRight::Grace(g, spool) => {
                        let mut spool = Some(spool);
                        self.grace_join(
                            &ops,
                            g,
                            &mut |s| {
                                let Some(spool) = spool.take() else {
                                    return Ok(());
                                };
                                let mut r = spool.reader()?;
                                loop {
                                    let rows = r.next_batch(JOIN_BATCH)?;
                                    if rows.is_empty() || !s(rows)? {
                                        return Ok(());
                                    }
                                }
                            },
                            sink,
                        )
                    }
                    NarrowRight::LeftBuilt(left) => self.left_built_join(
                        &ops,
                        left,
                        join_inner_bytes(),
                        &mut |s| {
                            self.table_batches(&join.right.0, &Document::new(), &mut |blobs| {
                                let docs = blobs
                                    .iter()
                                    .map(|b| decode_row(b))
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(|e| Self::storage_err("could not decode a row", e))?;
                                s(docs)
                            })
                        },
                        sink,
                    ),
                    NarrowRight::Held(_) => unreachable!("matched above"),
                }
            }
        }
    }

    /// A SELECT over a join, streamed: the joined rows are built now, on
    /// this thread, through the outer WHERE, into sorted runs (no ORDER BY:
    /// one run in arrival order), which the response then reads a batch per
    /// poll. `None` where the materialised path applies.
    pub(crate) fn try_stream_join_select(
        &self,
        sel: &secantus_pgplan::Select,
        env: &RowEnv,
    ) -> PgWireResult<Option<Response>> {
        let plain_outer = sel.windows.is_empty()
            && sel.series.is_none()
            && sel.casts.iter().all(Option::is_none)
            && sel.distinct == secantus_pgplan::Distinct::None
            // An expression key is computed per joined row, as the join's
            // projection computes it under PostgreSQL's Sort; only for an
            // unbounded sort, which reads every row (RP-2127).
            && (sel.order.iter().all(|k| k.expr.is_none()) || sel.limit.is_none())
            && sel.offset >= 0
            // WITH TIES reads past the LIMIT the top-k keeps.
            && !sel.with_ties
            && sel.lock.is_none()
            && sel.lock_clauses.is_empty();
        if !plain_outer {
            return Ok(None);
        }
        enum Source<'a> {
            General(Prepared<'a>),
            Narrow(&'a secantus_pgplan::JoinSelect, NarrowRight),
        }
        let (source, def) = if let Some(sub) = sel.sub.as_ref() {
            // An ORDER BY under a LIMIT over a join the search plans for the
            // rows the LIMIT takes (`create_ordered_paths`) is read whole,
            // where the materialised path puts its rows in that plan's
            // order, and sorts them as that plan does -- by an Incremental
            // Sort over its first key's order, for several (RP-028): a
            // streamed merge join is another plan's, and leaves ties in
            // another order.
            if let (Statement::JoinRows(j), [first, later @ ..]) =
                (sub.plan.as_ref(), sel.order.as_slice())
            {
                let later: Vec<String> = later.iter().map(|k| k.field.clone()).collect();
                if sel.windows.is_empty()
                    && ((sel.filter.is_empty() && sel.residual.is_none()) || j.where_modelled)
                    && crate::sort_bound(sel).is_some()
                    && crate::join_search::with_join_where(j, || {
                        self.ordered_limit_searched(&j.tree, &first.field, &later)
                    })
                {
                    return Ok(None);
                }
            }
            let every_row = sel.limit.is_none() && sel.order.is_empty();
            // A join EXPLAIN hashes on its right side over an analysed
            // table: that side held in its hash table's order (RP-1598).
            let hashed = every_row.then(|| self.hashed_inner_of(sel)).flatten();
            match crate::with_general_join_hashed(hashed, || {
                self.prepared_join_rows(&sub.plan, every_row)
            })? {
                Some(p) => (Source::General(p), sub.def.clone()),
                None => return Ok(None),
            }
        } else if let Some(join) = sel.join.as_ref() {
            if !sel.filter.is_empty() || sel.residual.is_some() || !sel.order.is_empty() {
                return Ok(None);
            }
            match self.prepared_narrow(join)? {
                Some(right) => {
                    let def = secantus_pgplan::join_output_def(join, &|n| self.lookup(n))
                        .map_err(|e| Self::err(&e))?;
                    (Source::Narrow(join, right), def)
                }
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        let skip = usize::try_from(sel.offset).unwrap_or(0);
        let limit = sel
            .limit
            .map(|l| usize::try_from(l.max(0)).unwrap_or(usize::MAX));
        let cap = limit.map(|l| l.saturating_add(skip));
        let top_k = if sel.order.is_empty() {
            None
        } else {
            cap.filter(|c| *c <= 100_000)
        };
        let mut runs = crate::external_sort::RunBuilder::new(&sel.order, top_k, JOIN_BATCH);
        // With no ORDER BY the runs are only a queue between the join and
        // the client, and hold what `work_mem` allows (counted as the
        // memory the rows take), as PostgreSQL's operators spill past it:
        // 16 MB of rows estimated so, with the allocator's slack, rose a
        // four-table select's RSS 64 to 72 MB on a busy runner (RP-1227).
        if sel.order.is_empty() {
            runs = runs.with_run_bytes(self.kb_setting("work_mem", 4096).saturating_mul(1024));
        }
        // An ORDER BY with no LIMIT is PostgreSQL's unbounded Sort over the
        // join: its tuple is the select list, then each key it does not
        // name (`prepare_sort_from_pathkeys`) -- a column, or an
        // expression's value as a column of its type, after which a
        // column is laid out as a computed one too, keeping the target
        // list's order -- and it spills and merges as tuplesort does with
        // `work_mem` (RP-1227, RP-2127). One pass-by-value column on one
        // key is a datum sort, which keeps no tuples.
        let sort_tuple = (!sel.order.is_empty() && limit.is_none())
            .then(|| crate::join_analyze::SortTuple::of(sel, &def, true))
            .flatten();
        // The fields such a sort keeps of each row, as PostgreSQL's keeps
        // only its tuple: those, a timestamp's hidden remainder beside it,
        // and the row id a cursor reads.
        let keep: Option<std::collections::HashSet<String>> = sort_tuple.as_ref().map(|t| {
            t.fields()
                .flat_map(|f| [f.clone(), secantus_pgplan::companion_field(f)])
                .collect()
        });
        if sort_tuple.is_some() {
            runs = runs.with_tuplesort(self.kb_setting("work_mem", 4096));
        }
        let mut pushed = 0usize;
        let empty = secantus_core::vars::Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(&sel.filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let mut sink = |docs: Vec<Document>| -> PgWireResult<bool> {
            self.check_cancel()?;
            for mut d in docs {
                if !sel.filter.is_empty()
                    && !secantus_core::query::matches(&d, &sel.filter, &empty, None)
                        .unwrap_or(false)
                {
                    continue;
                }
                if let Some(residual) = sel.residual.as_ref() {
                    let v =
                        secantus_pgplan::apply_row_expr(residual, &d).map_err(|e| Self::err(&e))?;
                    if v != Bson::Boolean(true) {
                        continue;
                    }
                }
                // Each expression key, computed into the row the sort keeps
                // (`materialise_order_exprs`).
                for k in &sel.order {
                    if let Some(expr) = k.expr.as_ref() {
                        let v =
                            secantus_pgplan::sort_key_value(expr, &d).map_err(|e| Self::err(&e))?;
                        d.insert(k.field.clone(), v);
                    }
                }
                // With no ORDER BY the runs are only a queue, bounded by the
                // memory its rows take. An unbounded sort counts each row's
                // tuple as tuplesort does: the projected datums laid out
                // whole, where a value the table toasts would be a pointer
                // (not modelled). A bounded one past the top-k counts a run
                // encoded.
                let bytes = match &sort_tuple {
                    None if sel.order.is_empty() => document_mem_bytes(&d),
                    None => bson::to_vec(&d).map_or(0, |b| b.len()),
                    Some(t) => t
                        .space(&d)
                        .unwrap_or_else(|| bson::to_vec(&d).map_or(0, |b| b.len())),
                };
                let d = match &keep {
                    Some(keep) => d
                        .into_iter()
                        .filter(|(k, _)| keep.contains(k) || k == "_id" || k.starts_with("_id."))
                        .collect(),
                    None => d,
                };
                runs.push(d, bytes).map_err(crate::external_sort::error)?;
                pushed += 1;
            }
            // Without an ORDER BY the first OFFSET + LIMIT rows are the
            // answer: stop reading.
            Ok(!(sel.order.is_empty() && cap.is_some_and(|c| pushed >= c)))
        };
        match source {
            Source::General(p) => self.feed_join(p, &mut sink)?,
            Source::Narrow(join, right) => self.feed_narrow(join, right, &mut sink)?,
        }
        // Its index scans mark the dead entries they met (RP-1572).
        self.class_join_scanned(sel)?;
        let sorted = runs
            .finish(skip, limit, None)
            .map_err(crate::external_sort::error)?;
        let schema = Arc::new(self.row_schema(&def, &sel.columns, &sel.casts));
        let fields: Vec<String> = sel.columns.iter().map(|(_, f)| f.clone()).collect();
        let source = self.sorted_stream(sorted);
        let source = source.flat_map(|item| match item {
            Ok(docs) => stream::iter(docs.into_iter().map(Ok)).boxed(),
            Err(e) => stream::iter(vec![Err(e)]).boxed(),
        });
        self.streamed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(Response::Query(self.project_stream(
            source.boxed(),
            schema,
            fields,
            sel.casts.clone(),
            env,
        ))))
    }

    /// An aggregate's input when it is a join this streams, or plain
    /// subqueries over one: the joined rows through each subquery's WHERE
    /// and select list, then the aggregate's WHERE. `None` where the
    /// materialised path applies.
    pub(crate) fn join_aggregate_source<'a>(
        &self,
        agg: &'a secantus_pgplan::Aggregate,
    ) -> PgWireResult<Option<JoinFeed<'a>>> {
        let mut layers = Vec::new();
        let source = if let Some(join) = agg.join.as_ref() {
            self.narrow_source(join)?
        } else if let Some(sub) = agg.sub.as_ref() {
            let mut at: &SubSource = sub;
            loop {
                let Statement::Select(sel) = at.plan.as_ref() else {
                    break self
                        .prepared_join_rows(&at.plan, true)?
                        .map(FeedSource::General);
                };
                if !plain_projection(sel) {
                    return Ok(None);
                }
                if let Some(inner) = sel.sub.as_ref() {
                    layers.push(self.feed_layer(sel, &inner.def, at));
                    at = inner;
                } else if let Some(join) = sel.join.as_ref() {
                    let def = secantus_pgplan::join_output_def(join, &|n| self.lookup(n))
                        .map_err(|e| Self::err(&e))?;
                    layers.push(self.feed_layer(sel, &def, at));
                    break self.narrow_source(join)?;
                } else {
                    return Ok(None);
                }
            }
        } else {
            None
        };
        // Innermost first, as the rows pass through them.
        layers.reverse();
        Ok(source.map(|source| JoinFeed {
            source,
            layers,
            filter: &agg.filter,
        }))
    }

    fn narrow_source<'a>(
        &self,
        join: &'a secantus_pgplan::JoinSelect,
    ) -> PgWireResult<Option<FeedSource<'a>>> {
        Ok(self
            .prepared_narrow(join)?
            .map(|right| FeedSource::Narrow(join, right)))
    }

    /// The layer `sel`, reading `input`'s columns, makes of `sub`.
    fn feed_layer<'a>(
        &self,
        sel: &'a secantus_pgplan::Select,
        input: &TableDef,
        sub: &'a SubSource,
    ) -> FeedLayer<'a> {
        FeedLayer {
            sel,
            schema: self.row_schema(input, &sel.columns, &sel.casts),
            fields: sub_fields(&sub.def, Some(&sub.unread)),
            in_sets: secantus_core::query::InSets::prepare(&sel.filter),
        }
    }

    /// A batch of a layer's input rows as its output rows, computed as
    /// `select_docs` and `materialise_sub_cells` compute them.
    fn apply_layer(
        &self,
        layer: &FeedLayer<'_>,
        docs: Vec<Document>,
        tz: &secantus_pgplan::TimeZoneSetting,
    ) -> PgWireResult<Vec<Document>> {
        let sel = layer.sel;
        let empty = secantus_core::vars::Vars::new();
        let _in_sets = secantus_core::query::InSetsGuard::install(&layer.in_sets);
        let mut out = Vec::with_capacity(docs.len());
        for d in docs {
            if !sel.filter.is_empty()
                && !secantus_core::query::matches(&d, &sel.filter, &empty, None).unwrap_or(false)
            {
                continue;
            }
            if let Some(residual) = sel.residual.as_ref() {
                let v = secantus_pgplan::apply_row_expr(residual, &d).map_err(|e| Self::err(&e))?;
                if v != Bson::Boolean(true) {
                    continue;
                }
            }
            let cells = sel
                .columns
                .iter()
                .enumerate()
                .map(|(i, (_, field))| {
                    let cast = sel.casts.get(i).and_then(|c| c.as_ref());
                    resolve_select_cell(&d, i, field, cast, layer.schema[i].datatype(), tz)
                })
                .collect::<PgWireResult<Vec<_>>>()?;
            out.push(sub_row(&layer.fields, cells));
        }
        Ok(out)
    }

    /// Run a [`JoinFeed`], handing its rows on as documents.
    pub(crate) fn run_join_feed(
        &self,
        feed: &mut JoinFeed<'_>,
        sink: &mut dyn FnMut(RowBatch) -> bool,
    ) -> PgWireResult<()> {
        let source = std::mem::replace(&mut feed.source, FeedSource::Done);
        let (layers, filter) = (&feed.layers, feed.filter);
        let tz = self.session_timezone();
        let empty = secantus_core::vars::Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(filter);
        let mut through = |mut docs: Vec<Document>| -> PgWireResult<bool> {
            for layer in layers {
                docs = self.apply_layer(layer, docs, &tz)?;
            }
            if !filter.is_empty() {
                let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
                docs.retain(|d| {
                    secantus_core::query::matches(d, filter, &empty, None).unwrap_or(false)
                });
            }
            Ok(sink(RowBatch::Docs(docs)))
        };
        let run = || match source {
            FeedSource::General(prepared) => self.feed_join(prepared, &mut through),
            FeedSource::Narrow(join, right) => self.feed_narrow(join, right, &mut through),
            FeedSource::Spooled(mut rows) => loop {
                self.check_cancel()?;
                let batch = rows.next_batch(JOIN_BATCH)?;
                if batch.is_empty() || !through(batch)? {
                    return Ok(());
                }
            },
            FeedSource::Done => Ok(()),
        };
        if layers.is_empty() {
            run()
        } else {
            // A subquery's select list runs as `rows_with_schema` runs it.
            self.with_executor_hooks(run)
        }
    }
}

/// A select that only filters and projects its source's rows, each on its
/// own: one a join's rows can pass through a batch at a time.
fn plain_projection(sel: &secantus_pgplan::Select) -> bool {
    sel.windows.is_empty()
        && sel.series.is_none()
        && sel.distinct == secantus_pgplan::Distinct::None
        && sel.order.is_empty()
        && sel.limit.is_none()
        && sel.offset == 0
        && !sel.with_ties
        && sel.lock.is_none()
        && sel.lock_clauses.is_empty()
}

/// Where a [`JoinFeed`]'s rows come from.
enum FeedSource<'a> {
    General(Prepared<'a>),
    Narrow(&'a secantus_pgplan::JoinSelect, NarrowRight),
    /// Rows read back from a spool, already through any WHERE.
    Spooled(crate::grace_join::SpoolReader),
    /// Already run.
    Done,
}

/// A plain subquery between a join and the aggregate reading it.
struct FeedLayer<'a> {
    sel: &'a secantus_pgplan::Select,
    schema: Vec<pgwire::api::results::FieldInfo>,
    fields: Vec<Option<(String, &'a Column)>>,
    in_sets: secantus_core::query::InSets,
}

/// A join prepared as an aggregate's input (see `join_aggregate_source`).
pub(crate) struct JoinFeed<'a> {
    source: FeedSource<'a>,
    /// The subqueries over the join, innermost first.
    layers: Vec<FeedLayer<'a>>,
    /// The aggregate's own WHERE.
    filter: &'a Document,
}

impl JoinFeed<'_> {
    /// A feed of rows read back from a spool, already through any WHERE.
    pub(crate) fn spooled(rows: crate::grace_join::SpoolReader) -> JoinFeed<'static> {
        static EMPTY: std::sync::OnceLock<Document> = std::sync::OnceLock::new();
        JoinFeed {
            source: FeedSource::Spooled(rows),
            layers: Vec::new(),
            filter: EMPTY.get_or_init(Document::new),
        }
    }
}

/// Rows handed to the bounded aggregates: stored blobs from a table scan,
/// or documents already built (a join's rows -- encoding them only to
/// decode them again cost batch 65 a fifth of an aggregate over a join).
pub(crate) enum RowBatch {
    Blobs(Vec<Vec<u8>>),
    Docs(Vec<Document>),
}

impl RowBatch {
    /// The documents.
    pub(crate) fn into_docs(self) -> PgWireResult<Vec<Document>> {
        match self {
            RowBatch::Blobs(blobs) => blobs
                .iter()
                .map(|b| {
                    decode_row(b).map_err(|e| PgHandler::storage_err("could not decode a row", e))
                })
                .collect(),
            RowBatch::Docs(docs) => Ok(docs),
        }
    }

    /// Each document with its size in bytes.
    pub(crate) fn into_sized_docs(self) -> PgWireResult<Vec<(Document, usize)>> {
        match self {
            RowBatch::Blobs(blobs) => blobs
                .iter()
                .map(|b| {
                    decode_row(b)
                        .map(|d| (d, b.len()))
                        .map_err(|e| PgHandler::storage_err("could not decode a row", e))
                })
                .collect(),
            RowBatch::Docs(docs) => Ok(docs
                .into_iter()
                .map(|d| {
                    let n = doc_bytes(&d);
                    (d, n)
                })
                .collect()),
        }
    }
}

/// About the BSON size of `d`, without encoding it.
pub(crate) fn doc_bytes(d: &Document) -> usize {
    fn value(v: &Bson) -> usize {
        match v {
            Bson::String(s) => s.len() + 5,
            Bson::Document(d) => doc_bytes(d),
            Bson::Array(a) => 5 + a.iter().map(|v| 4 + value(v)).sum::<usize>(),
            Bson::Binary(b) => b.bytes.len() + 5,
            Bson::Decimal128(_) => 16,
            Bson::RegularExpression(r) => r.pattern.len() + r.options.len() + 2,
            Bson::JavaScriptCode(c) => c.len() + 5,
            Bson::Symbol(s) => s.len() + 5,
            _ => 8,
        }
    }
    5 + d.iter().map(|(k, v)| k.len() + 2 + value(v)).sum::<usize>()
}

/// An allocation, rounded to the allocator's 16-byte size classes.
fn alloc_bytes(n: usize) -> usize {
    n.div_ceil(16) * 16
}

/// The entries a document of `n` has room for, and its hash table's
/// buckets: `indexmap` reserves as many entries as the table can index
/// before it grows, 3 of 4 buckets, then 7 of every 8 (`hashbrown`'s
/// `capacity_to_buckets`). A document of one entry takes the room of three.
fn document_room(n: usize) -> (usize, usize) {
    match n {
        0 => (0, 0),
        1..=3 => (3, 4),
        4..=7 => (7, 8),
        _ => {
            let buckets = (n * 8).div_ceil(7).next_power_of_two();
            (buckets / 8 * 7, buckets)
        }
    }
}

/// About the memory a decoded document takes, its heap included: what a
/// bound on documents HELD counts. Its encoded size ([`doc_bytes`]) is many
/// times less, as every entry is a key, a value, a hash and an index slot,
/// and there is room for more entries than it has ([`document_room`],
/// RP-1227).
pub(crate) fn document_mem_bytes(d: &Document) -> usize {
    use std::mem::size_of;
    let (entries, buckets) = document_room(d.len());
    // Each entry is the key `String`, the value and its hash; each bucket
    // an index and a control byte.
    size_of::<Document>()
        + alloc_bytes(entries * (size_of::<String>() + size_of::<Bson>() + size_of::<usize>()))
        + alloc_bytes(buckets * (size_of::<usize>() + 1))
        + d.iter()
            .map(|(k, v)| alloc_bytes(k.len()) + value_mem_bytes(v))
            .sum::<usize>()
}

/// About the heap memory a decoded value points at (see
/// [`document_mem_bytes`]).
pub(crate) fn value_mem_bytes(v: &Bson) -> usize {
    match v {
        Bson::String(s) | Bson::JavaScriptCode(s) | Bson::Symbol(s) => alloc_bytes(s.len()),
        Bson::Document(d) => document_mem_bytes(d),
        Bson::Array(a) => {
            alloc_bytes(a.len() * std::mem::size_of::<Bson>())
                + a.iter().map(value_mem_bytes).sum::<usize>()
        }
        Bson::Binary(b) => alloc_bytes(b.bytes.len()),
        Bson::RegularExpression(r) => alloc_bytes(r.pattern.len()) + alloc_bytes(r.options.len()),
        Bson::JavaScriptCodeWithScope(c) => {
            alloc_bytes(c.code.len()) + document_mem_bytes(&c.scope)
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row of two `int` and two `text` columns is held decoded at many
    /// times its encoded size; a bound on values held counts the former.
    #[test]
    fn a_held_document_counts_more_than_its_encoding() {
        let row = bson::doc! {
            "e\u{1f}a": 7_i32,
            "e\u{1f}b": "v7",
            "f\u{1f}a": 3_i32,
            "f\u{1f}b": "v3",
        };
        let encoded = doc_bytes(&row);
        let held = value_mem_bytes(&Bson::Document(row.clone()));
        assert!(held >= 8 * encoded, "held {held}, encoded {encoded}");
        // One entry takes the room of three, and a fourth that of seven.
        let of = |n: i32| {
            let d: Document = (0..n).map(|i| (i.to_string(), Bson::Int32(i))).collect();
            document_mem_bytes(&d)
        };
        let key = alloc_bytes(1);
        assert_eq!(of(1) + 2 * key, of(3));
        assert!(of(4) > of(3) + 3 * std::mem::size_of::<Bson>());
        assert_eq!([7, 8, 14, 15].map(|n| document_room(n).0), [7, 14, 14, 28]);
        // Nested values count their own entries and heap.
        assert!(value_mem_bytes(&Bson::Document(bson::doc! { "r": row })) > held);
    }
}
