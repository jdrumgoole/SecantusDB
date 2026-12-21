//! A FROM function's arguments are transformed before the function is
//! looked up (`transformRangeFunction` hands `ParseFuncOrColumn` arguments
//! already through `transformExpr`), so a column they name that does not
//! exist is 42703 before an unknown function is 42883 (RP-1528).
//!
//! A function in FROM is implicitly LATERAL: it sees the columns of every
//! FROM item to its left (`select * from fe, lz(a)`), and of the left side
//! of a JOIN it is on the right of. Only the leftmost FROM item of a
//! top-level SELECT sees no columns at all: no outer query, and nothing
//! before it. So only a function that is that item is checked here: any
//! column reference in its arguments (outside a subquery of its own) is
//! an error. Every later item is left to the planner, which resolves its
//! references against the items before it.

use crate::{Error, Result};
use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::Node;

/// Raise the error PostgreSQL's parse analysis meets first in a top-level
/// SELECT's non-LATERAL FROM function arguments, if any.
pub(crate) fn check(top: &Node) -> Result<()> {
    let Some(N::SelectStmt(s)) = top.node.as_ref() else {
        return Ok(());
    };
    if s.with_clause.is_some() || s.larg.is_some() {
        return Ok(());
    }
    match s.from_clause.first() {
        Some(item) => leftmost(item),
        None => Ok(()),
    }
}

/// The error the leftmost FROM item `item` (a JOIN's leftmost leaf, where
/// it is a JOIN) raises, if it is a function naming a column.
fn leftmost(item: &Node) -> Result<()> {
    match item.node.as_ref() {
        Some(N::RangeFunction(rf)) => {
            for f in &rf.functions {
                if let Some(e) = first_column_ref(f) {
                    return Err(e);
                }
            }
            Ok(())
        }
        Some(N::JoinExpr(j)) => match j.larg.as_deref() {
            Some(l) => leftmost(l),
            None => Ok(()),
        },
        _ => Ok(()),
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

    /// A FROM function is implicitly LATERAL: it may name a column of an
    /// item to its left, which the planner resolves.
    #[test]
    fn a_function_after_another_item_is_left_to_the_planner() {
        let first = |sql: &str| {
            let tree = pg_query::parse(sql).expect("parses");
            let node = tree.protobuf.stmts[0].stmt.clone().expect("a statement");
            super::check(&node)
        };
        assert!(first("select * from fe, no_such_fn(a)").is_ok());
        assert!(first("select * from fe join no_such_fn(fe.a) f on true").is_ok());
        assert!(first("select * from generate_series(1, 3) g, no_such_fn(g)").is_ok());
        assert!(first("select * from no_such_fn(a) f join fe on true").is_err());
    }
}
