//! One relation's equivalence classes (`equivclass.c`), for a
//! single-relation SELECT's top-level AND conjuncts.
//!
//! `process_equivalence` puts each mergejoinable `=` clause's two sides
//! into one class of its operator family, merging the classes a member is
//! already in; `add_eq_member` keeps one member for sides `equal()`
//! compares alike (a column by its attribute, a constant by its type and
//! value). `generate_base_implied_equalities` then derives the clauses
//! the scan keeps, after the relation's other restrictions:
//!
//! - a class of two members from one clause keeps that clause as written;
//! - a class holding a constant (`_const`) equates each other member with
//!   its first constant, `member = constant`, and a constant member's
//!   equality folds: true is dropped, false is a pseudoconstant gating the
//!   plan (`create_gating_plan`'s `One-Time Filter: false`);
//! - a class of the relation's expressions alone (`_no_const`) equates
//!   each member with the one before it, `previous = member`.
//!
//! Modelled for members of the integer, float, numeric, text, `bpchar`,
//! boolean and date/time families, each side of a clause in one family
//! without a coercion; a column with a collation of its own, a volatile
//! call, a parameter or subquery, or a side not typed here leaves the
//! WHERE as written.

use bson::Bson;
use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::{a_const, AExprKind, BoolExprType, Node as PNode};
use secantus_pgcatalog::TableDef;

/// An operator family's name for a member's type, `None` for a type not
/// modelled here.
fn family(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "int2" | "int4" | "int8" => "integer",
        "float4" | "float8" => "float",
        "numeric" => "numeric",
        "text" | "varchar" => "text",
        "bpchar" => "bpchar",
        "bool" => "bool",
        "date" | "timestamp" | "timestamptz" => "datetime",
        // `record_ops`: a row compared by `record_eq` (RP-1961).
        "record" => "record",
        _ => return None,
    })
}

/// A side of an equality as a class member.
#[derive(Clone)]
struct Member {
    /// `equal()`'s identity: an expression's tree without positions, a
    /// constant's type and value.
    key: String,
    /// The node the derived clause prints.
    node: PNode,
    /// A constant's value.
    value: Option<Bson>,
}

/// A side's type as parse analysis resolves it, `"unknown"` for an untyped
/// literal; `None` where it is not typed here.
fn side_type(n: &PNode, def: &TableDef) -> Option<String> {
    let base = |t: &str| crate::ruleutils::base_type(t.trim_start_matches("pg_catalog."));
    Some(match n.node.as_ref()? {
        N::ColumnRef(c) => {
            let name = match c.fields.last()?.node.as_ref()? {
                N::String(s) => s.sval.clone(),
                _ => return None,
            };
            let col = def.columns.iter().find(|c| c.name == name)?;
            if col.extra.get_str("domain_type").is_ok()
                || crate::collation::column_collation(col).is_some()
            {
                return None;
            }
            base(&col.pg_type)
        }
        N::TypeCast(tc) => base(&crate::type_name_of(tc.type_name.as_ref()?)),
        N::RowExpr(_) => "record".into(),
        N::AConst(c) => match c.val.as_ref()? {
            _ if c.isnull => return None,
            a_const::Val::Ival(_) => "int4".into(),
            a_const::Val::Fval(f) if f.fval.contains(['.', 'e', 'E']) => "numeric".into(),
            a_const::Val::Fval(_) => "int8".into(),
            a_const::Val::Sval(_) => "unknown".into(),
            a_const::Val::Boolval(_) => "bool".into(),
            a_const::Val::Bsval(_) => return None,
        },
        N::AExpr(e) if e.kind == AExprKind::AexprOp as i32 && e.lexpr.is_some() => {
            let op = crate::operator_name(e).ok()?;
            let l = side_type(e.lexpr.as_deref()?, def)?;
            let r = side_type(e.rexpr.as_deref()?, def)?;
            match op {
                // `textcat`, or `anytextcat` / `textanycat` with one
                // operand of another (non-array) type: `text`.
                "||" if [&l, &r]
                    .iter()
                    .any(|t| matches!(t.as_str(), "text" | "varchar" | "bpchar" | "unknown")) =>
                {
                    "text".into()
                }
                "+" | "-" | "*" | "/" | "%" => {
                    let rank = |t: &str| match t {
                        "int2" => Some(2),
                        "int4" => Some(4),
                        "int8" => Some(8),
                        _ => None,
                    };
                    match rank(&l)?.max(rank(&r)?) {
                        2 => "int2".into(),
                        4 => "int4".into(),
                        _ => "int8".into(),
                    }
                }
                _ => return None,
            }
        }
        N::FuncCall(f) if f.agg_order.is_empty() && f.over.is_none() && !f.agg_star => {
            let name = match f.funcname.as_slice() {
                [one] => match one.node.as_ref()? {
                    N::String(s) => s.sval.clone(),
                    _ => return None,
                },
                _ => return None,
            };
            let text_arg = f.args.first().map(|a| side_type(a, def));
            match (name.as_str(), text_arg) {
                (
                    "upper" | "lower" | "initcap" | "btrim" | "ltrim" | "rtrim" | "md5",
                    Some(Some(t)),
                ) if matches!(t.as_str(), "text" | "varchar") => "text".into(),
                _ => return None,
            }
        }
        _ => return None,
    })
}

