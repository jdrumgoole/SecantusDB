//! `eval_const_expressions`' collapse of a RelabelType chain in a planned
//! comparison (RP-912): a cast between binary-compatible string types
//! (`text` and `varchar`, `pg_cast.castmethod = 'b'`) is a RelabelType, and
//! where the comparison then coerces the operand back to `text` for its
//! operator the two relabels collapse into none. `b::varchar <> 'x'` over
//! a text `b` plans as `b <> 'x'::text`, so the column keeps its
//! statistics (`examine_variable`) and EXPLAIN prints it bare.
//!
//! Only a comparison whose operator is `text`'s either way is touched: the
//! other operand `text`, `varchar` or an untyped literal. Against a
//! `char(n)` or a `name` the cast picks the operator (`bpchareq`,
//! `texteqname`), so it stays. The relabelled operand is a column or an
//! operator expression (`(e.b || 'x')::varchar = e2.b`, RP-1387).
//!
//! A cast to the type its operand already has is no node at all
//! (`coerce_type` returns its input), so `e.a::int = e2.a` over an integer
//! `a` is planned, priced and printed as `e.a = e2.a` -- a hash clause
//! whose operand is the column itself (RP-1387).

use super::*;
use pg_query::protobuf::Node;

fn string_relabel(t: &str) -> bool {
    matches!(t, "text" | "varchar")
}

/// The relations a FROM item names: (the name it goes by, the table).
fn relations(
    n: &Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<(String, TableDef)>,
) {
    match n.node.as_ref() {
        Some(N::RangeVar(rv)) => {
            if let Some(def) = lookup(&rv.relname) {
                let name = rv
                    .alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .unwrap_or_else(|| rv.relname.clone());
                out.push((name, def));
            }
        }
        Some(N::JoinExpr(j)) => {
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                relations(side, lookup, out);
            }
        }
        _ => {}
    }
}

/// The declared type of a column reference, when exactly one relation has
/// it (or the one it is qualified by), as `base_type` spells it.
fn column_type(n: &Node, rels: &[(String, TableDef)]) -> Option<String> {
    Some(ruleutils::base_type(&column_of(n, rels)?.pg_type))
}

/// What the pass resolves names against: the statement's relations, and
/// its FROM for an expression's type.
struct Ctx<'a> {
    rels: Vec<(String, TableDef)>,
    from: Vec<Node>,
    lookup: &'a dyn Fn(&str) -> Option<TableDef>,
}

/// Does `n` read a column, and no parameter? A parameter's type may be
/// inferred from the very cast around it, so nothing over one is touched.
fn reads_column_only(n: &Node) -> bool {
    let (mut column, mut param) = (false, false);
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        match x.node.as_ref() {
            Some(N::ColumnRef(_)) => column = true,
            Some(N::ParamRef(_)) => param = true,
            _ => {}
        }
        Ok(())
    });
    column && !param
}

/// The type of an operand this pass can tell, as `base_type` spells it: a
/// column's declared type, a domain's name for a domain column (`None` for
/// one with a type modifier, which a cast to the bare type changes:
/// `n2::numeric` over a `numeric(10,2)`), a cast's target, or an operator
/// expression's result type, read over the statement's FROM. `None` for
/// anything else.
fn operand_type(n: &Node, ctx: &Ctx) -> Option<String> {
    match n.node.as_ref()? {
        N::ColumnRef(_) => {
            let col = column_of(n, &ctx.rels)?;
            if col.typmod != -1 {
                return None;
            }
            // A domain column is of its domain: a cast to the base type is
            // a RelabelType, which EXPLAIN prints (`(d)::integer`).
            Some(match col.extra.get_str("domain_type") {
                Ok(domain) => domain.to_string(),
                Err(_) => ruleutils::base_type(&col.pg_type),
            })
        }
        // A cast's result is its target (`e.a::int::int`).
        N::TypeCast(tc) if reads_column_only(n) => plain_target(tc),
        N::AExpr(e)
            if AExprKind::try_from(e.kind) == Ok(AExprKind::AexprOp) && reads_column_only(n) =>
        {
            let t = optype::type_in_from(&ctx.from, n, ctx.lookup)?;
            (!t.contains('[')).then(|| ruleutils::base_type(&t))
        }
        _ => None,
    }
}

/// The column a reference names, when exactly one relation has it (or the
/// one it is qualified by).
fn column_of<'r>(n: &Node, rels: &'r [(String, TableDef)]) -> Option<&'r Column> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    let parts: Vec<String> = c
        .fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let mut found = rels
        .iter()
        .filter_map(|(name, def)| match parts.as_slice() {
            [col] => def.column(col),
            [rel, col] if rel == name => def.column(col),
            _ => None,
        });
    let col = found.next()?;
    found.next().is_none().then_some(col)
}

