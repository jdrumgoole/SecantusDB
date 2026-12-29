//! `FROM f(...) WITH ORDINALITY`, as the subquery it means: a `bigint`
//! column numbering the function's rows from 1 in the order it produced
//! them, which is `row_number() OVER ()` over the function as a FROM item.
//! (`ROWS FROM (f, g)` itself -- several functions side by side, the shorter
//! padded with NULL -- is materialised by `srf_from_clause`.)
//!
//! Before this rewrite `WITH ORDINALITY` reached the single-function path,
//! which silently dropped the ordinality column -- a wrong answer rather than
//! an error. Measured against PostgreSQL 14.

use super::*;

/// The select with every such FROM item rewritten, or `None` if it has none.
pub(crate) fn rewrite(
    s: &pg_query::protobuf::SelectStmt,
) -> Result<Option<pg_query::protobuf::SelectStmt>> {
    // Only the FROM list changes: the rest of the statement is copied only
    // when it does (RP-202).
    let mut from = s.from_clause.clone();
    let mut changed = false;
    for (i, item) in from.iter_mut().enumerate() {
        changed |= rewrite_item(item, i > 0)?;
    }
    if !changed {
        return Ok(None);
    }
    let mut out = s.clone();
    out.from_clause = from;
    Ok(Some(out))
}

/// `has_left`: a FROM item stands to this one's left, which a function in
/// FROM reads implicitly (it is LATERAL whether or not it says so); the
/// subquery standing in for it has to say so.
fn rewrite_item(item: &mut pg_query::protobuf::Node, has_left: bool) -> Result<bool> {
    match item.node.as_mut() {
        Some(N::JoinExpr(j)) => {
            let mut changed = false;
            if let Some(l) = j.larg.as_deref_mut() {
                changed |= rewrite_item(l, has_left)?;
            }
            if let Some(r) = j.rarg.as_deref_mut() {
                changed |= rewrite_item(r, true)?;
            }
            Ok(changed)
        }
        Some(N::RangeFunction(rf)) if value_expression(rf).is_some() => {
            let mut rewritten = value_as_subselect(rf)?;
            if let N::RangeSubselect(rs) = &mut rewritten {
                rs.lateral |= has_left;
            }
            item.node = Some(rewritten);
            Ok(true)
        }
        Some(N::RangeFunction(rf)) if rf.ordinality => {
            let mut rewritten = as_subselect(rf)?;
            if let N::RangeSubselect(rs) = &mut rewritten {
                rs.lateral |= has_left;
            }
            item.node = Some(rewritten);
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The one expression of a FROM item that the grammar takes for a function
/// and that is no function call: `current_date`, `coalesce(a, b)`,
/// `greatest(a, b)`, `cast(x as t)`.
fn value_expression(rf: &pg_query::protobuf::RangeFunction) -> Option<&pg_query::protobuf::Node> {
    let [only] = rf.functions.as_slice() else {
        return None;
    };
    let Some(N::List(l)) = only.node.as_ref() else {
        return None;
    };
    l.items
        .first()
        .filter(|e| !matches!(e.node.as_ref(), None | Some(N::FuncCall(_))))
}

/// A FROM item of one function that returns one value, as the subquery it
/// means: `FROM now() AS n` is `FROM (SELECT now() AS n) AS n`.
pub(crate) fn value_as_subselect(rf: &pg_query::protobuf::RangeFunction) -> Result<N> {
    let unsupported = || Error::Unsupported("this FROM function".into());
    let [only] = rf.functions.as_slice() else {
        return Err(unsupported());
    };
    let Some(N::List(l)) = only.node.as_ref() else {
        return Err(unsupported());
    };
    let value = l.items.first().ok_or_else(unsupported)?;
    if !rf.coldeflist.is_empty() {
        return Err(unsupported());
    }
    // `FigureColname`, which names both the relation and its column where no
    // alias does; a bare alias names both too.
    let name = expression_column_name(value);
    let mut alias = rf
        .alias
        .clone()
        .unwrap_or_else(|| pg_query::protobuf::Alias {
            aliasname: name,
            colnames: Vec::new(),
        });
    let target = |name: &str, val: pg_query::protobuf::Node| pg_query::protobuf::Node {
        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
            name: name.to_string(),
            val: Some(Box::new(val)),
            location: -1,
            ..Default::default()
        }))),
    };
    let N::SelectStmt(mut body) = parse_one("SELECT 1::int8")? else {
        return Err(Error::Internal("a FROM value rewrite".into()));
    };
    let one = std::mem::take(&mut body.target_list);
    body.target_list
        .push(target(&alias.aliasname, value.clone()));
    if rf.ordinality {
        let one = one.into_iter().next().and_then(|t| match t.node {
            Some(N::ResTarget(rt)) => rt.val,
            _ => None,
        });
        body.target_list
            .push(target("ordinality", *one.ok_or_else(unsupported)?));
    }
    // Two columns with one name given: the other keeps its own.
    if rf.ordinality && alias.colnames.len() == 1 {
        alias.colnames.push(pg_query::protobuf::Node {
            node: Some(N::String(pg_query::protobuf::String {
                sval: "ordinality".into(),
            })),
        });
    }
    Ok(N::RangeSubselect(Box::new(
        pg_query::protobuf::RangeSubselect {
            lateral: rf.lateral,
            subquery: Some(Box::new(pg_query::protobuf::Node {
                node: Some(N::SelectStmt(body)),
            })),
            alias: Some(alias),
        },
    )))
}