/// Whether `n` reads a column of the row.
fn reads_row(n: &PNode) -> bool {
    matches!(n.node.as_ref(), Some(N::ColumnRef(_)))
        || n.node.as_ref().is_some_and(|x| {
            x.nodes()
                .iter()
                .any(|(r, _, _, _)| matches!(r, pg_query::NodeRef::ColumnRef(_)))
        })
}

/// Whether `n` holds what this module leaves alone: a parameter, a
/// subquery, an explicit collation or a volatile call.
fn opaque(n: &PNode) -> bool {
    crate::correlated::has_volatile_call(n)
        || n.node.as_ref().is_some_and(|x| {
            std::iter::once(x.to_ref())
                .chain(x.nodes().into_iter().map(|(r, _, _, _)| r))
                .any(|r| {
                    matches!(
                        r,
                        pg_query::NodeRef::ParamRef(_)
                            | pg_query::NodeRef::SubLink(_)
                            | pg_query::NodeRef::CollateClause(_)
                    )
                })
        })
}

/// `n`'s identity as `equal()` sees an expression: its tree with no
/// positions, each column by its name alone (one relation).
fn expr_key(n: &PNode) -> String {
    let mut bare = n.clone();
    let _ = crate::walk_expr(&mut bare, &mut |x| {
        if let Some(N::ColumnRef(c)) = x.node.as_mut() {
            if let Some(last) = c.fields.last().cloned() {
                c.fields = vec![last];
            }
        }
        Ok(())
    });
    crate::ruleutils::without_locations(&format!("{:?}", bare.node))
}

