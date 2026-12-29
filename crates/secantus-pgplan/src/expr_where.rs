//! A WHERE over an indexed EXPRESSION reads the expression index.
//!
//! An expression index keeps each row's computed value in a hidden field
//! (`__sqlexpr_<name>`, maintained by the executor), so `lower(t) = 'x'` is
//! the field compared with `'x'` -- which the storage index serves, where the
//! expression evaluated per row scanned the table (2.4 s at 20,000 rows).
//!
//! Only an index WITHOUT a predicate is used: a partial index's field is
//! absent from the rows its predicate excludes, which a plain WHERE would
//! still have to see. A row whose value is NULL has no field either, which is
//! exactly right: `NULL = x`, `NULL < x` and `NULL <> x` are never true.

use super::*;

/// A table's usable expression indexes: `(expression SQL, hidden field)`.
/// Supplied by the executor, which can list indexes; the planner cannot.
pub type ExprIndexHook<'a> = dyn Fn(&str) -> Vec<(String, String)> + 'a;
type Hook = ExprIndexHook<'static>;

thread_local! {
    static HOOK: std::cell::Cell<Option<*const Hook>> = const { std::cell::Cell::new(None) };
}

/// Whether stored field `field` is an expression index's hidden field:
/// `__sqlexpr_<index>` for an index keyed on one expression,
/// `__sqlexpr<n>_<index>` for key `n` of one keyed on several (RP-1797).
pub fn is_expression_field(field: &str) -> bool {
    field.starts_with("__sqlexpr")
}

/// Run `f` with `hook` as the source of expression indexes.
pub fn with_expr_index_hook<R>(hook: &ExprIndexHook<'_>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<*const Hook>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HOOK.with(|r| r.set(self.0));
        }
    }
    // SAFETY: as `with_sequence_hook` -- only the lifetime is erased, and
    // `Restore` reinstates the previous pointer before the borrow ends.
    let ptr: *const Hook =
        unsafe { std::mem::transmute::<*const ExprIndexHook<'_>, *const Hook>(hook) };
    let _restore = Restore(HOOK.with(|r| r.replace(Some(ptr))));
    f()
}

fn indexes_of(table: &str) -> Vec<(String, String)> {
    let Some(ptr) = HOOK.with(|r| r.get()) else {
        return Vec::new();
    };
    // SAFETY: installed by `with_expr_index_hook`, which outlives this call.
    let hook = unsafe { &*ptr };
    hook(table)
}

/// A constant operand: a literal, a cast of one, or a parameter.
fn is_constant(n: &pg_query::protobuf::Node) -> bool {
    match n.node.as_ref() {
        Some(N::AConst(_)) | Some(N::ParamRef(_)) => true,
        Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(is_constant),
        Some(N::List(l)) => l.items.iter().all(is_constant),
        _ => false,
    }
}

/// `e`'s expression as an index's expression is written, normalized
/// ([`normalized_expression`]): each parameter standing for a column of the
/// row named as that column. `None` for anything but a row expression over
/// columns alone.
pub fn row_expression_sql(e: &ColumnExpr) -> Option<String> {
    let node = row_expression_node(e)?;
    normalized_expression(&deparse_expr(&node).ok()?)
}

/// `e`'s expression with each parameter standing for a column of the row
/// that column's reference; `None` where it reads a statement parameter.
fn row_expression_node(e: &ColumnExpr) -> Option<pg_query::protobuf::Node> {
    let ColumnExpr::Row {
        expr,
        fields,
        params,
        ..
    } = e
    else {
        return None;
    };
    let mut node = (**expr).clone();
    let mut ok = true;
    let _ = crate::walk_expr(&mut node, &mut |x| {
        if let Some(N::ParamRef(p)) = x.node.as_ref() {
            let at = usize::try_from(p.number)
                .ok()
                .and_then(|n| n.checked_sub(params.len() + 1));
            match at.and_then(|i| fields.get(i)) {
                Some((name, _, _)) => {
                    *x = pg_query::protobuf::Node {
                        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                            fields: vec![string_node(name)],
                            location: -1,
                        })),
                    }
                }
                None => ok = false,
            }
        }
        Ok(())
    });
    ok.then_some(node)
}