pub(crate) fn as_subselect(rf: &pg_query::protobuf::RangeFunction) -> Result<N> {
    // Each entry is a list of (call, column definition list).
    let mut calls = Vec::new();
    let mut names = Vec::new();
    for f in &rf.functions {
        let Some(N::List(l)) = f.node.as_ref() else {
            return Err(Error::Unsupported("this ROWS FROM item".into()));
        };
        let has_coldefs = l
            .items
            .get(1)
            .is_some_and(|c| matches!(c.node.as_ref(), Some(N::List(cl)) if !cl.items.is_empty()));
        if has_coldefs || !rf.coldeflist.is_empty() {
            return Err(Error::Unsupported(
                "a column definition list with ROWS FROM or WITH ORDINALITY".into(),
            ));
        }
        let Some(call) = l.items.first() else {
            return Err(Error::Unsupported("this ROWS FROM item".into()));
        };
        let Some(N::FuncCall(fc)) = call.node.as_ref() else {
            return Err(Error::Unsupported("this ROWS FROM item".into()));
        };
        names.push(func_name(fc).unwrap_or_else(|| "unnest".into()));
        calls.push(deparse_expr(call)?);
    }
    let rows = if let [only] = calls.as_slice() {
        // A bare alias names a scalar function's column as it would
        // without the ordinality (`gsc() WITH ORDINALITY g` is `g`,
        // `ordinality`), so the function is planned under it.
        match rf.alias.as_ref() {
            Some(a) if !a.aliasname.is_empty() && a.colnames.is_empty() => {
                format!(
                    "SELECT * FROM {only} AS {}",
                    crate::scalar::quote_identifier(&a.aliasname)
                )
            }
            _ => format!("SELECT * FROM {only}"),
        }
    } else {
        format!("SELECT * FROM ROWS FROM ({}) AS __rows", calls.join(", "))
    };
    let sql = if rf.ordinality {
        format!("SELECT s.*, row_number() OVER () AS ordinality FROM ({rows}) AS s")
    } else {
        rows
    };
    let N::SelectStmt(body) = parse_one(&sql)? else {
        return Err(Error::Internal("ROWS FROM rewrite".into()));
    };
    // Without an alias the relation is named for the (first) function, and
    // ROWS FROM's columns for theirs -- PostgreSQL's defaults.
    let mut alias = rf
        .alias
        .clone()
        .unwrap_or_else(|| pg_query::protobuf::Alias {
            aliasname: names.first().cloned().unwrap_or_default(),
            colnames: Vec::new(),
        });
    if alias.colnames.is_empty() && calls.len() > 1 {
        let string = |v: &str| pg_query::protobuf::Node {
            node: Some(N::String(pg_query::protobuf::String {
                sval: v.to_string(),
            })),
        };
        alias.colnames = names.iter().map(|n| string(n)).collect();
        if rf.ordinality {
            alias.colnames.push(string("ordinality"));
        }
    }
    Ok(N::RangeSubselect(Box::new(
        pg_query::protobuf::RangeSubselect {
            lateral: rf.lateral,
            subquery: Some(Box::new(pg_query::protobuf::Node {
                node: Some(N::SelectStmt(body)),
            })),
            alias: Some(alias),
        },
    )))
}
