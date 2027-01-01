//! pgvector's access methods (0.6.0): building an `hnsw` index, keeping it
//! through the statements that rebuild one, and choosing it for the ORDER BY
//! it answers. The graph is the storage's (`secantus_storage::vector_index`).

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bson::Document;
use pgwire::api::results::{Response, Tag};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgcatalog::TableDef;
use secantus_pgplan::costsize::index_pages_fetched;
use secantus_pgplan::joins::{JoinKind, JoinNode, SEP};
use secantus_pgplan::vector::{
    normalised, residual_quals, row_expression_sql, Distance, IndexParameters, NearestOrder,
};
use secantus_pgplan::{Distinct, Nulls, OrderKey, Select, Statement};
use secantus_storage::vector_index::{
    with_vector_build, Metric, VectorBuild, VectorIndex, DEFAULT_EF_SEARCH, VECTOR_OPT,
};
use secantus_storage::StorageError;

use crate::explain::{ChooseScan, PlanNode};
use crate::scan_estimate::{
    bounded_sort_estimate, limit_estimate, presorted_wins, sort_key_cost, target_cost, Estimate,
    PathWant, DISABLE_COST,
};
use crate::PgHandler;

/// `MIN_PARALLEL_TABLE_SCAN_SIZE`'s memory rule: a parallel build has 32 MB
/// for each process (`plan_create_index_workers`).
const MEMORY_PER_PROCESS: usize = 32 << 20;

fn metric(distance: Distance) -> Metric {
    match distance {
        Distance::L2 => Metric::L2,
        Distance::NegativeInnerProduct => Metric::InnerProduct,
        Distance::Cosine => Metric::Cosine,
    }
}

fn stored_ctid(row: &[u8]) -> Option<i64> {
    bson::RawDocument::from_bytes(row)
        .ok()?
        .get_i64("__sys_ctid")
        .ok()
}

/// Take the vector `field` out of a stored row that need not be decoded with
/// it.
fn take_vector(row: &mut Vec<u8>, field: &str) {
    let value = match bson::RawDocument::from_bytes(row).map(|d| d.get(field)) {
        Ok(Ok(Some(bson::RawBsonRef::Binary(b)))) => b.bytes.as_ptr_range(),
        _ => return,
    };
    let at = row.as_ptr() as usize;
    let (from, to) = (value.start as usize - at, value.end as usize - at);
    // Its type, its name and NUL, its length and its subtype.
    let Some(start) = from.checked_sub(1 + field.len() + 1 + 4 + 1) else {
        return;
    };
    let named = row[start + 1..].starts_with(field.as_bytes());
    if row[start] != bson::spec::ElementType::Binary as u8 || !named {
        return;
    }
    row.drain(start..to);
    let len = row.len() as i32;
    row[..4].copy_from_slice(&len.to_le_bytes());
}

/// A vector index taken from its table while the rows are rewritten.
pub(crate) struct TakenIndex {
    name: String,
    key_spec: Document,
    options: Document,
}

/// An index scan that answers a SELECT's ORDER BY: the rows of the vectors
/// nearest to a constant one.
#[derive(Clone)]
pub(crate) struct NearestScan {
    pub index: String,
    oid: i64,
    query: Vec<u8>,
    dimensions: usize,
    /// The column indexed, unless it is an expression.
    field: Option<String>,
    /// The index's predicate implies the WHERE, which no row is tested by.
    implied: bool,
    predicate: Option<String>,
    /// The scan's estimate, and its width where the table's is modelled.
    pub estimate: Option<Estimate>,
}

impl NearestScan {
    /// The conditions of the WHERE its rows are tested by: not those the
    /// index's predicate implies.
    pub(crate) fn tested<Q: Clone>(&self, quals: &[(String, Q)]) -> Vec<(String, Q)> {
        let holds = |(qual, _): &&(String, Q)| {
            let implied = |p: &String| secantus_pgplan::predicate_implied(p, qual);
            !self.implied && !self.predicate.as_ref().is_some_and(implied)
        };
        quals.iter().filter(holds).cloned().collect()
    }

    /// Its node, for `scan`, the scan of the table a Sort would read.
    pub(crate) fn node(&self, sel: &Select, scan: &PlanNode, key: Option<String>) -> PlanNode {
        let table = scan
            .name
            .split_once(" on ")
            .map_or_else(|| sel.table.clone(), |(_, t)| t.to_string());
        let mut node = PlanNode::new(format!("Index Scan using {} on {table}", self.index));
        node.props = scan.props.clone();
        node.props.retain(|(k, _)| k != "Index Name");
        node.props
            .insert(0, ("Index Name".into(), self.index.clone()));
        let key = key.unwrap_or_else(|| sel.order[0].field.clone());
        node.details.push(("Order By".into(), key));
        if !self.implied {
            let filter = scan.details.iter().filter(|(k, _)| k == "Filter");
            node.details.extend(filter.cloned());
        }
        node.estimate = self.estimate;
        node
    }
}

/// The scan chosen for a query, and what it was chosen under.
pub(crate) struct Priced {
    state: (u64, u64, u32),
    indexes: Arc<Vec<Document>>,
    database: String,
    /// Without its order and its select list's expressions.
    sel: Select,
    /// Without its vector.
    order: NearestOrder,
    scan: NearestScan,
}

impl Priced {
    fn is_for(&self, sel: &Select, order: &NearestOrder, database: &str) -> bool {
        let NearestOrder {
            distance,
            query: _,
            field,
            expression,
            from_subquery,
        } = order;
        self.database == database
            && self.sel.table == sel.table
            && self.sel.columns == sel.columns
            && self.sel.filter == sel.filter
            && self.sel.residual == sel.residual
            && (self.sel.limit, self.sel.offset) == (sel.limit, sel.offset)
            && (self.order.distance, self.order.from_subquery) == (*distance, *from_subquery)
            && (&self.order.field, &self.order.expression) == (field, expression)
    }
}

/// `GetScanValue`: NULL is searched for as the zero vector.
fn query_of(order: &NearestOrder, dimensions: usize) -> Vec<u8> {
    let given = order.query.clone();
    given.unwrap_or_else(|| vec![0; dimensions * 4])
}