/// Whether `residual`, the per-row part of a one-table WHERE, sets the
/// expression `sql` ([`row_expression_sql`]), of type `ty`, equal to a
/// non-NULL constant in a top-level conjunct, the constant of the
/// expression's btree operator family: it is then in the expression's
/// equivalence class (`generate_base_implied_equalities_const`), and an
/// ORDER BY of the expression is a redundant pathkey
/// (`pathkey_is_redundant`). A literal the expression's type does not take
/// unconverted (`(a + 1) = 5.0` over an integer compares the expression
/// cast) answers `false`.
pub fn residual_fixes_expression(residual: &ColumnExpr, sql: &str, ty: &str) -> bool {
    row_expression_node(residual).is_some_and(|node| where_fixes_expression(&node, sql, ty))
}

/// [`residual_fixes_expression`] over a WHERE clause as written, before it
/// is lowered: an InitPlan's output Param there is a NULL of its type
/// marked as the Param ([`crate::initplan::init_plan_param`]), which a
/// lowered filter cannot tell from a NULL (RP-2139).
pub(crate) fn where_fixes_expression(node: &pg_query::protobuf::Node, sql: &str, ty: &str) -> bool {
    let conjuncts: Vec<&pg_query::protobuf::Node> = match node.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => b.args.iter().collect(),
        _ => vec![node],
    };
    let in_class = |n: &pg_query::protobuf::Node| -> bool {
        use pg_query::protobuf::a_const::Val;
        // An InitPlan's output Param is a pseudoconstant member of the
        // class too (`ec_has_const`), where its type is in the
        // expression's btree operator family (RP-2139).
        if crate::initplan::init_plan_param(n).is_some() {
            let Some(N::TypeCast(t)) = n.node.as_ref() else {
                return false;
            };
            return t
                .type_name
                .as_ref()
                .is_some_and(|tn| same_btree_family(ty, &crate::type_name_of(tn)));
        }
        let Some(N::AConst(c)) = n.node.as_ref() else {
            return false;
        };
        if c.isnull {
            return false;
        }
        match c.val.as_ref() {
            // An untyped literal takes the expression's type.
            Some(Val::Sval(_)) => true,
            Some(Val::Ival(_)) => matches!(
                ty,
                "int2" | "int4" | "int8" | "float4" | "float8" | "numeric"
            ),
            Some(Val::Fval(_)) => matches!(ty, "float4" | "float8" | "numeric"),
            Some(Val::Boolval(_)) => ty == "bool",
            _ => false,
        }
    };
    let is_expression = |n: &pg_query::protobuf::Node| {
        deparse_expr(n)
            .ok()
            .and_then(|t| normalized_expression(&t))
            .is_some_and(|t| t == sql)
    };
    conjuncts.into_iter().any(|c| {
        let Some(N::AExpr(e)) = c.node.as_ref() else {
            return false;
        };
        if AExprKind::try_from(e.kind) != Ok(AExprKind::AexprOp) || operator_name(e) != Ok("=") {
            return false;
        }
        let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
            return false;
        };
        (is_expression(l) && in_class(r)) || (in_class(l) && is_expression(r))
    })
}

/// Whether two types' equality is one btree operator family's
/// (`integer_ops`, `float_ops`), so a comparison of the two joins one
/// equivalence class.
fn same_btree_family(a: &str, b: &str) -> bool {
    let family = |t: &str| match t {
        "int2" | "int4" | "int8" => "integer_ops",
        "float4" | "float8" => "float_ops",
        _ => "",
    };
    a == b || (!family(a).is_empty() && family(a) == family(b))
}