/// A constant side of type `ty` (an untyped literal resolved to it), with
/// the node that prints it as that type's Const.
fn constant(n: &PNode, ty: &str) -> Option<Member> {
    // A row of constants is the record Const `eval_const_expressions`
    // folds it to (RP-1961), one member per value.
    if ty == "record" {
        let row = match n.node.as_ref()? {
            N::RowExpr(_) => true,
            N::TypeCast(tc) => matches!(
                tc.arg.as_deref().and_then(|a| a.node.as_ref()),
                Some(N::RowExpr(_))
            ),
            _ => false,
        };
        if !row || reads_row(n) || opaque(n) {
            return None;
        }
        let value = crate::const_value(n, &[]).ok()?;
        crate::record_fields(&value)?;
        return Some(Member {
            key: format!("const record {value:?}"),
            node: n.clone(),
            value: Some(value),
        });
    }
    let folded = |n: &PNode| -> bool {
        let mut leaf = n;
        while let Some(N::TypeCast(tc)) = leaf.node.as_ref() {
            match tc.arg.as_deref() {
                Some(a) => leaf = a,
                None => return false,
            }
        }
        matches!(leaf.node.as_ref(), Some(N::AConst(c)) if !c.isnull)
    };
    if !folded(n) {
        return None;
    }
    // `varchar` has no `=` of its own: texteq's coercion makes its
    // constant a `text` Const, one member with a `text` literal's.
    let ty = if ty == "varchar" { "text" } else { ty };
    let untyped = matches!(
        n.node.as_ref(),
        Some(N::AConst(c)) if matches!(c.val, Some(a_const::Val::Sval(_)))
    );
    let relabelled = matches!(
        n.node.as_ref(),
        Some(N::TypeCast(tc)) if tc.type_name.as_ref().is_some_and(|t| crate::ruleutils::base_type(&crate::type_name_of(t)) == "varchar")
    );
    // An untyped literal is a Const of the type it resolves to.
    let node = match n.node.as_ref() {
        _ if untyped || relabelled => PNode {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(n.clone())),
                type_name: Some(pg_query::protobuf::TypeName {
                    names: vec![PNode {
                        node: Some(N::String(pg_query::protobuf::String {
                            sval: ty.to_string(),
                        })),
                    }],
                    typemod: -1,
                    location: -1,
                    ..Default::default()
                }),
                location: -1,
            }))),
        },
        _ => n.clone(),
    };
    let value = crate::const_value(&node, &[]).ok()?;
    if value == Bson::Null {
        return None;
    }
    let shown = match &value {
        Bson::String(s) if ty == "bpchar" => s.trim_end_matches(' ').to_string(),
        v => format!("{v:?}"),
    };
    Some(Member {
        key: format!("const {ty} {shown}"),
        node,
        value: Some(value),
    })
}

/// Do two constants of one family compare equal under its `=`?
fn equal_constants(a: &Bson, b: &Bson, family: &str) -> Option<bool> {
    // Two records compare by `record_eq`, which checks each field pair it
    // reaches; one it cannot compare is left unmodelled.
    if family == "record" {
        let (fa, fb) = (crate::record_fields(a)?, crate::record_fields(b)?);
        let (ta, tb) = (crate::record_field_types(a), crate::record_field_types(b));
        let types = ta.as_deref().zip(tb.as_deref());
        return match crate::record_compare("=", fa, fb, true, types).ok()? {
            Bson::Boolean(x) => Some(x),
            _ => None,
        };
    }
    Some(match (a, b) {
        (Bson::String(x), Bson::String(y)) if family == "bpchar" => {
            x.trim_end_matches(' ') == y.trim_end_matches(' ')
        }
        (Bson::String(x), Bson::String(y)) => x == y,
        _ => crate::compare_values(a, b)? == std::cmp::Ordering::Equal,
    })
}

/// `l = r`, the operator `=` resolved from its operands' types.
fn equality(l: &PNode, r: &PNode) -> PNode {
    PNode {
        node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
            kind: AExprKind::AexprOp as i32,
            name: vec![PNode {
                node: Some(N::String(pg_query::protobuf::String { sval: "=".into() })),
            }],
            lexpr: Some(Box::new(l.clone())),
            rexpr: Some(Box::new(r.clone())),
            location: -1,
        }))),
    }
}

/// A class: its family, its members in `process_equivalence`'s order, and
/// the clauses it came from.
struct Class {
    family: &'static str,
    members: Vec<Member>,
    sources: Vec<usize>,
}