/// A table of a join, read by the index that has its rows in the order of
/// the ORDER BY's distance.
pub(crate) struct NearestLeaf {
    pub alias: String,
    /// The scan of the table alone.
    pub sel: Select,
    pub nearest: NearestScan,
    /// The distance as EXPLAIN prints it.
    key: String,
}

/// Draw `leaf`'s scan in the place of the one `node`'s join has.
pub(crate) fn draw_leaf(node: &mut PlanNode, leaf: &NearestLeaf) {
    let own = |n: &PlanNode| {
        let name = n.name.rsplit(' ').next();
        n.name.contains(" on ") && name == Some(leaf.alias.as_str())
    };
    if own(node) {
        *node = leaf.nearest.node(&leaf.sel, node, Some(leaf.key.clone()));
        return;
    }
    for child in &mut node.children {
        draw_leaf(child, leaf);
    }
}

/// The scan of the table `key` is a column of, and the field it is stored
/// in, where every row of the join has one of its rows.
fn leaf_of<'a>(node: &'a JoinNode, key: &str) -> Option<(&'a Select, String)> {
    match node {
        JoinNode::Join {
            kind, left, right, ..
        } => {
            let of = |n: &'a JoinNode, whole: bool| leaf_of(n, key).filter(|_| whole);
            of(left, matches!(kind, JoinKind::Inner | JoinKind::Left))
                .or_else(|| of(right, matches!(kind, JoinKind::Inner | JoinKind::Right)))
        }
        JoinNode::Leaf { plan, columns, .. } => {
            let (_, field) = columns.iter().find(|(k, _)| k == key)?;
            match plan.as_ref() {
                Statement::Select(s) if plain_scan(s) => Some((s, field.clone())),
                _ => None,
            }
        }
        JoinNode::Lateral { .. } => None,
    }
}

/// Does `sel` return every row its WHERE keeps of one stored table?
fn plain_scan(sel: &Select) -> bool {
    sel.sub.is_none()
        && sel.join.is_none()
        && sel.series.is_none()
        && sel.order.is_empty()
        && sel.windows.is_empty()
        && sel.distinct == Distinct::None
        && sel.limit.is_none()
        && sel.offset == 0
        && sel.lock.is_none()
}

fn leaf_plan<'a>(node: &'a mut JoinNode, alias: &str) -> Option<&'a mut Select> {
    match node {
        JoinNode::Join { left, right, .. } => match leaf_plan(left, alias) {
            Some(of) => Some(of),
            None => leaf_plan(right, alias),
        },
        JoinNode::Leaf { plan, columns, .. } => {
            let own = columns.first()?.0.split(SEP).next() == Some(alias);
            match plan.as_mut() {
                Statement::Select(s) if own => Some(s),
                _ => None,
            }
        }
        JoinNode::Lateral { .. } => None,
    }
}

/// How EXPLAIN's statement scans its tables, those of the statements inside
/// it by a vector index where that is their order.
pub(crate) struct NestedScans<'a> {
    pub of: &'a PgHandler,
    /// The statement itself, which EXPLAIN prices and draws apart.
    pub top: &'a Statement,
    pub index: &'a dyn Fn(&str, &Document) -> Option<String>,
}

impl ChooseScan for NestedScans<'_> {
    fn index(&self, table: &str, filter: &Document) -> Option<String> {
        (self.index)(table, filter)
    }

    fn ordered(&self, sel: &Select, scan: &PlanNode) -> Option<PlanNode> {
        if matches!(self.top, Statement::Select(top) if std::ptr::eq(top, sel)) {
            return None;
        }
        let nearest = self.of.nearest_scan(sel)?;
        Some(nearest.node(sel, scan, self.of.computed_order_key(sel)))
    }

    fn computed_key(&self, sel: &Select, key: &OrderKey) -> Option<String> {
        let def = self.of.lookup(&sel.table)?;
        secantus_pgplan::vector::explain_key(key.expr.as_ref()?, &def, false)
    }
}

/// `hnswcostestimate`: the cost of a search in an index of `pages` pages and
/// `tuples` entries, all of it paid before the first row.
fn search_cost(m: usize, tuples: f64, pages: f64) -> f64 {
    const RANDOM_PAGE_COST: f64 = 4.0;
    const CPU_INDEX_TUPLE_COST: f64 = 0.005;
    const CPU_OPERATOR_COST: f64 = 0.0025;
    let ml = 1.0 / (m as f64).ln();
    let entry_level = ((-(1.0 / tuples).ln()).trunc() * ml).trunc();
    // `genericcostestimate`, of one ORDER BY operator and no qual.
    let read = ((entry_level + 2.0) * m as f64).min(tuples).max(1.0);
    let read_pages = if pages > 1.0 && tuples > 1.0 {
        (read * pages / tuples).ceil()
    } else {
        1.0
    };
    read_pages * RANDOM_PAGE_COST + read * (CPU_INDEX_TUPLE_COST + CPU_OPERATOR_COST)
}

/// The pages pgvector's own layout takes for `nodes` vectors: each an
/// element tuple and a neighbour tuple, on one page where both fit.
fn index_pages(nodes: f64, dimensions: usize, m: usize) -> f64 {
    let maxalign = |n: usize| n.div_ceil(8) * 8;
    // `HNSW_MAX_SIZE`, and a line pointer for each tuple.
    const USABLE: usize = 8192 - 24 - 8;
    let element = maxalign(72 + 8 + 4 * dimensions) + 4;
    // The mean over the levels, each `1 / m` as likely as the one below.
    let links = 2.0 + 1.0 / (m as f64 - 1.0);
    let neighbours = maxalign(4 + (links * m as f64 * 6.0) as usize) + 4;
    let per_page = USABLE / (element + neighbours);
    1.0 + if per_page > 0 {
        (nodes / per_page as f64).ceil()
    } else {
        nodes + (nodes / (USABLE / neighbours).max(1) as f64).ceil()
    }
}