/// The target of a cast this pass may look through: no type modifier, no
/// array bound, as `base_type` spells it.
fn plain_target(tc: &pg_query::protobuf::TypeCast) -> Option<String> {
    let tn = tc.type_name.as_ref()?;
    if !tn.typmods.is_empty() || !tn.array_bounds.is_empty() || tn.setof || tn.pct_type {
        return None;
    }
    Some(ruleutils::base_type(&type_name_of(tn)))
}

/// The operand of a cast to the type it already has, which `coerce_type`
/// returns as it is (no node).
fn same_type_cast(n: &Node, ctx: &Ctx) -> Option<Node> {
    let Some(N::TypeCast(tc)) = n.node.as_ref() else {
        return None;
    };
    let target = plain_target(tc)?;
    let arg = tc.arg.as_deref()?;
    (operand_type(arg, ctx)? == target).then(|| arg.clone())
}

/// The column or operator expression a binary-coercible string cast
/// relabels.
fn relabelled_column(n: &Node, ctx: &Ctx) -> Option<Node> {
    let Some(N::TypeCast(tc)) = n.node.as_ref() else {
        return None;
    };
    if !string_relabel(&plain_target(tc)?) {
        return None;
    }
    let arg = tc.arg.as_deref()?;
    // A cast of a cast collapses too (`b::varchar::text`).
    let inner = relabelled_column(arg, ctx).unwrap_or_else(|| arg.clone());
    string_relabel(&operand_type(&inner, ctx)?).then_some(inner)
}

/// Whether the other operand's type keeps the comparison on `text`.
fn text_operand(n: &Node, ctx: &Ctx) -> bool {
    match n.node.as_ref() {
        Some(N::AConst(c)) => matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_))),
        Some(N::ColumnRef(_)) => column_type(n, &ctx.rels).is_some_and(|t| string_relabel(&t)),
        Some(N::AExpr(_)) => operand_type(n, ctx).is_some_and(|t| string_relabel(&t)),
        Some(N::TypeCast(_)) => relabelled_column(n, ctx).is_some(),
        _ => false,
    }
}

fn strip(n: &mut Node, ctx: &Ctx) -> Result<()> {
    // Casts to their operand's own type first: what is left of a
    // comparison is then what the relabel collapse below reads.
    walk_expr(n, &mut |x| {
        while let Some(arg) = same_type_cast(x, ctx) {
            *x = arg;
        }
        Ok(())
    })?;
    walk_expr(n, &mut |x| {
        let Some(N::AExpr(e)) = x.node.as_mut() else {
            return Ok(());
        };
        if AExprKind::try_from(e.kind) != Ok(AExprKind::AexprOp)
            || !matches!(
                operator_name(e).ok(),
                Some("=" | "<>" | "<" | "<=" | ">" | ">=")
            )
        {
            return Ok(());
        }
        let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
            return Ok(());
        };
        let (lc, rc) = (relabelled_column(l, ctx), relabelled_column(r, ctx));
        if lc.is_none() && rc.is_none() {
            return Ok(());
        }
        if !text_operand(l, ctx) || !text_operand(r, ctx) {
            return Ok(());
        }
        if let Some(c) = lc {
            e.lexpr = Some(Box::new(c));
        }
        if let Some(c) = rc {
            e.rexpr = Some(Box::new(c));
        }
        Ok(())
    })
}

/// Collapse the relabels of an EXPLAINed SELECT's WHERE and JOIN ONs.
pub(crate) fn strip_relabels(
    query: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<()> {
    let N::SelectStmt(s) = query else {
        return Ok(());
    };
    let mut rels = Vec::new();
    for f in &s.from_clause {
        relations(f, lookup, &mut rels);
    }
    if rels.is_empty() {
        return Ok(());
    }
    let ctx = Ctx {
        rels,
        from: s.from_clause.clone(),
        lookup,
    };
    fn ons(n: &mut Node, ctx: &Ctx) -> Result<()> {
        if let Some(N::JoinExpr(j)) = n.node.as_mut() {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                ons(side, ctx)?;
            }
            if let Some(q) = j.quals.as_deref_mut() {
                strip(q, ctx)?;
            }
        }
        Ok(())
    }
    for f in &mut s.from_clause {
        ons(f, &ctx)?;
    }
    if let Some(w) = s.where_clause.as_deref_mut() {
        strip(w, &ctx)?;
    }
    Ok(())
}