/// The classes `process_equivalence` builds from one relation's
/// conjuncts `parts`, and which of them are a class's clause; `None` where
/// a shape is met that is not modelled (see the module).
fn build_classes(parts: &[PNode], def: &TableDef) -> Option<(Vec<Class>, Vec<bool>)> {
    let def = def.clone();
    let mut classes: Vec<Class> = Vec::new();
    let mut in_class = vec![false; parts.len()];
    for (i, p) in parts.iter().enumerate() {
        let Some(N::AExpr(e)) = p.node.as_ref() else {
            continue;
        };
        let equals = e.kind == AExprKind::AexprOp as i32
            && matches!(e.name.as_slice(),
                [one] if matches!(one.node.as_ref(), Some(N::String(op)) if op.sval == "="));
        if !equals {
            continue;
        }
        let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
            continue;
        };
        // A clause reading no column, or a column against itself (`x = x`,
        // `IS NOT NULL` already), is no class's.
        if !reads_row(l) && !reads_row(r) {
            continue;
        }
        if opaque(l) || opaque(r) {
            return None;
        }
        let (lt, rt) = (side_type(l, &def)?, side_type(r, &def)?);
        let (lt, rt) = match (lt.as_str(), rt.as_str()) {
            ("unknown", "unknown") => return None,
            ("unknown", _) => (rt.clone(), rt),
            (_, "unknown") => (lt.clone(), lt),
            _ => (lt, rt),
        };
        let fam = family(&lt)?;
        if family(&rt)? != fam {
            return None;
        }
        let member = |n: &PNode, ty: &str| -> Option<Member> {
            if reads_row(n) {
                Some(Member {
                    key: expr_key(n),
                    node: n.clone(),
                    value: None,
                })
            } else {
                constant(n, ty)
            }
        };
        let (lm, rm) = (member(l, &lt)?, member(r, &rt)?);
        if lm.key == rm.key {
            continue;
        }
        in_class[i] = true;
        let find = |key: &str| {
            classes
                .iter()
                .position(|c| c.family == fam && c.members.iter().any(|m| m.key == key))
        };
        match (find(&lm.key), find(&rm.key)) {
            (None, None) => classes.push(Class {
                family: fam,
                members: vec![lm, rm],
                sources: vec![i],
            }),
            (Some(a), None) => {
                classes[a].members.push(rm);
                classes[a].sources.push(i);
            }
            (None, Some(b)) => {
                classes[b].members.push(lm);
                classes[b].sources.push(i);
            }
            (Some(a), Some(b)) if a == b => classes[a].sources.push(i),
            (Some(a), Some(b)) => {
                let merged = classes.remove(b);
                let a = if b < a { a - 1 } else { a };
                classes[a].members.extend(merged.members);
                classes[a].sources.extend(merged.sources);
                classes[a].sources.push(i);
            }
        }
    }
    Some((classes, in_class))
}

/// Are the equivalence classes of one relation's conjuncts `parts` the
/// ones this module models? Where they are, the clauses
/// [`reduce_const_classes`] left share members by derivation (`b = upper(b)`
/// after `(a)::text || 'x' = b`), and are ordered and estimated as such.
pub(crate) fn conjuncts_modelled(parts: &[&PNode], def: &TableDef) -> bool {
    let owned: Vec<PNode> = parts.iter().map(|p| (*p).clone()).collect();
    build_classes(&owned, def).is_some()
}