impl PgHandler {
    /// The first ORDER BY key of `sel`, a computed one, as EXPLAIN prints it.
    pub(crate) fn computed_order_key(&self, sel: &Select) -> Option<String> {
        let def = self.lookup(&sel.table)?;
        secantus_pgplan::vector::explain_key(sel.order.first()?.expr.as_ref()?, &def, true)
    }

    /// The index scan PostgreSQL's planner takes for `sel`: over one table,
    /// ordered by the distance to a constant vector alone, where that is
    /// cheaper than sorting the rows of the cheapest other scan.
    pub(crate) fn nearest_scan(&self, sel: &Select) -> Option<NearestScan> {
        if sel.sub.is_some() {
            return None;
        }
        self.nearest_scan_for(sel, &Self::nearest_order(sel)?)
    }

    /// Does an index answer `sel`? The scan is kept for
    /// [`Self::chosen_nearest`], which reads it next.
    pub(crate) fn choose_nearest(&self, sel: &Select) -> bool {
        let chosen = self.nearest_scan(sel);
        let answers = chosen.is_some();
        *self
            .nearest_choice
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = chosen.map(|scan| (sel.clone(), scan));
        answers
    }

    /// [`Self::nearest_scan`], or the one just chosen for the same query.
    pub(crate) fn chosen_nearest(&self, sel: &Select) -> Option<NearestScan> {
        let kept = self
            .nearest_choice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let kept = kept.filter(|(of, scan)| {
            of == sel
                && self
                    .storage
                    .list_indexes_shared(self.db(), &sel.table)
                    .is_ok_and(|all| all.iter().any(|ix| ix.get_i64("sqlOid") == Ok(scan.oid)))
        });
        kept.map(|(_, scan)| scan)
            .or_else(|| self.nearest_scan(sel))
    }

    /// The distance `sel` orders its rows by, and nothing else, where an
    /// index could answer it.
    fn nearest_order(sel: &Select) -> Option<NearestOrder> {
        let [key] = sel.order.as_slice() else {
            return None;
        };
        if !key.ascending
            || key.nulls != Nulls::Last
            || sel.join.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            || sel.distinct != Distinct::None
            || sel.with_ties
            || sel.offset < 0
        {
            return None;
        }
        // A distance to a NULL written out is folded to one, which orders
        // nothing.
        NearestOrder::of(key.expr.as_ref()?).filter(|o| o.query.is_some() || o.from_subquery)
    }

    /// The scan priced last serves the same query for another vector, as a
    /// prepared statement's generic plan does, until the catalog, the
    /// settings or the table's size change.
    fn nearest_scan_for(&self, sel: &Select, order: &NearestOrder) -> Option<NearestScan> {
        // The table first: it is found with no lock held.
        let blocks = self.heap_blocks(&sel.table).ok()?;
        let generation = {
            let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            settings.generation()
        };
        let catalog = &crate::catalog_cache().version;
        let catalog = catalog.load(std::sync::atomic::Ordering::SeqCst);
        let state = (catalog, generation, blocks);
        let stored = self
            .storage
            .list_indexes_shared(self.db(), &sel.table)
            .ok()?;
        let last = |priced: &Mutex<Option<Priced>>| {
            let priced = priced.lock().unwrap_or_else(|e| e.into_inner());
            let same = priced
                .as_ref()
                .filter(|p| p.state == state && Arc::ptr_eq(&p.indexes, &stored))
                .filter(|p| p.is_for(sel, order, self.db()))?;
            Some(NearestScan {
                query: query_of(order, same.scan.dimensions),
                ..same.scan.clone()
            })
        };
        // An index the transaction built over rows its snapshot does not see
        // answers none of its queries (PostgreSQL's `indcheckxmin`).
        let within = |ix: &Document| {
            ix.get_str("name").is_ok_and(|name| {
                self.storage
                    .index_within_snapshot(self.db(), &sel.table, name)
            })
        };
        let past = !stored
            .iter()
            .filter(|ix| ix.contains_key(VECTOR_OPT))
            .all(within);
        if past {
            let readable: Vec<Document> = stored.iter().filter(|ix| within(ix)).cloned().collect();
            return self.price_nearest(sel, order, &readable);
        }
        // Its own uncommitted changes to the catalog have no version.
        let shared = self.pending.tables_ref().is_empty() && self.pending.types_ref().is_empty();
        if let Some(scan) = shared.then(|| last(&self.nearest_priced)).flatten() {
            return Some(scan);
        }
        let scan = self.price_nearest(sel, order, &stored)?;
        if shared {
            let mut priced = self
                .nearest_priced
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *priced = Some(Priced {
                state,
                indexes: stored,
                database: self.db().to_string(),
                sel: Select {
                    order: Vec::new(),
                    casts: Vec::new(),
                    ..sel.clone()
                },
                order: NearestOrder {
                    query: None,
                    ..order.clone()
                },
                scan: scan.clone(),
            });
        }
        Some(scan)
    }