/// `w` with every top-level comparison of an indexed expression against a
/// constant reading the expression's hidden field, and `def` with that field
/// as a column; `None` when nothing applies.
pub(crate) fn rewrite(
    w: &pg_query::protobuf::Node,
    def: &TableDef,
) -> Option<(pg_query::protobuf::Node, TableDef)> {
    if def.name.is_empty() {
        return None;
    }
    let mut indexes: Vec<(String, String)> = indexes_of(&def.name)
        .into_iter()
        .filter_map(|(sql, field)| Some((normalized_expression(&sql)?, field)))
        .collect();
    // An unsized `bpchar` PRIMARY KEY keeps the value as written in its own
    // field and its key, trimmed, in its key field (RP-693): `_id`, or
    // `_id.<name>` in a composite key, is its index.
    let mut key_fields: Vec<String> = Vec::new();
    for c in def.columns.iter().filter(|c| c.is_written_bpchar_key()) {
        if let Some(sql) = normalized_expression(&scalar::quote_identifier(&c.name)) {
            indexes.push((sql, c.key_field()));
            key_fields.push(c.key_field());
        }
    }
    if indexes.is_empty() {
        return None;
    }
    let field_of = |n: &pg_query::protobuf::Node| -> Option<String> {
        // A bare column reads its own field, unless it is a `bpchar` keyed
        // trimmed (`bcTruelen`): its index field holds exactly `a::text`,
        // so a comparison against it is `bpchareq` / `bpcharlt` (RP-693).
        if let Some(N::ColumnRef(c)) = n.node.as_ref() {
            let col = column_ref_name(c).and_then(|name| def.column(&name))?;
            if col.pg_type != "bpchar" {
                return None;
            }
        }
        // A column written through its relation's name or alias (`lower(x.t)`)
        // is the column the index's expression names (`lower(t)`): the
        // qualifier is taken off a reference to one of the table's columns,
        // as the filter reads such a column (RP-1792).
        let mut bare = n.clone();
        let _ = crate::walk_expr(&mut bare, &mut |x| {
            if let Some(N::ColumnRef(c)) = x.node.as_mut() {
                if c.fields.len() > 1
                    && column_ref_name(c).is_some_and(|name| def.column(&name).is_some())
                {
                    c.fields.drain(..c.fields.len() - 1);
                }
            }
            Ok(())
        });
        let printed = deparse_expr(&bare).ok()?;
        indexes
            .iter()
            .find(|(sql, _)| *sql == printed)
            .map(|(_, f)| f.clone())
    };
    let column = |field: &str| pg_query::protobuf::Node {
        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields: vec![string_node(field)],
            location: -1,
        })),
    };
    let mut used: Vec<String> = Vec::new();
    let mut out = w.clone();
    let mut visit = |c: &mut pg_query::protobuf::Node| {
        let Some(N::AExpr(e)) = c.node.as_mut() else {
            return;
        };
        let kind = AExprKind::try_from(e.kind);
        let ordering = kind == Ok(AExprKind::AexprOp)
            && matches!(
                operator_name(e),
                Ok("=" | "<>" | "!=" | "<" | "<=" | ">" | ">=")
            );
        // A pattern match of the expression with a constant pattern: as a
        // comparison, `examine_variable` finds the index expression's
        // statistics for it, and `patternsel` reads them (RP-1793).
        let pattern = match kind {
            Ok(AExprKind::AexprLike | AExprKind::AexprIlike) => true,
            Ok(AExprKind::AexprOp) => {
                matches!(operator_name(e), Ok("~" | "~*" | "!~" | "!~*"))
            }
            _ => false,
        };
        let comparison = ordering
            || pattern
            || matches!(
                kind,
                Ok(AExprKind::AexprIn | AExprKind::AexprBetween | AExprKind::AexprNotBetween)
            );
        if !comparison {
            return;
        }
        let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
            return;
        };
        if let (Some(f), true) = (field_of(l), is_constant(r)) {
            e.lexpr = Some(Box::new(column(&f)));
            used.push(f);
        } else if ordering {
            if let (true, Some(f)) = (is_constant(l), field_of(r)) {
                e.rexpr = Some(Box::new(column(&f)));
                used.push(f);
            }
        }
    };
    match out.node.as_mut() {
        Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => {
            for a in &mut b.args {
                visit(a);
            }
        }
        _ => visit(&mut out),
    }
    if used.is_empty() {
        return None;
    }
    let mut extended = def.clone();
    for (sql, field) in &indexes {
        if !used.contains(field) || extended.column(field).is_some() {
            continue;
        }
        let is_key = key_fields.contains(field);
        let ty = if is_key {
            "bpchar".to_string()
        } else {
            plan_check_expression(sql, def)
                .map(|e| column_expr_type(&e).to_string())
                .ok()
                .filter(|t| !t.is_empty())?
        };
        let mut col = Column::new(field, &ty, false);
        if is_key {
            // A path into `_id`, not a column whose name holds a dot
            // (`is_literal_only_column_field`).
            col.field_override = Some(field.clone());
        }
        if ty == "bpchar" {
            // A `bpchar` key field holds its value trimmed (`bcTruelen`), so
            // an MQL filter compares it as `bpchareq` (RP-693).
            col.extra.insert(crate::TRIMMED_BPCHAR_KEY, true);
        }
        extended.columns.push(col);
    }
    Some((out, extended))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn where_of(sql: &str) -> pg_query::protobuf::Node {
        let tree = pg_query::parse(&format!("select * from x y where {sql}")).expect("parses");
        let Some(N::SelectStmt(s)) = tree.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.clone())
        else {
            panic!("not a SELECT");
        };
        *s.where_clause.expect("a WHERE")
    }

    /// An ORDER BY of an expression the WHERE sets equal to a constant of
    /// its type is a redundant pathkey; one the WHERE bounds, casts first
    /// or compares with NULL is not (RP-1797).
    #[test]
    fn an_expression_equal_to_a_constant_is_fixed() {
        let def = TableDef::new(
            "x",
            vec![
                Column::new("a", "int4", false),
                Column::new("t", "text", false),
            ],
        );
        let planned = |sql: &str| plan_check_expression(sql, &def).expect(sql);
        let lower = row_expression_sql(&planned("lower( t )")).expect("a row expression");
        assert_eq!(lower, "lower(t)");
        let sum = row_expression_sql(&planned("a + 1")).expect("a row expression");
        for (sql, key, ty, fixed) in [
            ("lower(t) = 't3'", &lower, "text", true),
            ("'t3' = lower(t)", &lower, "text", true),
            ("a > 0 and lower(t) = 't3'", &lower, "text", true),
            ("lower(t) > 't3'", &lower, "text", false),
            ("lower(t) = 't3' or a > 0", &lower, "text", false),
            ("upper(t) = 'T3'", &lower, "text", false),
            ("a + 1 = 5", &sum, "int4", true),
            ("a + 1 = 5.0", &sum, "int4", false),
        ] {
            assert_eq!(
                residual_fixes_expression(&planned(sql), key, ty),
                fixed,
                "{sql}"
            );
        }
    }

    /// `match_index_to_operand` compares the expression, not its spelling:
    /// a column written through its relation's alias is the index's
    /// `lower(t)` (RP-1792). A name that is no column of the table keeps
    /// its qualifier, and matches nothing.
    #[test]
    fn a_qualified_column_matches_the_index_expression() {
        let def = TableDef::new("x", vec![Column::new("t", "text", false)]);
        let hook = |table: &str| {
            if table == "x" {
                vec![("lower(t)".to_string(), "__sqlexpr_l".to_string())]
            } else {
                Vec::new()
            }
        };
        with_expr_index_hook(&hook, || {
            for sql in ["lower(t) = 'x5'", "lower(y.t) = 'x5'", "lower(x.t) = 'x5'"] {
                let (w, _) = rewrite(&where_of(sql), &def).expect(sql);
                assert!(format!("{w:?}").contains("__sqlexpr_l"), "{sql}");
            }
            assert!(rewrite(&where_of("lower(y.u) = 'x5'"), &def).is_none());
            // A pattern match of the expression reads it too (RP-1793); a
            // pattern on the left is no match of it.
            for sql in [
                "lower(t) like 'x1%'",
                "lower(y.t) not ilike 'x1%'",
                "lower(t) ~ '^x1'",
                "lower(t) !~* '^x1'",
            ] {
                let (w, _) = rewrite(&where_of(sql), &def).expect(sql);
                assert!(format!("{w:?}").contains("__sqlexpr_l"), "{sql}");
            }
            assert!(rewrite(&where_of("'x1' ~ lower(t)"), &def).is_none());
        });
    }
}