/// A single-relation SELECT's classes of rows holding two record
/// constants, as planning folds them: `generate_base_implied_equalities_const`
/// runs `record_eq` over the constants, which checks each field pair it
/// reaches, so two `unknown` fields are 42883 `could not identify an
/// equality operator for type unknown` however many rows the scan would
/// meet; and two unequal ones gate the plan, `One-Time Filter: false`,
/// no row compared (RP-1961). `Ok(true)` for such a gate.
pub(crate) fn record_class_gate(
    query: &N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> crate::Result<bool> {
    let N::SelectStmt(s) = query else {
        return Ok(false);
    };
    let ([item], Some(where_clause)) = (s.from_clause.as_slice(), s.where_clause.as_deref()) else {
        return Ok(false);
    };
    let Some(N::RangeVar(rv)) = item.node.as_ref() else {
        return Ok(false);
    };
    let Some(def) = lookup(&rv.relname) else {
        return Ok(false);
    };
    fn flatten(n: &PNode, out: &mut Vec<PNode>) {
        match n.node.as_ref() {
            Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => {
                for a in &b.args {
                    flatten(a, out);
                }
            }
            _ => out.push(n.clone()),
        }
    }
    let mut parts = Vec::new();
    flatten(where_clause, &mut parts);
    let Some((classes, _)) = build_classes(&parts, &def) else {
        return Ok(false);
    };
    let mut gated = false;
    for c in classes.iter().filter(|c| c.family == "record") {
        let mut constants = c.members.iter().filter_map(|m| m.value.as_ref());
        let Some(first) = constants.next() else {
            continue;
        };
        for v in constants {
            let (Some(fa), Some(fb)) = (crate::record_fields(v), crate::record_fields(first))
            else {
                continue;
            };
            let (ta, tb) = (
                crate::record_field_types(v),
                crate::record_field_types(first),
            );
            let equal = crate::record_compare("=", fa, fb, true, ta.as_deref().zip(tb.as_deref()))?;
            gated |= equal == Bson::Boolean(false);
        }
    }
    Ok(gated)
}

/// The clauses `generate_base_implied_equalities` leaves a single-relation
/// SELECT's scan, in place of its WHERE's equalities: the WHERE rewritten,
/// and how many `false` gates its constants make. `None` (the WHERE as
/// written) where no class derives anything, or a shape is met that is not
/// modelled (see the module).
pub(crate) fn reduce_const_classes(
    query: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<usize> {
    let N::SelectStmt(s) = query else {
        return None;
    };
    let [item] = s.from_clause.as_slice() else {
        return None;
    };
    let Some(N::RangeVar(rv)) = item.node.as_ref() else {
        return None;
    };
    let def = lookup(&rv.relname)?;
    let where_clause = s.where_clause.as_deref()?;
    fn flatten(n: &PNode, out: &mut Vec<PNode>) {
        match n.node.as_ref() {
            Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => {
                for a in &b.args {
                    flatten(a, out);
                }
            }
            _ => out.push(n.clone()),
        }
    }
    let mut parts = Vec::new();
    flatten(where_clause, &mut parts);
    let (classes, in_class) = build_classes(&parts, &def)?;
    // Nothing to derive: each class is one clause's two members.
    if classes
        .iter()
        .all(|c| c.members.len() == 2 && c.sources.len() == 1)
    {
        return None;
    }
    let mut derived: Vec<PNode> = Vec::new();
    let mut gates = 0usize;
    for c in &classes {
        if c.members.len() == 2 && c.sources.len() == 1 {
            derived.push(parts[c.sources[0]].clone());
            continue;
        }
        match c.members.iter().find(|m| m.value.is_some()) {
            Some(k) => {
                for m in &c.members {
                    if m.key == k.key {
                        continue;
                    }
                    match (&m.value, &k.value) {
                        (Some(a), Some(b)) => {
                            if !equal_constants(a, b, c.family)? {
                                gates += 1;
                            }
                        }
                        _ => derived.push(equality(&m.node, &k.node)),
                    }
                }
            }
            None => {
                for pair in c.members.windows(2) {
                    derived.push(equality(&pair[0].node, &pair[1].node));
                }
            }
        }
    }
    let mut kept: Vec<PNode> = parts
        .into_iter()
        .zip(in_class)
        .filter_map(|(p, c)| (!c).then_some(p))
        .collect();
    kept.extend(derived);
    let new_where = match <[PNode; 1]>::try_from(kept) {
        Ok([one]) => one,
        Err(args) if args.is_empty() => return None,
        Err(args) => PNode {
            node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                xpr: None,
                boolop: BoolExprType::AndExpr as i32,
                args,
                location: -1,
            }))),
        },
    };
    s.where_clause = Some(Box::new(new_where));
    Some(gates)
}

#[cfg(test)]
mod tests {
    #[test]
    fn families_cover_the_cross_type_integer_operators() {
        assert_eq!(super::family("int2"), super::family("int8"));
        assert_ne!(super::family("int4"), super::family("numeric"));
        assert_eq!(super::family("varchar"), super::family("text"));
        assert_ne!(super::family("bpchar"), super::family("text"));
    }
}