    fn price_nearest(
        &self,
        sel: &Select,
        order: &NearestOrder,
        stored: &[Document],
    ) -> Option<NearestScan> {
        let mut candidates = stored
            .iter()
            .filter_map(|ix| self.answering(sel, order, ix))
            .peekable();
        candidates.peek()?;
        let def = self.lookup(&sel.table)?;
        // A partitioned table's rows are its root's, whose index would be
        // searched for every partition at once.
        if crate::partition::is_partitioned(&def) || crate::partition::parent_of(&def).is_some() {
            return None;
        }
        let (rel, other) = self.sorted_scan(sel, order.field.as_deref())?;
        let (pages, tuples) = rel;
        let rows = other.2;
        let residual = sel.residual.as_ref().map_or(0, |r| {
            residual_quals(r, &def).map_or(1, |q| q.iter().map(|q| q.operators).sum())
        });
        let quals = sel.filter.len() as f64 + f64::from(residual);
        let scan = |name: &str, ix: &VectorIndex| -> Estimate {
            let of_index = self
                .vector_pages(&sel.table, name, ix)
                .unwrap_or_else(|_| index_pages(tuples, ix.dimensions, ix.m));
            let search = search_cost(ix.m, tuples, of_index);
            let mut startup = search;
            let run = index_pages_fetched(tuples, pages) * 4.0 + (0.01 + 0.0025 * quals) * tuples;
            if self.setting_is("enable_indexscan", "off") {
                startup += DISABLE_COST;
            }
            (startup, startup + run + 0.0025 * rows, rows, other.3)
        };
        let limited = |e: Estimate| match sel.limit {
            None if sel.offset == 0 => e,
            limit => limit_estimate(e, sel.offset, limit.map_or(0, |n| n.max(1))),
        };
        let ((name, oid, ix, implied), estimate) = candidates
            .map(|c| {
                let e = scan(&c.0, &c.2);
                (c, e)
            })
            .min_by(|a, b| a.1 .1.total_cmp(&b.1 .1))?;
        let (startup, total, ..) = limited(estimate);
        let bound = sel.limit.map_or(-1.0, |n| (sel.offset + n.max(1)) as f64);
        let sort = bounded_sort_estimate(other, self.sort_gucs(), bound);
        if !presorted_wins((startup, total), limited(sort)) {
            return None;
        }
        Some(NearestScan {
            index: name,
            oid,
            implied,
            predicate: stored
                .iter()
                .find(|d| d.get_i64("sqlOid") == Ok(oid))
                .and_then(|d| d.get_str("sqlPredicate").ok())
                .map(str::to_string),
            dimensions: ix.dimensions,
            field: order.field.clone(),
            query: query_of(order, ix.dimensions),
            estimate: Some(estimate),
        })
    }

    /// Where a LIMIT is over a join ordered by a distance in one of its
    /// tables, which no outer join may leave without a row: that table's
    /// index scan, as the outer side of a nested loop would have it.
    pub(crate) fn nearest_leaf(&self, sel: &Select) -> Option<NearestLeaf> {
        let Statement::JoinRows(join) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        if sel.limit.is_none() || !sel.lock_clauses.is_empty() {
            return None;
        }
        let mut order = Self::nearest_order(sel)?;
        let key = order.field.take()?;
        let (leaf, field) = leaf_of(&join.tree, &key)?;
        order.expression = String::new();
        order.field = Some(field);
        let mut scan = leaf.clone();
        // As many of its rows as the LIMIT's take, where the other tables'
        // conditions keep a like share of each.
        let kept = self.share_kept(&join.tree, &key);
        let wanted = (sel.limit? + sel.offset).max(1) as f64 / kept;
        scan.limit = Some(wanted.min(1e15).ceil() as i64);
        let nearest = self.nearest_scan_for(&scan, &order)?;
        scan.limit = None;
        let def = self.lookup(&scan.table)?;
        let column = def
            .columns
            .iter()
            .find(|c| Some(c.field()) == order.field)?;
        Some(NearestLeaf {
            alias: key.split(SEP).next()?.to_string(),
            key: order.over(&column.name),
            sel: scan,
            nearest,
        })
    }

    /// The share of the rows of `key`'s table that the inner-joined tables'
    /// own conditions keep.
    fn share_kept(&self, node: &JoinNode, key: &str) -> f64 {
        match node {
            JoinNode::Join {
                kind, left, right, ..
            } => {
                let side = |n: &JoinNode, inner: bool| {
                    if inner || leaf_of(n, key).is_some() {
                        self.share_kept(n, key)
                    } else {
                        1.0
                    }
                };
                side(left, matches!(kind, JoinKind::Inner | JoinKind::Left))
                    * side(right, matches!(kind, JoinKind::Inner | JoinKind::Right))
            }
            JoinNode::Leaf { plan, columns, .. } => {
                let Statement::Select(sel) = plan.as_ref() else {
                    return 1.0;
                };
                if columns.iter().any(|(k, _)| k == key) || sel.filter.is_empty() {
                    return 1.0;
                }
                self.sorted_scan(sel, None).map_or(1.0, |((_, all), scan)| {
                    (scan.2 / all.max(1.0)).clamp(1e-9, 1.0)
                })
            }
            JoinNode::Lateral { .. } => 1.0,
        }
    }

    /// `sel` with the table [`Self::nearest_leaf`] is of read by its index:
    /// only the rows the index scan returns.
    pub(crate) fn nearest_join(&self, sel: &Select) -> PgWireResult<Option<Select>> {
        let Some(leaf) = self.nearest_leaf(sel) else {
            return Ok(None);
        };
        self.ssi_scan(&leaf.sel.table, &leaf.sel.filter)?;
        let mut ids = Vec::new();
        for row in self.nearest_rows(&leaf.sel, &leaf.nearest)? {
            let row = crate::decode_doc(&row)
                .map_err(|e| Self::storage_err("could not decode a row", e))?;
            ids.extend(crate::stored_row_id(&row));
        }
        let mut out = sel.clone();
        if let Some(Statement::JoinRows(join)) = out.sub.as_mut().map(|s| s.plan.as_mut()) {
            if let Some(of) = leaf_plan(&mut join.tree, &leaf.alias) {
                let near = crate::ids_filter(ids);
                of.filter = if of.filter.is_empty() {
                    near
                } else {
                    bson::doc! { "$and": [std::mem::take(&mut of.filter), near] }
                };
            }
        }
        Ok(Some(out))
    }

