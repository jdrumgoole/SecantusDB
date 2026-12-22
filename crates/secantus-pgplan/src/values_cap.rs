//! A Values Scan under a LIMIT evaluates only the rows it is asked for
//! (RP-1628).
//!
//! PostgreSQL's planner folds a VALUES list's constants
//! (`eval_const_expressions`), so `(1/0)` fails at planning wherever its row
//! is; but a domain coercion (`CoerceToDomain`) is never folded, and its
//! CHECK runs only when `ExecValuesScan` projects the row. Under
//! `select y from (values (1::dpos), ((-1)::dpos)) v(y) limit 1` the Limit
//! stops after one row and the second row's CHECK never runs. This server
//! resolves a VALUES list at planning, so a row the outer LIMIT never
//! fetches is evaluated here and its domain failure set aside: the rows are
//! cut before it.

use pg_query::protobuf::{node::Node as N, SelectStmt};
use std::cell::RefCell;

use crate::Error;
use bson::Bson;

thread_local! {
    /// The bare VALUES subqueries being planned under a LIMIT, each with the
    /// number of its rows the outer query can fetch.
    static CAPS: RefCell<Vec<(SelectStmt, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Holds one entry of [`CAPS`] for as long as it lives.
pub(crate) struct Guard(bool);

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0 {
            CAPS.with(|c| c.borrow_mut().pop());
        }
    }
}

/// Registers the VALUES subquery `s` reads, when `s` is a plain projection
/// of its columns under a constant LIMIT: no WHERE, grouping, aggregate,
/// ordering, DISTINCT, window, locking or computed target, so the outer
/// query fetches at most OFFSET + LIMIT of its rows, in order.
pub(crate) fn enter(s: &SelectStmt, params: &[Bson]) -> Guard {
    Guard(cap_of(s, params).is_some_and(|entry| {
        CAPS.with(|c| c.borrow_mut().push(entry));
        true
    }))
}

fn cap_of(s: &SelectStmt, params: &[Bson]) -> Option<(SelectStmt, usize)> {
    let plain = s.limit_count.is_some()
        && s.where_clause.is_none()
        && s.group_clause.is_empty()
        && s.having_clause.is_none()
        && s.sort_clause.is_empty()
        && s.distinct_clause.is_empty()
        && s.window_clause.is_empty()
        && s.locking_clause.is_empty()
        && s.with_clause.is_none()
        && s.values_lists.is_empty()
        && s.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && !crate::with_ties(s)
        && s.target_list.iter().all(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => rt.val.as_deref().is_some_and(column),
            _ => false,
        });
    if !plain {
        return None;
    }
    let [from] = s.from_clause.as_slice() else {
        return None;
    };
    let Some(N::RangeSubselect(rs)) = from.node.as_ref() else {
        return None;
    };
    let Some(N::SelectStmt(inner)) = rs.subquery.as_ref().and_then(|q| q.node.as_ref()) else {
        return None;
    };
    let bare = !rs.lateral
        && !inner.values_lists.is_empty()
        && inner.target_list.is_empty()
        && inner.sort_clause.is_empty()
        && inner.limit_count.is_none()
        && inner.limit_offset.is_none()
        && inner.with_clause.is_none();
    if !bare {
        return None;
    }
    let (Some(limit), offset) = crate::limit_offset(s, params).ok()? else {
        return None;
    };
    let cap = usize::try_from(limit.checked_add(offset)?).ok()?;
    Some(((**inner).clone(), cap))
}

/// A column, or a cast of one (a scalar subquery's target is coerced to
/// its type): a projection that reads only the row it is on.
fn column(n: &pg_query::protobuf::Node) -> bool {
    match n.node.as_ref() {
        Some(N::ColumnRef(_)) => true,
        Some(N::TypeCast(tc)) => tc.arg.as_deref().is_some_and(column),
        _ => false,
    }
}

/// How many rows of the VALUES list `s` the query fetches, when it is one
/// [`enter`] registered.
pub(crate) fn cap(s: &SelectStmt) -> Option<usize> {
    CAPS.with(|c| {
        c.borrow()
            .iter()
            .rev()
            .find(|(v, _)| v == s)
            .map(|(_, n)| *n)
    })
}

/// Whether `e` is a domain coercion's failure, which PostgreSQL raises only
/// when the row is projected: a CHECK (23514) or NOT NULL (23502).
pub(crate) fn deferred(e: &Error) -> bool {
    matches!(e, Error::Sqlstate("23514", m) if m.starts_with("value for domain "))
        || matches!(e, Error::Sqlstate("23502", m) if m.starts_with("domain "))
}
