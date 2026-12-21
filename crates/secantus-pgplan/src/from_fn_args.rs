//! A FROM function's arguments are transformed before the function is
//! looked up (`transformRangeFunction` hands `ParseFuncOrColumn` arguments
//! already through `transformExpr`), so a column they name that does not
//! exist is 42703 before an unknown function is 42883 (RP-1528).
//!
//! In a top-level SELECT a non-LATERAL FROM function sees no columns at
//! all: no outer query, and no FROM item beside it. Any column reference
//! in its arguments (outside a subquery of its own) is therefore an error,
//! raised in FROM order. The walk stops, leaving the answer to the
//! planner, at the first item it cannot reason about: a LATERAL item, a
//! relation the catalog does not hold (a missing table's 42P01 comes
//! first), or anything other than a relation, a function or a join.

use crate::{Error, Result, TableDef};
use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::Node;

/// Raise the error PostgreSQL's parse analysis meets first in a top-level
/// SELECT's non-LATERAL FROM function arguments, if any.
pub(crate) fn check(top: &Node, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Result<()> {
    let Some(N::SelectStmt(s)) = top.node.as_ref() else {
        return Ok(());
    };
    if s.with_clause.is_some() || s.larg.is_some() {
        return Ok(());
    }
    for item in &s.from_clause {
        if !item_ok(item, lookup)? {
            break;
        }
    }
    Ok(())
}

/// `Ok(true)` to keep walking, `Ok(false)` to stop, `Err` the answer.
fn item_ok(item: &Node, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Result<bool> {
    match item.node.as_ref() {
        Some(N::RangeVar(r)) => Ok(r.schemaname.is_empty() && lookup(&r.relname).is_some()),
        Some(N::RangeFunction(rf)) if !rf.lateral => {
            for f in &rf.functions {
                if let Some(e) = first_column_ref(f) {
                    return Err(e);
                }
            }
            Ok(true)
        }
        Some(N::JoinExpr(j)) => {
            for side in [&j.larg, &j.rarg].into_iter().flatten() {
                if !item_ok(side, lookup)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The error for the first column reference under `n`, not descending into
/// a subquery (which has a scope of its own) or a column definition list.
fn first_column_ref(n: &Node) -> Option<Error> {
    match n.node.as_ref()? {
        N::ColumnRef(c) => {
            let names: Vec<&str> = c
                .fields
                .iter()
                .map(|f| match f.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.as_str()),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            match names.as_slice() {
                [col] => Some(Error::UndefinedColumn((*col).to_string())),
                [.., rel, _] => Some(Error::Sqlstate(
                    "42P01",
                    format!("missing FROM-clause entry for table \"{rel}\""),
                )),
                [] => None,
            }
        }
        N::SubLink(_) | N::SelectStmt(_) | N::ColumnDef(_) | N::TypeName(_) => None,
        N::List(l) => l.items.iter().find_map(first_column_ref),
        N::FuncCall(f) => f.args.iter().find_map(first_column_ref),
        N::AExpr(a) => [&a.lexpr, &a.rexpr]
            .into_iter()
            .flatten()
            .find_map(|x| first_column_ref(x)),
        N::TypeCast(t) => t.arg.as_deref().and_then(first_column_ref),
        N::BoolExpr(b) => b.args.iter().find_map(first_column_ref),
        N::AArrayExpr(a) => a.elements.iter().find_map(first_column_ref),
        N::RowExpr(r) => r.args.iter().find_map(first_column_ref),
        N::CoalesceExpr(c) => c.args.iter().find_map(first_column_ref),
        N::NamedArgExpr(a) => a.arg.as_deref().and_then(first_column_ref),
        N::NullTest(t) => t.arg.as_deref().and_then(first_column_ref),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    fn code(sql: &str) -> String {
        match crate::plan(sql, &|_| None) {
            Err(e) => format!("{e:?}"),
            Ok(_) => "ok".into(),
        }
    }

    #[test]
    fn a_from_functions_column_argument_is_resolved_before_the_function() {
        assert!(code("select 1 from no_such_fn(y)").contains("UndefinedColumn(\"y\")"));
        // A known function's unknown column was 0A000 "ColumnRef".
        assert!(code("select 1 from generate_series(1, y)").contains("UndefinedColumn(\"y\")"));
        assert!(code("select 1 from rows from (no_such_fn(1 + y))").contains("UndefinedColumn"));
        assert!(code("select 1 from no_such_fn(t.y)")
            .contains("missing FROM-clause entry for table \\\"t\\\""));
    }

    #[test]
    fn a_missing_table_before_it_answers_first() {
        assert!(!code("select 1 from no_such_table, no_such_fn(y)").contains("UndefinedColumn"));
    }
}