    /// The stored index `ix`, its name and oid, when it is a ready index of
    /// `order`'s distance over its vectors and holds every row `sel` keeps,
    /// and whether it holds no other.
    fn answering(
        &self,
        sel: &Select,
        order: &NearestOrder,
        ix: &Document,
    ) -> Option<(String, i64, VectorIndex, bool)> {
        if !ix.contains_key(VECTOR_OPT) || !secantus_storage::index_ready(ix) {
            return None;
        }
        let index = VectorIndex::parse(ix.get_document("key").ok()?, ix)?;
        if index.metric != metric(order.distance) {
            return None;
        }
        let of_key = match ix.get_array("sqlExpressions") {
            Ok(exprs) => normalised(exprs.first()?.as_str()?)? == order.expression,
            Err(_) => order.field.as_deref() == Some(index.field.as_str()),
        };
        use secantus_pgplan::predicate_implied;
        use secantus_storage::query_implies_partial;
        let residual = sel.residual.as_ref().map(row_expression_sql);
        let (holds, only) = match ix.get_str("sqlPredicate") {
            Err(_) => {
                let all = ix.get_document("partialFilterExpression").is_err()
                    || ix.contains_key("sqlExpressions");
                (all, false)
            }
            Ok(sql) => {
                let filter = ix.get_document("partialFilterExpression").ok();
                let stored = |f: &&Document| {
                    residual.is_none() && !ix.contains_key("sqlExpressions") && !f.is_empty()
                };
                let wanted = residual.as_ref().and_then(|r| r.as_deref());
                (
                    filter.is_some_and(|f| query_implies_partial(&sel.filter, f))
                        || wanted.is_some_and(|w| predicate_implied(w, sql)),
                    filter
                        .filter(stored)
                        .is_some_and(|f| query_implies_partial(f, &sel.filter))
                        || (sel.filter.is_empty()
                            && wanted.is_some_and(|w| predicate_implied(sql, w))),
                )
            }
        };
        (of_key && holds).then(|| {
            (
                ix.get_str("name").unwrap_or_default().to_string(),
                ix.get_i64("sqlOid").unwrap_or(0),
                index,
                only,
            )
        })
    }

    /// `sel`'s table as `(pages, tuples)`, and the cheapest scan of it that
    /// is not in the ORDER BY's order, which a Sort would read.
    fn sorted_scan(&self, sel: &Select, vector: Option<&str>) -> Option<((f64, f64), Estimate)> {
        let count = || {
            self.storage
                .count_matching(self.db(), &sel.table, &Document::new(), None)
                .ok()
        };
        let pt = self.scan_planner_table(&sel.table, &count)?;
        let rel = pt.size();
        let (pages, tuples) = rel;
        let (target, target_width, returned) = target_cost(sel).unwrap_or_default();
        let read: Vec<String> = returned
            .iter()
            .cloned()
            .chain(vector.map(str::to_string))
            .collect();
        let want = PathWant {
            limit: None,
            order: Vec::new(),
            floor: false,
            any_nulls: false,
        };
        let exprs = match &sel.residual {
            None => Some(Vec::new()),
            Some(r) => residual_quals(r, &pt.def),
        };
        let priced =
            exprs.and_then(|e| self.upper_scan_beside(&sel.table, &sel.filter, &e, &read, &want));
        let off = if self.setting_is("enable_seqscan", "off") {
            DISABLE_COST
        } else {
            0.0
        };
        let (startup, total, rows) = match priced {
            Some(((startup, total, rows, _), None, _)) if startup < DISABLE_COST => {
                (off + startup, off + total, rows)
            }
            Some(((startup, total, rows, _), ..)) => (startup, total, rows),
            None => {
                let quals = sel.filter.len() + usize::from(sel.residual.is_some());
                let cpu = (0.01 + 0.0025 * quals as f64) * tuples;
                (off, off + pages + cpu, tuples)
            }
        };
        // The distance itself is computed below the Sort.
        let (key, key_width) = sort_key_cost(sel).unwrap_or((0.0025, 8));
        let width = target_width + key_width + pt.width_of(&returned);
        Some((rel, (startup, total + (target + key) * rows, rows, width)))
    }

    /// Give `each` the rows of `scan`, nearest first, until it says stop.
    fn search(
        &self,
        sel: &Select,
        scan: &NearestScan,
        mut each: impl FnMut(Cow<'_, [u8]>) -> PgWireResult<bool>,
    ) -> PgWireResult<()> {
        let ef_search = self
            .setting_value("hnsw.ef_search")
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_EF_SEARCH);
        let given = scan.query.len() / 4;
        if given != scan.dimensions {
            // The first distance refuses it; an empty index takes none.
            let nodes = self
                .storage
                .vector_index_nodes(self.db(), &sel.table, &scan.index)
                .map_err(|e| Self::storage_err("could not read an index", e))?;
            return if nodes == 0 {
                Ok(())
            } else {
                Err(Self::user_error(
                    "22000",
                    format!(
                        "different vector dimensions {given} and {}",
                        scan.dimensions
                    ),
                ))
            };
        }
        let mut failed = None;
        self.storage
            .vector_search(
                self.db(),
                &sel.table,
                &scan.index,
                &scan.query,
                ef_search,
                &mut |row| {
                    each(row).unwrap_or_else(|e| {
                        failed = Some(e);
                        false
                    })
                },
            )
            .map_err(|e| Self::storage_err("could not read an index", e))?;
        failed.map_or(Ok(()), Err)
    }

    /// The rows the Limit over `sel`'s scan reads before it is done, where
    /// nothing but the storage's filter comes between.
    fn wanted_rows(sel: &Select) -> Option<usize> {
        let plain = sel.residual.is_none() && sel.lock.is_none();
        let limit = sel.limit.filter(|_| plain)?;
        usize::try_from(limit.max(0) + sel.offset).ok()
    }

    /// Under ANALYZE, the rows `scan` returned to a Limit that let `rows`
    /// through, and those its Filter removed before the Limit had enough
    /// (`None` where the WHERE is not the storage's to test).
    pub(crate) fn nearest_counts(
        &self,
        sel: &Select,
        scan: &NearestScan,
        rows: usize,
    ) -> PgWireResult<(usize, Option<usize>)> {
        let (mut read, mut returned) = (0, 0);
        if sel.residual.is_some() {
            self.search(sel, scan, |_| {
                read += 1;
                Ok(true)
            })?;
            returned = rows + if rows == 0 { 0 } else { sel.offset as usize };
            let all = sel.limit.is_none_or(|n| (returned as i64) < n + sel.offset);
            return Ok((returned, all.then(|| read - returned.min(read))));
        }
        let wanted = Self::wanted_rows(sel);
        if wanted == Some(0) {
            return Ok((0, Some(0)));
        }
        self.search(sel, scan, |row| {
            read += 1;
            returned += usize::from(Self::row_kept(sel, &row)?);
            Ok(wanted != Some(returned))
        })?;
        Ok((returned, Some(read - returned)))
    }

