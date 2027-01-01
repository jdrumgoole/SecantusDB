//! A join over the system catalogs reads of them what PostgreSQL's plan
//! does: the columns the join uses, and the rows a partner can be found
//! for.
//!
//! A catalog's rows are built for the message cycle and kept; a join leaf
//! copied every one of them, with every column, for a join that reads three
//! columns of it. [`PgHandler::catalog_leaf_rows`] copies the cells joined.
//!
//! `(pg_type t LEFT JOIN ... LEFT JOIN ...) JOIN w ON <t and w>` runs in
//! PostgreSQL with `t` joined to `w` first, the outer joins after, over the
//! rows that are left (`join_is_legal`: the condition reads no nullable
//! side). Here the joins keep their order, which gives their rows theirs,
//! and the rows of `t` that no row of `w` meets the condition with are left
//! out as `t` is read ([`PgHandler::catalog_partners`]).

use bson::{Bson, Document};
use pgwire::error::PgWireResult;
use secantus_pgcatalog::TableDef;
use secantus_pgplan::joins::{JoinKind, JoinNode, SEP};
use secantus_pgplan::{ColumnExpr, Select, Statement};

use crate::join_keys::{Keys, Partners};
use crate::{join_search, PgHandler};

/// The catalogs every role may read whole, whose rows are kept for the
/// message cycle.
const CATALOGS: &[&str] = &[
    "pg_attribute",
    "pg_class",
    "pg_namespace",
    "pg_range",
    "pg_type",
];

/// The most rows of a join's side another side's rows are looked up in.
const FEW_PARTNERS: usize = 200;

/// The plain read of one of [`CATALOGS`] `plan` is.
fn catalog_read(plan: &Statement) -> Option<&Select> {
    let Statement::Select(sel) = plan else {
        return None;
    };
    (CATALOGS.contains(&sel.table.as_str())
        && sel.sub.is_none()
        && sel.join.is_none()
        && sel.series.is_none()
        && sel.windows.is_empty()
        && sel.residual.is_none()
        && sel.order.is_empty()
        && sel.distinct == secantus_pgplan::Distinct::None
        && sel.limit.is_none()
        && sel.offset == 0
        && sel.lock.is_none()
        && sel.lock_clauses.is_empty())
    .then_some(sel)
}

fn alias_of(columns: &[(String, String)]) -> Option<&str> {
    columns.first().and_then(|(k, _)| k.split(SEP).next())
}

/// The alias of each catalog read under `node` whose rows all reach its
/// output, or fail an inner join on the way: on no nullable side.
fn preserved_catalogs<'a>(node: &'a JoinNode, out: &mut Vec<&'a str>) {
    match node {
        JoinNode::Leaf { plan, columns, .. } => {
            if catalog_read(plan).is_some() {
                out.extend(alias_of(columns));
            }
        }
        JoinNode::Lateral { .. } => {}
        JoinNode::Join {
            kind, left, right, ..
        } => {
            if matches!(kind, JoinKind::Inner | JoinKind::Left) {
                preserved_catalogs(left, out);
            }
            if matches!(kind, JoinKind::Inner | JoinKind::Right) {
                preserved_catalogs(right, out);
            }
        }
    }
}

impl PgHandler {
    /// The rows of the join leaf reading `plan`, holding `columns` (joined
    /// key, field of `def`) alone; `None` unless it is a plain read of a
    /// catalog and its columns.
    pub(crate) fn catalog_leaf_rows(
        &self,
        plan: &Statement,
        def: &TableDef,
        columns: &[&(String, String)],
    ) -> PgWireResult<Option<Vec<Document>>> {
        let Some(sel) = catalog_read(plan) else {
            return Ok(None);
        };
        let stored: Option<Vec<(&str, &str)>> = columns
            .iter()
            .map(|(key, field)| {
                let at = def.columns.iter().position(|c| c.field() == *field)?;
                if sel.casts.get(at).is_some_and(Option::is_some) {
                    return None;
                }
                let (_, stored) = sel.columns.get(at)?;
                Some((key.as_str(), stored.as_str()))
            })
            .collect();
        let Some(stored) = stored else {
            return Ok(None);
        };
        self.virtual_rows_read(&sel.table, &sel.filter, |row| {
            let mut out = Document::new();
            for (key, field) in &stored {
                out.insert(*key, row.get(*field).cloned().unwrap_or(Bson::Null));
            }
            out
        })
    }

    /// For an inner join `node`, its left side a join itself and read whole
    /// otherwise: a catalog of that side and the condition (the ON's, or one
    /// of the WHERE's) that reads it and the right side alone.
    pub(crate) fn catalog_partners(node: &JoinNode) -> Option<(String, ColumnExpr)> {
        let JoinNode::Join {
            kind: JoinKind::Inner,
            left,
            right,
            on,
            on_aliases,
            ..
        } = node
        else {
            return None;
        };
        let (JoinNode::Join { .. }, JoinNode::Leaf { columns, .. }) =
            (left.as_ref(), right.as_ref())
        else {
            return None;
        };
        let right = alias_of(columns)?;
        let mut catalogs = Vec::new();
        preserved_catalogs(left, &mut catalogs);
        if catalogs.is_empty() {
            return None;
        }
        let of = |aliases: &[String]| match aliases {
            [a, b] if b == right && catalogs.contains(&a.as_str()) => Some(a.clone()),
            [b, a] if b == right && catalogs.contains(&a.as_str()) => Some(a.clone()),
            _ => None,
        };
        on.as_ref()
            .and_then(|expr| Some((of(on_aliases)?, expr.clone())))
            .or_else(|| {
                join_search::where_filters(node)
                    .iter()
                    .find_map(|f| Some((of(&f.aliases)?, f.expr.clone())))
            })
    }

    /// `left`'s rows, for its join with `partners` on `expr`, which reads
    /// them and the catalog `alias` alone.
    pub(crate) fn join_rows_for_partners(
        &self,
        left: &JoinNode,
        alias: String,
        expr: ColumnExpr,
        partners: &[Document],
    ) -> PgWireResult<Vec<Document>> {
        if partners.len() > FEW_PARTNERS {
            return self.join_rows(left);
        }
        let partners = Partners::new(expr, partners);
        let key = Keys::Partners(partners.into());
        crate::join_keys::with_key(alias, key, || self.join_rows(left))
    }
}