    /// The field of the vectors ordered by, where nothing but the index
    /// reads them.
    fn unread_vector<'a>(sel: &Select, scan: &'a NearestScan) -> Option<&'a str> {
        let alone = sel.residual.is_none()
            && sel.lock.is_none()
            && sel.lock_clauses.is_empty()
            && sel.casts.iter().all(Option::is_none);
        let field = scan.field.as_deref()?;
        (alone && sel.columns.iter().all(|(_, f)| f != field)).then_some(field)
    }

    fn row_kept(sel: &Select, row: &[u8]) -> PgWireResult<bool> {
        if sel.filter.is_empty() {
            return Ok(true);
        }
        let raw = bson::RawDocument::from_bytes(row)
            .map_err(|e| Self::storage_err("could not decode a row", e))?;
        let none = secantus_core::vars::Vars::new();
        secantus_core::query::matches_raw(raw, &sel.filter, &none, None)
            .map_err(|e| Self::storage_err("could not filter a row", format!("{e:?}")))
    }

    /// The rows of `scan` that `sel`'s WHERE may keep, nearest first.
    pub(crate) fn nearest_rows(
        &self,
        sel: &Select,
        scan: &NearestScan,
    ) -> PgWireResult<Vec<Vec<u8>>> {
        let wanted = Self::wanted_rows(sel);
        let unread = Self::unread_vector(sel, scan);
        let (mut kept, mut read) = (Vec::new(), Vec::new());
        if wanted != Some(0) {
            self.search(sel, scan, |row| {
                read.extend(stored_ctid(&row));
                if Self::row_kept(sel, &row)? {
                    let mut row = row.into_owned();
                    if let Some(field) = unread {
                        take_vector(&mut row, field);
                    }
                    kept.push(row);
                }
                Ok(wanted != Some(kept.len()))
            })?;
        }
        self.stat_index_scan(&sel.table, scan.oid, &read);
        Ok(kept)
    }

    /// `CREATE INDEX ... USING hnsw`. An index of an expression, or of the
    /// rows a predicate kept as SQL selects, is over the hidden field that
    /// holds its key, as every such index is (`expr_index`).
    pub(crate) fn create_vector_index(
        &self,
        def: &TableDef,
        name: &str,
        ci: &secantus_pgplan::CreateIndex,
        parameters: &IndexParameters,
    ) -> PgWireResult<Vec<Response>> {
        // A partitioned table has no index of its own to build: its
        // partitions do.
        if !crate::partition::is_partitioned(def) || !self.partitions_of(&def.name)?.is_empty() {
            parameters.check().map_err(|e| Self::err(&e))?;
        }
        let column = ci.columns.first().map(|(c, _)| c.as_str());
        let expressions = if !ci.expressions.is_empty() {
            Some(ci.expressions.clone())
        } else {
            column
                .filter(|c| {
                    c.contains('.')
                        || c.starts_with('$')
                        || (ci.predicate.is_none() && ci.predicate_sql.is_some())
                })
                .map(|c| vec![crate::quote_ident(c)])
        };
        let mut options = bson::doc! {
            "sqlMethod": ci.method.as_str(),
            "sqlKeys": ci.key_sql.clone(),
            "sqlOpclasses": ci.opclasses.clone(),
        };
        if !ci.options.is_empty() {
            options.insert("sqlReloptions", ci.options.clone());
        }
        if let Some(sql) = &ci.predicate_sql {
            options.insert("sqlPredicate", sql.as_str());
        }
        options.insert("sqlOid", self.mint_index_oid()?);
        let field = match &expressions {
            Some(exprs) => {
                let field = Self::expression_index_field(name);
                options.insert("sqlExpressions", exprs.clone());
                options.insert(
                    "partialFilterExpression",
                    bson::doc! { field.clone(): { "$exists": true } },
                );
                field
            }
            None => {
                if let Some(p) = &ci.predicate {
                    options.insert("partialFilterExpression", p.clone());
                }
                column.and_then(|c| def.field_of(c)).ok_or_else(|| {
                    Self::err(&secantus_pgplan::Error::UndefinedColumn(
                        column.unwrap_or_default().to_string(),
                    ))
                })?
            }
        };
        let key_spec = bson::doc! { field.clone(): ci.method.as_str() };
        options.insert(
            VECTOR_OPT,
            VectorIndex {
                field: field.clone(),
                search: false,
                metric: metric(parameters.distance),
                dimensions: parameters.dimensions.max(0) as usize,
                m: parameters.m,
                ef_construction: parameters.ef_construction,
            }
            .option(),
        );
        let index = Self::expression_index_doc(name, &key_spec, &options);
        let built = self.check_expr_keys(def, &index).and_then(|()| {
            if expressions.is_some() {
                // The rows take their keys before the index is built from
                // them, and those written meanwhile after.
                self.refresh_fields_of(def, &index)?;
            }
            self.storage_create_index(def, name, &key_spec, &options)?;
            if expressions.is_some() {
                self.refresh_expr_fields(&def.name, &Document::new())?;
            }
            Ok(())
        });
        if let Err(e) = built {
            if !self.storage.in_user_txn() {
                if expressions.is_some() {
                    self.undo_expression_build(&def.name, name, &key_spec, &options, ci.concurrent);
                } else if ci.concurrent {
                    self.leave_unready_index(&def.name, name, &key_spec, &options)?;
                }
            }
            return Err(e);
        }
        self.index_catalog_written();
        Ok(vec![Response::Execution(Tag::new("CREATE INDEX"))])
    }

    /// Run `make`, which builds the index `options` describes on `table`. A
    /// vector index is built in `maintenance_work_mem`, by the processes
    /// `ComputeParallelWorkers` gives it, and stops where the statement
    /// does.
    pub(crate) fn build_index(
        &self,
        context: &str,
        table: &str,
        options: &Document,
        make: impl FnOnce() -> Result<bool, StorageError>,
    ) -> PgWireResult<()> {
        if !options.contains_key(VECTOR_OPT) {
            return make()
                .map(|_| ())
                .map_err(|e| Self::storage_err(context, e));
        }
        let Some(this) = self.this.get().and_then(std::sync::Weak::upgrade) else {
            return Err(Self::storage_err(context, "the session has ended"));
        };
        let memory = self.kb_setting("maintenance_work_mem", 65536) << 10;
        let stopped: Rc<RefCell<Option<PgWireError>>> = Rc::default();
        let build = VectorBuild {
            memory,
            threads: 1 + self.vector_build_workers(table, memory),
            outgrown: {
                let this = this.clone();
                Box::new(move |rows| this.graph_outgrown(rows))
            },
            go_on: {
                let stopped = stopped.clone();
                Box::new(move |_| {
                    this.send_live_notices();
                    match this.check_cancel() {
                        Ok(()) => true,
                        Err(e) => {
                            *stopped.borrow_mut() = Some(e);
                            false
                        }
                    }
                })
            },
        };
        with_vector_build(build, make)
            .map(|_| ())
            .map_err(|e| match (e, stopped.take()) {
                (StorageError::MaxTimeExpired, Some(stopped)) => stopped,
                (e, _) => Self::storage_err(context, e),
            })
    }

    fn graph_outgrown(&self, rows: u64) {
        let mut info = ErrorInfo::new(
            "NOTICE".into(),
            "00000".into(),
            format!("hnsw graph no longer fits into maintenance_work_mem after {rows} tuples"),
        );
        info.detail = Some("Building will take significantly more time.".into());
        info.hint = Some("Increase maintenance_work_mem to speed up builds.".into());
        self.queue_notice(info);
        self.send_live_notices();
    }

    /// `ComputeParallelWorkers`: none where `plan_create_index_workers`
    /// plans none, else the table's `parallel_workers` or as many as
    /// `max_parallel_maintenance_workers` allows.
    fn vector_build_workers(&self, table: &str, memory: usize) -> usize {
        let max = self
            .setting_value("max_parallel_maintenance_workers")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(2);
        let set = self
            .reloption(table, "parallel_workers")
            .and_then(|v| v.parse::<usize>().ok());
        let small = || {
            f64::from(self.heap_blocks(table).unwrap_or(0))
                < self.min_parallel_table_scan_pages().unwrap_or(1024.0)
        };
        if max == 0
            || set == Some(0)
            || self.lookup(table).is_none_or(|d| d.temp)
            || (set.is_none() && (small() || memory < 2 * MEMORY_PER_PROCESS))
        {
            return 0;
        }
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        set.map_or(max, |n| n.min(max)).min(cores - 1)
    }

    /// Take `table`'s vector indexes, or those of the column at `field`,
    /// away, to be built again by [`Self::put_back_vector_indexes`] once its
    /// rows are rewritten: a graph is built much faster than it is changed
    /// row by row, and holds no dead node then.
    pub(crate) fn take_vector_indexes(
        &self,
        table: &str,
        field: Option<&str>,
    ) -> PgWireResult<Vec<TakenIndex>> {
        let failed = |e| Self::storage_err("could not read the indexes", e);
        let mut out = Vec::new();
        for ix in self
            .storage
            .list_indexes(self.db(), table)
            .map_err(failed)?
        {
            let key_spec = ix.get_document("key").cloned().unwrap_or_default();
            if !ix.contains_key(VECTOR_OPT)
                || !secantus_storage::index_ready(&ix)
                || field.is_some_and(|f| !key_spec.contains_key(f))
            {
                continue;
            }
            let name = ix.get_str("name").unwrap_or_default().to_string();
            let mut options = ix;
            for k in ["name", "key", "v", "ns"] {
                options.remove(k);
            }
            out.push(TakenIndex {
                name,
                key_spec,
                options,
            });
        }
        for ix in &out {
            self.storage
                .drop_index(self.db(), table, &ix.name)
                .map_err(|e| Self::storage_err("could not rebuild an index", e))?;
        }
        Ok(out)
    }

    /// Build the indexes [`Self::take_vector_indexes`] took from `def`'s
    /// table, over its rows as they are now. `retyped` is a column whose
    /// type, and so its indexes' dimensions, may have changed.
    pub(crate) fn put_back_vector_indexes(
        &self,
        def: &TableDef,
        taken: Vec<TakenIndex>,
        retyped: Option<&str>,
    ) -> PgWireResult<()> {
        for mut ix in taken {
            if let Some(column) = retyped.and_then(|c| def.column(c)) {
                if !secantus_pgplan::vector::is_vector_type(&column.pg_type) {
                    let class = ix
                        .options
                        .get_array("sqlOpclasses")
                        .ok()
                        .and_then(|a| a.first()?.as_i64())
                        .and_then(|oid| {
                            let all = secantus_pgplan::misc_alter::all_opclasses();
                            all.into_iter().find(|c| c.oid == oid)
                        })
                        .map(|c| c.name)
                        .unwrap_or_default();
                    return Err(Self::user_error(
                        "42804",
                        format!(
                            "operator class \"{class}\" does not accept data type {}",
                            secantus_pgplan::display_type(&column.pg_type)
                        ),
                    ));
                }
                let stored = VectorIndex::parse(&ix.key_spec, &ix.options);
                let Some(mut index) = stored else {
                    return Err(Self::storage_err("could not rebuild an index", &ix.name));
                };
                // Without its dimensions the type is the same to an index,
                // which stays as it is.
                if column.typmod >= 0 {
                    Self::check_shape(&index, column.typmod)?;
                    index.dimensions = column.typmod as usize;
                }
                ix.key_spec = bson::doc! { column.field(): "hnsw" };
                ix.options.insert(VECTOR_OPT, index.option());
            }
            self.build_index("could not rebuild an index", &def.name, &ix.options, || {
                self.storage
                    .create_index(self.db(), &def.name, &ix.name, &ix.key_spec, &ix.options)
            })?;
        }
        Ok(())
    }

    /// `InitBuildState`'s checks, for an index of a column of `dimensions`.
    fn check_shape(index: &VectorIndex, dimensions: i32) -> PgWireResult<()> {
        IndexParameters {
            distance: Distance::L2,
            dimensions,
            m: index.m,
            ef_construction: index.ef_construction,
        }
        .check()
        .map_err(|e| Self::err(&e))
    }

    /// [`Self::check_shape`] of an index to be built again: its column may
    /// have lost its dimensions since.
    fn check_rebuild(def: &TableDef, index: &VectorIndex) -> PgWireResult<()> {
        let column = def.columns.iter().find(|c| c.field() == index.field);
        column.map_or(Ok(()), |c| Self::check_shape(index, c.typmod))
    }

    /// Empty `table` with `delete`, its vector indexes made anew: they would
    /// keep an entry for every row until a VACUUM.
    pub(crate) fn emptying_vectors(
        &self,
        table: &str,
        delete: impl FnOnce() -> PgWireResult<()>,
    ) -> PgWireResult<()> {
        let vectors = self.vector_indexes(table);
        let Some(def) = self.lookup(table).filter(|_| !vectors.is_empty()) else {
            return delete();
        };
        for (_, index) in &vectors {
            Self::check_rebuild(&def, index)?;
        }
        self.atomically(|| {
            let taken = self.take_vector_indexes(table, None)?;
            delete()?;
            self.put_back_vector_indexes(&def, taken, None)
        })
    }

    /// REINDEX of `table`'s vector indexes, or of `index` alone.
    pub(crate) fn reindex_vectors(&self, table: &str, index: Option<&str>) -> PgWireResult<()> {
        let Some(def) = self.lookup(table) else {
            return Ok(());
        };
        let vectors = self
            .storage
            .list_indexes_shared(self.db(), table)
            .map_err(|e| Self::storage_err("could not read the indexes", e))?
            .iter()
            .filter(|ix| ix.contains_key(VECTOR_OPT) && secantus_storage::index_ready(ix))
            .filter(|ix| index.is_none_or(|i| ix.get_str("name") == Ok(i)))
            .cloned()
            .collect::<Vec<_>>();
        for ix in vectors {
            let (name, key_spec, options) = Self::creation_parts(&ix);
            if let Some(index) = VectorIndex::parse(&key_spec, &options) {
                Self::check_rebuild(&def, &index)?;
            }
            self.atomically(|| {
                self.storage
                    .drop_index(self.db(), table, &name)
                    .map_err(|e| Self::storage_err("could not drop the index", e))?;
                self.storage_create_index(&def, &name, &key_spec, &options)
            })?;
        }
        Ok(())
    }

    /// `table`'s vector indexes that are ready, by name.
    pub(crate) fn vector_indexes(&self, table: &str) -> Vec<(String, VectorIndex)> {
        self.storage
            .list_indexes_shared(self.db(), table)
            .into_iter()
            .flat_map(|all| {
                all.iter()
                    .filter(|ix| ix.contains_key(VECTOR_OPT) && secantus_storage::index_ready(ix))
                    .filter_map(|ix| {
                        let index = VectorIndex::parse(ix.get_document("key").ok()?, ix)?;
                        Some((ix.get_str("name").ok()?.to_string(), index))
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The pages pgvector's layout would take for the index as it stands.
    pub(crate) fn vector_pages(
        &self,
        table: &str,
        name: &str,
        index: &VectorIndex,
    ) -> PgWireResult<f64> {
        let nodes = self
            .storage
            .vector_index_nodes(self.db(), table, name)
            .map_err(|e| Self::storage_err("could not read an index", e))?;
        Ok(index_pages(nodes as f64, index.dimensions, index.m))
    }

    /// Record an index's pages and the rows it covers, as a build, VACUUM
    /// and ANALYZE do.
    pub(crate) fn record_vector_size(
        &self,
        table: &str,
        name: &str,
        index: &VectorIndex,
    ) -> PgWireResult<()> {
        let pages = self.vector_pages(table, name, index)?;
        let held = |_, _: &TableDef, d: &Document| {
            let v = d.get(&index.field)?;
            (*v != bson::Bson::Null).then_some(())
        };
        let rows = self.map_rows(table, held)?.len();
        self.record_index_size(table, name, pages as u32, rows as f64)
    }

    /// VACUUM of `table`'s vector indexes (`hnswbulkdelete`).
    pub(crate) fn vacuum_vectors(&self, table: &str) -> PgWireResult<()> {
        for (name, index) in self.vector_indexes(table) {
            let stopped = RefCell::new(None);
            let go_on = || match self.check_cancel() {
                Ok(()) => true,
                Err(e) => {
                    *stopped.borrow_mut() = Some(e);
                    false
                }
            };
            let done = self
                .storage
                .vacuum_vector_index(self.db(), table, &name, &go_on);
            let done = done.map_err(|e| match (e, stopped.take()) {
                (StorageError::MaxTimeExpired, Some(stopped)) => stopped,
                (e, _) => Self::storage_err("could not vacuum an index", e),
            })?;
            let pages = self.vector_pages(table, &name, &index)?;
            self.record_index_size(table, &name, pages as u32, done.entries as f64)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::take_vector;
    use bson::{doc, spec::BinarySubtype, Binary, Bson};

    #[test]
    fn a_vector_is_taken_out_of_a_row_in_place() {
        let vector = |n: usize| {
            Bson::Binary(Binary {
                subtype: BinarySubtype::UserDefined(0x81),
                bytes: vec![7; n],
            })
        };
        for n in [0, 6, 600] {
            let mut row =
                bson::to_vec(&doc! {"_id": 1, "v": vector(n), "w": vector(2), "z": "end"}).unwrap();
            take_vector(&mut row, "other");
            take_vector(&mut row, "z");
            assert_eq!(bson::from_slice::<bson::Document>(&row).unwrap().len(), 4);
            take_vector(&mut row, "v");
            let left = doc! {"_id": 1, "w": vector(2), "z": "end"};
            assert_eq!(bson::from_slice::<bson::Document>(&row).unwrap(), left);
        }
        let mut row = bson::to_vec(&doc! {"v": Bson::Null}).unwrap();
        take_vector(&mut row, "v");
        assert_eq!(
            bson::from_slice::<bson::Document>(&row).unwrap(),
            doc! {"v": Bson::Null}
        );
    }
}
