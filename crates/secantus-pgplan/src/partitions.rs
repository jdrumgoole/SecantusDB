//! Declarative partitioning: `PARTITION BY`, `PARTITION OF`, and the bounds.
//!
//! The rows of a partition tree live in its ROOT table. A partition is a
//! table in the catalog -- it has columns, shows in `pg_class`, can be named
//! anywhere a table can -- and the executor installs it for the planner as a
//! view over its parent restricted to its bound, checked `CASCADED`. So a read
//! of a partition sees exactly its rows, a write through one is held to its
//! bound, and an `UPDATE` through the parent that changes the key simply moves
//! the row, which is what PostgreSQL 14 does.
//!
//! What this module does is the planning half: it reads the clauses into
//! catalog keys (`partition_by` on a partitioned table, `partition_of` and
//! `partition_bound` on a partition) and lowers `PARTITION OF parent` into
//! `LIKE parent`, so the partition gets its parent's columns. Turning a bound
//! into a condition needs the key columns' types, so that is the executor's,
//! via [`bound_condition`].

use super::*;

/// The SQL of one bound datum, or `MINVALUE` / `MAXVALUE`.
fn datum_sql(n: &pg_query::protobuf::Node) -> Result<String> {
    use pg_query::protobuf::PartitionRangeDatumKind as K;
    match n.node.as_ref() {
        Some(N::PartitionRangeDatum(d)) => match K::try_from(d.kind) {
            Ok(K::PartitionRangeDatumMinvalue) => Ok("MINVALUE".into()),
            Ok(K::PartitionRangeDatumMaxvalue) => Ok("MAXVALUE".into()),
            _ => datum_sql(
                d.value
                    .as_deref()
                    .ok_or_else(|| Error::Parse("empty bound".into()))?,
            ),
        },
        // The raw grammar reads MINVALUE / MAXVALUE as column references.
        Some(N::ColumnRef(c)) => match column_ref_name(c).as_deref() {
            Some("minvalue") => Ok("MINVALUE".into()),
            Some("maxvalue") => Ok("MAXVALUE".into()),
            _ => Err(Error::Sqlstate(
                "42P17",
                "cannot use column reference in partition bound expression".into(),
            )),
        },
        _ => deparse_expr(n),
    }
}

/// The key under which [`bound_document`] records where the clause and its
/// datums were written. It is for the statement's own errors and never
/// reaches the catalog: `prepare_partition` takes it out.
pub const BOUND_LOCATIONS: &str = "locations";

/// Where one bound datum was written: a `PartitionRangeDatum`'s own
/// location, an expression's `exprLocation` otherwise; -1 when unknown.
fn datum_location(n: &pg_query::protobuf::Node) -> i32 {
    match n.node.as_ref() {
        Some(N::PartitionRangeDatum(d)) => d.location,
        // `exprLocation` of a cast is its leftmost part, the type's name
        // included: `date '2024-01-10'` is reported at `date`.
        Some(N::TypeCast(tc)) => [
            tc.arg.as_deref().map_or(-1, datum_location),
            tc.type_name.as_ref().map_or(-1, |t| t.location),
            tc.location,
        ]
        .into_iter()
        .filter(|l| *l >= 0)
        .min()
        .unwrap_or(-1),
        _ => crate::expr_location(n).unwrap_or(-1),
    }
}

/// A `FOR VALUES` / `DEFAULT` clause as a catalog document, with the parse
/// locations `check_new_partition_bound` points its errors at under
/// [`BOUND_LOCATIONS`]: the clause's (`spec`) and each datum's, by field.
pub fn bound_document(b: &pg_query::protobuf::PartitionBoundSpec) -> Result<Document> {
    let list = |nodes: &[pg_query::protobuf::Node]| -> Result<Vec<Bson>> {
        nodes
            .iter()
            .map(|n| datum_sql(n).map(Bson::String))
            .collect()
    };
    let at = |nodes: &[pg_query::protobuf::Node]| -> Vec<Bson> {
        nodes
            .iter()
            .map(|n| Bson::Int32(datum_location(n)))
            .collect()
    };
    if b.is_default {
        return Ok(bson::doc! {
            "kind": "default",
            BOUND_LOCATIONS: {"spec": b.location},
        });
    }
    match b.strategy.as_str() {
        "r" => Ok(bson::doc! {
            "kind": "range",
            "from": list(&b.lowerdatums)?,
            "to": list(&b.upperdatums)?,
            BOUND_LOCATIONS: {
                "spec": b.location,
                "from": at(&b.lowerdatums),
                "to": at(&b.upperdatums),
            },
        }),
        "l" => Ok(bson::doc! {
            "kind": "list",
            "values": list(&b.listdatums)?,
            BOUND_LOCATIONS: {"spec": b.location, "values": at(&b.listdatums)},
        }),
        "h" => Ok(bson::doc! {
            "kind": "hash",
            "modulus": b.modulus,
            "remainder": b.remainder,
            BOUND_LOCATIONS: {"spec": b.location},
        }),
        _ => Err(Error::Unsupported("this partition bound".into())),
    }
}

/// Lower a `CREATE TABLE`'s partitioning clauses: the statement to plan in
/// their place and the catalog keys the new table carries.
pub(crate) fn lower_create(
    c: &pg_query::protobuf::CreateStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<(
    pg_query::protobuf::CreateStmt,
    Document,
    Vec<pg_query::protobuf::ColumnDef>,
)> {
    let mut column_options = Vec::new();
    use pg_query::protobuf::PartitionStrategy as PS;
    let mut out = c.clone();
    let mut extra = Document::new();
    if let Some(spec) = c.partspec.as_ref() {
        let strategy = match PS::try_from(spec.strategy) {
            Ok(PS::Range) => "range",
            Ok(PS::List) => "list",
            Ok(PS::Hash) => "hash",
            _ => return Err(Error::Unsupported("this partitioning strategy".into())),
        };
        let mut columns = Vec::new();
        // Which keys are expressions (`partattrs` 0): a column's name may
        // look like an expression's text (RP-1449).
        let mut expression = Vec::new();
        // Each key's COLLATE and operator class as written, resolved once
        // the table's columns are (`key_types`): the element's own COLLATE,
        // and the one a key expression carries at its top.
        let (mut key_collate, mut expr_collate, mut key_opclass) =
            (Vec::new(), Vec::new(), Vec::new());
        let name_of = |nodes: &[pg_query::protobuf::Node]| -> Vec<Bson> {
            nodes
                .iter()
                .filter_map(|n| match n.node.as_ref() {
                    Some(N::String(s)) => Some(Bson::String(s.sval.clone())),
                    _ => None,
                })
                .collect()
        };
        for p in &spec.part_params {
            let Some(N::PartitionElem(e)) = p.node.as_ref() else {
                continue;
            };
            let mut outer = Bson::Null;
            // An expression key is kept as its SQL, parenthesised; its type
            // is settled once the table's columns are (see `key_types`).
            match e.expr.as_deref() {
                Some(expr) => {
                    // `ComputePartitionAttrs` strips any top-level COLLATE,
                    // so `(x COLLATE y)` is `x COLLATE y`, and a key that is
                    // then a bare column is that column.
                    let mut inner = expr;
                    while let Some(N::CollateClause(cc)) = inner.node.as_ref() {
                        if outer == Bson::Null {
                            outer = Bson::String(collation::clause_name(cc));
                        }
                        let Some(arg) = cc.arg.as_deref() else {
                            break;
                        };
                        inner = arg;
                    }
                    match inner.node.as_ref() {
                        Some(N::ColumnRef(c))
                            if c.fields.len() == 1 && column_ref_name(c).is_some() =>
                        {
                            columns.push(Bson::String(column_ref_name(c).unwrap_or_default()));
                            expression.push(Bson::Boolean(false));
                        }
                        _ => {
                            columns.push(Bson::String(format!("({})", deparse_expr(inner)?)));
                            expression.push(Bson::Boolean(true));
                        }
                    }
                }
                None if !e.name.is_empty() => {
                    columns.push(Bson::String(e.name.clone()));
                    expression.push(Bson::Boolean(false));
                }
                None => return Err(Error::Parse("an empty partition key".into())),
            }
            key_collate.push(name_of(&e.collation).pop().unwrap_or(Bson::Null));
            expr_collate.push(outer);
            let opclass = name_of(&e.opclass);
            key_opclass.push(if opclass.is_empty() {
                Bson::Null
            } else {
                Bson::Array(opclass)
            });
        }
        if strategy == "list" && columns.len() > 1 {
            return Err(Error::Sqlstate(
                "42P17",
                "cannot use \"list\" partition strategy with more than one column".into(),
            ));
        }
        extra.insert(
            "partition_by",
            bson::doc! {
                "strategy": strategy,
                "columns": columns,
                "expression": expression,
                "key_collate": key_collate,
                "expr_collate": expr_collate,
                "key_opclass": key_opclass,
            },
        );
        out.partspec = None;
    }
    match (c.partbound.as_ref(), c.inh_relations.first()) {
        (Some(bound), Some(parent)) => {
            let Some(N::RangeVar(parent)) = parent.node.as_ref() else {
                return Err(Error::Parse("PARTITION OF without a parent".into()));
            };
            let name = relation_name(parent);
            if lookup(&name).is_none() {
                return Err(Error::UndefinedTable(name));
            }
            extra.insert("partition_of", name);
            extra.insert("partition_bound", bound_document(bound)?);
            // The partition's columns are its parent's.
            const DEFAULTS: u32 = 1 << 3;
            const GENERATED: u32 = 1 << 4;
            let like = pg_query::protobuf::Node {
                node: Some(N::TableLikeClause(pg_query::protobuf::TableLikeClause {
                    relation: Some(parent.clone()),
                    options: DEFAULTS | GENERATED,
                    relation_oid: 0,
                })),
            };
            // Table constraints carry across as written; a column's own
            // options (`v NOT NULL`, `s DEFAULT ...`, a column CHECK) are
            // applied to the inherited column once the table is planned
            // (`apply_column_options`).
            let mut elts = vec![like];
            for e in &c.table_elts {
                match e.node.as_ref() {
                    Some(N::Constraint(_)) => elts.push(e.clone()),
                    Some(N::ColumnDef(cd)) => column_options.push((**cd).clone()),
                    _ => {}
                }
            }
            out.table_elts = elts;
            out.inh_relations.clear();
            out.partbound = None;
        }
        (None, Some(_)) => {
            return Err(Error::Unsupported("table inheritance (INHERITS)".into()));
        }
        _ => {}
    }
    Ok((out, extra, column_options))
}

/// A partition's column options, applied to the columns it took from its
/// parent: each is planned as a one-column table of the parent column's
/// type, and its NOT NULL, default, key and CHECKs carried over.
pub(crate) fn apply_column_options(
    def: &mut TableDef,
    options: &[pg_query::protobuf::ColumnDef],
) -> Result<()> {
    for cd in options {
        let Some(col) = def.columns.iter().find(|c| c.name == cd.colname).cloned() else {
            return Err(Error::UndefinedColumn(cd.colname.clone()));
        };
        let mut typed = cd.clone();
        typed.type_name = Some(type_name_node(&col.pg_type));
        let stmt = pg_query::protobuf::CreateStmt {
            relation: Some(pg_query::protobuf::RangeVar {
                relname: def.name.clone(),
                inh: true,
                relpersistence: "p".into(),
                ..Default::default()
            }),
            table_elts: vec![pg_query::protobuf::Node {
                node: Some(N::ColumnDef(Box::new(typed))),
            }],
            oncommit: pg_query::protobuf::OnCommitAction::OncommitNoop as i32,
            ..Default::default()
        };
        let Statement::CreateTable(one, _) = plan_create(&stmt, true)? else {
            return Err(Error::Internal("a partition column's options".into()));
        };
        let Some(planned) = one.columns.first() else {
            continue;
        };
        if let Some(target) = def.columns.iter_mut().find(|c| c.name == cd.colname) {
            if !planned.nullable {
                target.nullable = false;
            }
            if planned.pk {
                target.pk = true;
            }
            if planned.default.is_some() {
                target.default = planned.default.clone();
            }
            target.extra.extend(planned.extra.clone());
        }
        def.check_constraints.extend(one.check_constraints);
        def.unique_constraints.extend(one.unique_constraints);
    }
    Ok(())
}

/// Which of `by`'s keys (`partition_by`) are expressions, in declared
/// order: `partattrs` 0, the expression's tree being in `partexprs`. A
/// table partitioned before RP-1449 recorded none, and its expression keys
/// are the parenthesised entries: no key column could then start with `(`.
pub fn key_expressions(by: Option<&Document>) -> Vec<bool> {
    let Some(by) = by else {
        return Vec::new();
    };
    let columns = by
        .get_array("columns")
        .map(Vec::as_slice)
        .unwrap_or_default();
    match by.get_array("expression") {
        Ok(flags) => columns
            .iter()
            .enumerate()
            .map(|(i, _)| flags.get(i).and_then(Bson::as_bool).unwrap_or(false))
            .collect(),
        Err(_) => columns
            .iter()
            .map(|c| c.as_str().is_some_and(|c| c.starts_with('(')))
            .collect(),
    }
}

/// The partition key of `by` (`partition_by`) in declared order: each a
/// column's name or an expression's parenthesised SQL, and whether it is
/// an expression ([`key_expressions`]).
pub fn key_entries(by: &Document) -> Vec<(String, bool)> {
    let flags = key_expressions(Some(by));
    by.get_array("columns")
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .zip(flags)
        .map(|(c, e)| (c.as_str().unwrap_or_default().to_string(), e))
        .collect()
}

/// The partition key of the partitioned table `def`, as [`key_entries`];
/// empty for a table that is not partitioned.
pub fn table_key_entries(def: &TableDef) -> Vec<(String, bool)> {
    def.extra
        .get_document("partition_by")
        .map(key_entries)
        .unwrap_or_default()
}

/// `has_partition_attrs`: is `column` of the partitioned table `def` part
/// of its partition key, as a key column or inside a key expression? Such a
/// column can be neither dropped nor retyped.
pub fn key_uses_column(def: &TableDef, column: &str) -> bool {
    table_key_entries(def).iter().any(|(n, expression)| {
        if !expression {
            return n == column;
        }
        parse_select_target(&format!("SELECT {n}"))
            .is_some_and(|node| columns_referenced(&node, def).iter().any(|c| c == column))
    })
}

/// Each partition key's type, in declared order: a column's own, an
/// expression's as it types over the table. Recorded as `key_types`.
pub(crate) fn key_types(def: &mut TableDef) -> Result<()> {
    let Ok(by) = def.extra.get_document("partition_by").cloned() else {
        return Ok(());
    };
    let names = key_entries(&by);
    let written = |field: &str, i: usize| -> Option<Bson> {
        by.get_array(field)
            .ok()
            .and_then(|a| a.get(i).cloned())
            .filter(|b| *b != Bson::Null)
    };
    let method = if by.get_str("strategy") == Ok("hash") {
        "hash"
    } else {
        "btree"
    };
    let (mut types, mut collations, mut opclasses) = (Vec::new(), Vec::new(), Vec::new());
    for (i, (n, expression)) in names.iter().enumerate() {
        let expression = *expression;
        let ty = if expression {
            match plan_check_expression(n, def)? {
                ColumnExpr::Row { result_type, .. } if !result_type.is_empty() => result_type,
                _ => "text".to_string(),
            }
        } else {
            // A missing column is the executor's 42703, worded for a key.
            def.column(n)
                .map_or_else(String::new, |c| c.pg_type.clone())
        };
        let (collation, opclass) = if ty.is_empty() {
            (String::new(), 0)
        } else {
            let text = |b: Bson| b.as_str().map(str::to_string);
            let key_collate = written("key_collate", i).and_then(text);
            let expr_collate = written("expr_collate", i).and_then(text);
            let parts: Option<Vec<String>> = written("key_opclass", i).and_then(|b| {
                b.as_array().map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
            });
            (
                key_collation(i, n, expression, &ty, key_collate, expr_collate, def)?,
                key_opclass(method, &ty, parts.as_deref())?,
            )
        };
        types.push(Bson::String(ty));
        collations.push(Bson::String(collation));
        opclasses.push(Bson::Int64(opclass));
    }
    let mut by = by;
    by.insert("key_types", types);
    // `pg_partitioned_table.partcollation` and `partclass`: what each key
    // compares under, its collation by name ("" for a type that takes
    // none), its operator class by oid.
    by.insert("collations", collations);
    by.insert("opclasses", opclasses);
    for written in ["key_collate", "expr_collate", "key_opclass"] {
        by.remove(written);
    }
    def.extra.insert("partition_by", by);
    Ok(())
}

/// The collation partition key `i` (`n`, an expression's text when
/// `expression`, of type `ty`) compares under, as
/// `ComputePartitionAttrs` settles it: the expression's own (the COLLATE at
/// its top, else the one it derives) must exist for a collatable type, then
/// the element's COLLATE overrides it -- 42804 for a type that takes none,
/// 42704 for one that does not exist. "" for a type that takes none.
fn key_collation(
    i: usize,
    n: &str,
    expression: bool,
    ty: &str,
    key_collate: Option<String>,
    expr_collate: Option<String>,
    def: &TableDef,
) -> Result<String> {
    let collatable = collation::collatable(ty);
    let mut chosen = match expr_collate {
        Some(c) => Some(c),
        None => natural_collation(n, expression, def),
    };
    // `CheckAttributeType`, before the element's COLLATE is looked at.
    if expression
        && collatable
        && chosen
            .as_deref()
            .is_none_or(|c| c == collation::INDETERMINATE)
    {
        return Err(Error::Sqlstate(
            "42P16",
            format!(
                "no collation was derived for partition key column {} with collatable type {}",
                i + 1,
                display_type(ty)
            ),
        ));
    }
    if let Some(c) = key_collate {
        chosen = Some(c);
    }
    let Some(chosen) = chosen.filter(|c| c != collation::INDETERMINATE) else {
        return Ok(String::new());
    };
    if !collatable {
        return Err(Error::DatatypeMismatch(format!(
            "collations are not supported by type {}",
            display_type(ty)
        )));
    }
    collation::resolve(&chosen)?;
    Ok(chosen
        .strip_prefix("pg_catalog.")
        .unwrap_or(&chosen)
        .to_string())
}

/// The operator class of `method` a partition key of type `ty` compares
/// by, as `ComputePartitionAttrs` resolves it: the one written (42704 when
/// the method has none of that name, 42804 when it does not take the type),
/// else the type's default (42704 when it has none). Its oid, 0 for a
/// default this server does not list.
fn key_opclass(method: &str, ty: &str, written: Option<&[String]>) -> Result<i64> {
    match written {
        Some(parts) => misc_alter::explicit_opclass(method, parts, ty)
            .map(|c| c.oid)
            .ok_or_else(|| no_such_opclass(parts, method, ty)),
        None => {
            if let Err(Error::Sqlstate("42704", m)) = index_operator_class(method, ty, None) {
                // Worded as an index's, hinted as a partition key's.
                return Err(Error::UndefinedObject(m));
            }
            Ok(default_opclass(method, ty).map_or(0, |c| c.oid))
        }
    }
}

/// `GetDefaultOpClass`: the default class of `method` that takes `ty`, the
/// one for exactly that type first (a `varchar` key takes `text_ops`).
fn default_opclass(method: &str, ty: &str) -> Option<misc_alter::OpClass> {
    let method_oid = misc_alter::method_oid(method)?;
    let base = match domains::user_domain(ty) {
        Some(d) => d.base.to_ascii_lowercase(),
        None => ty.trim().to_ascii_lowercase(),
    };
    let exact = pgtypes::oid_of_name(&base);
    let taking: Vec<misc_alter::OpClass> = misc_alter::all_opclasses()
        .into_iter()
        .filter(|c| c.method == method_oid && c.default)
        .filter(|c| {
            misc_alter::explicit_opclass(method, &[c.schema.clone(), c.name.clone()], ty)
                .is_some_and(|found| found.oid == c.oid)
        })
        .collect();
    taking
        .iter()
        .find(|c| Some(c.intype) == exact)
        .or_else(|| taking.first())
        .cloned()
}

/// The collation partition key `n` (an expression's text when
/// `expression`) has of itself (`exprCollation`, or the column's): a
/// column's declared one, else its type's; an expression's as parse
/// analysis assigns it. `None` for a type that takes none;
/// [`collation::INDETERMINATE`] for implicit collations that conflict.
pub fn natural_collation(n: &str, expression: bool, def: &TableDef) -> Option<String> {
    if !expression {
        let col = def.column(n)?;
        return match col.extra.get_str("collation") {
            Ok(c) => Some(c.to_string()),
            Err(_) => type_collation(&col.pg_type),
        };
    }
    let parsed = pg_query::parse(&format!("SELECT {n}")).ok()?;
    let node = parsed.protobuf.stmts.first()?.stmt.as_deref()?;
    let Some(N::SelectStmt(s)) = node.node.as_ref() else {
        return None;
    };
    let Some(N::ResTarget(rt)) = s.target_list.first()?.node.as_ref() else {
        return None;
    };
    derive_collation(rt.val.as_deref()?, def).map(|(c, _)| c)
}

/// A type's own collation (`typcollation`): a domain's COLLATE, "C" for
/// `name`, "default" for the other collatable types, `None` for the rest.
fn type_collation(ty: &str) -> Option<String> {
    if !collation::collatable(ty) {
        return None;
    }
    if let Some(c) = domains::declared_collation(ty) {
        return Some(c);
    }
    let base = domains::base_type_and_typmod(ty).map_or_else(|| ty.to_string(), |(b, _, _)| b);
    Some(if base.trim_end_matches("[]") == "name" {
        "C".into()
    } else {
        "default".into()
    })
}

/// The collation `assign_collations` gives `n` over `def`'s columns, and
/// whether it is explicit: a COLLATE is; a column's is implicit; an
/// expression of a collatable type takes its inputs' (an explicit one
/// first, a non-default implicit one over "default", two different
/// non-default implicit ones conflicting), or its type's when no input has
/// one. `None` for a type that takes no collation.
fn derive_collation(n: &pg_query::protobuf::Node, def: &TableDef) -> Option<(String, bool)> {
    match n.node.as_ref()? {
        N::CollateClause(cc) => return Some((collation::clause_name(cc), true)),
        N::ColumnRef(c) => {
            let col = def.column(&column_ref_name(c)?)?;
            return match col.extra.get_str("collation") {
                Ok(c) => Some((c.to_string(), false)),
                Err(_) => type_collation(&col.pg_type).map(|c| (c, false)),
            };
        }
        _ => {}
    }
    let ty = match plan_check_expression(&deparse_expr(n).ok()?, def) {
        Ok(ColumnExpr::Row { result_type, .. }) if !result_type.is_empty() => Some(result_type),
        _ => None,
    };
    if ty.as_deref().is_some_and(|t| !collation::collatable(t)) {
        return None;
    }
    // A cast to a domain that names a collation carries it.
    if let N::TypeCast(tc) = n.node.as_ref()? {
        if let Some(c) = tc
            .type_name
            .as_ref()
            .and_then(|t| domains::declared_collation(&type_name_of(t)))
        {
            return Some((c, false));
        }
    }
    let mut found: Option<(String, bool)> = None;
    let mut conflict = false;
    for child in collation_inputs(n) {
        let Some((c, explicit)) = derive_collation(child, def) else {
            continue;
        };
        match (&found, explicit) {
            (Some((_, true)), _) => {}
            (_, true) => {
                found = Some((c, true));
                conflict = false;
            }
            _ if c == collation::INDETERMINATE => conflict = true,
            (None, false) => found = Some((c, false)),
            (Some((f, false)), false) if *f == c || c == "default" => {}
            (Some((f, false)), false) if f == "default" => found = Some((c, false)),
            (Some(_), false) => conflict = true,
        }
    }
    match found {
        Some((c, true)) => Some((c, true)),
        _ if conflict => Some((collation::INDETERMINATE.to_string(), false)),
        Some(f) => Some(f),
        None => ty.as_deref().and_then(type_collation).map(|c| (c, false)),
    }
}

/// The inputs an expression takes its collation from.
fn collation_inputs(n: &pg_query::protobuf::Node) -> Vec<&pg_query::protobuf::Node> {
    let mut out: Vec<&pg_query::protobuf::Node> = Vec::new();
    match n.node.as_ref() {
        Some(N::FuncCall(f)) => out.extend(f.args.iter()),
        Some(N::AExpr(e)) => out.extend(e.lexpr.as_deref().into_iter().chain(e.rexpr.as_deref())),
        Some(N::TypeCast(tc)) => out.extend(tc.arg.as_deref()),
        Some(N::CoalesceExpr(c)) => out.extend(c.args.iter()),
        Some(N::MinMaxExpr(m)) => out.extend(m.args.iter()),
        Some(N::AIndirection(a)) => out.extend(a.arg.as_deref()),
        Some(N::CaseExpr(c)) => {
            for w in &c.args {
                if let Some(N::CaseWhen(w)) = w.node.as_ref() {
                    out.extend(w.result.as_deref());
                }
            }
            out.extend(c.defresult.as_deref());
        }
        _ => {}
    }
    out
}

/// What `pg_get_partkeydef` prints after partition key `i` (`n`): its
/// COLLATE when it is not the key's own, and its operator class when it is
/// not the type's default (`get_opclass_name`: qualified when not visible).
pub fn key_decoration(def: &TableDef, i: usize, n: &str) -> String {
    let Ok(by) = def.extra.get_document("partition_by") else {
        return String::new();
    };
    let expression = key_entries(by).get(i).is_some_and(|(_, e)| *e);
    let mut out = String::new();
    let collation = by
        .get_array("collations")
        .ok()
        .and_then(|a| a.get(i))
        .and_then(Bson::as_str)
        .unwrap_or_default();
    if !collation.is_empty() && natural_collation(n, expression, def).as_deref() != Some(collation)
    {
        out.push_str(&format!(" COLLATE {}", scalar::quote_identifier(collation)));
    }
    let opclass = by
        .get_array("opclasses")
        .ok()
        .and_then(|a| a.get(i))
        .and_then(Bson::as_i64)
        .unwrap_or(0);
    if let Some(c) = misc_alter::all_opclasses()
        .into_iter()
        .find(|c| c.oid == opclass && !c.default)
    {
        if misc_alter::opclass_visible(&c) {
            out.push_str(&format!(" {}", scalar::quote_identifier(&c.name)));
        } else {
            out.push_str(&format!(
                " {}.{}",
                scalar::quote_identifier(&c.schema),
                scalar::quote_identifier(&c.name)
            ));
        }
    }
    out
}

/// Does a key of the partitioned table `def` compare under `collation`?
/// The table depends on it then (`StorePartitionKey`).
pub fn key_uses_collation(def: &TableDef, collation: &str) -> bool {
    def.extra
        .get_document("partition_by")
        .and_then(|by| by.get_array("collations"))
        .is_ok_and(|a| a.iter().any(|c| c.as_str() == Some(collation)))
}

/// Rename collation `from` to `to` in `def`'s partition key.
pub fn rename_key_collation(def: &mut TableDef, from: &str, to: &str) {
    if let Ok(keys) = def
        .extra
        .get_document_mut("partition_by")
        .and_then(|by| by.get_array_mut("collations"))
    {
        for c in keys.iter_mut().filter(|c| c.as_str() == Some(from)) {
            *c = Bson::String(to.to_string());
        }
    }
}

/// `pg_partitioned_table.partclass` and `partcollation`, key by key.
pub fn key_class_and_collation(def: &TableDef) -> (Vec<i64>, Vec<i64>) {
    let Ok(by) = def.extra.get_document("partition_by") else {
        return (Vec::new(), Vec::new());
    };
    let classes = by
        .get_array("opclasses")
        .map(|a| a.iter().map(|v| v.as_i64().unwrap_or(0)).collect())
        .unwrap_or_default();
    let names = regobj::collation_names();
    let collations = by
        .get_array("collations")
        .map(|a| {
            a.iter()
                .map(|v| {
                    let c = v.as_str().unwrap_or_default();
                    names
                        .iter()
                        .find(|(n, _)| n == c)
                        .map_or(0, |(_, oid)| *oid)
                })
                .collect()
        })
        .unwrap_or_default();
    (classes, collations)
}

/// A bound datum's canonical text as ruleutils prints it in
/// `pg_get_expr(relpartbound)` and a range bound's error detail
/// (`get_const_expr` with `showtype` -1): an `integer` bare unless
/// negative, a float-looking `numeric` bare, a `boolean` as `true` /
/// `false`, everything else a quoted literal; MINVALUE / MAXVALUE as
/// themselves. `typmod` pads a `char(n)`.
pub fn render_datum(text: &str, pg_type: &str, typmod: i32) -> String {
    if text == "MINVALUE" || text == "MAXVALUE" {
        return text.to_string();
    }
    const_shown(text, pg_type, typmod).0
}

/// One key column or (parenthesised) expression, as bounds need it.
pub struct KeyColumn<'a> {
    pub name: &'a str,
    /// Whether `name` is an expression's parenthesised SQL rather than a
    /// column's name (RP-1449).
    pub expression: bool,
    pub ty: &'a str,
    /// The collation its values compare under (`partcollation`, see
    /// [`key_comparison`]); `None` where a plain comparison already does.
    pub collation: Option<String>,
    /// A column key's type modifier ([`key_typmod`]): a `char(n)` key's
    /// values are stored trimmed, and a hash under a nondeterministic
    /// collation keys them padded.
    pub typmod: i32,
}

/// The type modifier of key `name` of `def`: its column's, -1 for an
/// expression.
pub fn key_typmod(def: &TableDef, name: &str, expression: bool) -> i32 {
    if expression {
        return -1;
    }
    def.column(name).map_or(-1, |c| c.typmod)
}

/// The partition key, as bound conditions need it.
pub struct Key<'a> {
    pub columns: Vec<KeyColumn<'a>>,
}

impl KeyColumn<'_> {
    /// The key in a bound condition: a column by its quoted name, an
    /// expression (stored parenthesised) as written, under its collation.
    /// PostgreSQL's partition constraint compares under `partcollation`
    /// too, whatever the column's own is (`make_partition_op_expr`).
    fn operand(&self) -> String {
        match self.collation.as_deref() {
            // citext's own operators already compare so.
            None | Some(collation::CITEXT) => kq(self.name, self.expression),
            Some(c) => format!(
                "{} COLLATE {}",
                kq(self.name, self.expression),
                scalar::quote_identifier(c)
            ),
        }
    }

    /// A bound datum as bounds compare it: equal and ordered as
    /// `partsupfunc` has it under the key's collation.
    pub fn comparable(&self, datum: Bson) -> Result<Bson> {
        if let Some(c) = self.collation.as_deref() {
            // A libc collation on Windows is compared, not keyed (RP-2116):
            // the datum is its text tagged with the collation, which
            // [`compare_bound_datums`] compares by `_wcscoll_l`.
            if collation::orders_by_comparator(c) {
                if let Bson::String(text) = &datum {
                    return collation::compared_value(c, text);
                }
            }
            return collation::keyed(c, &datum);
        }
        let Bson::String(text) = &datum else {
            return Ok(datum);
        };
        // An enum's value is stored as its label and compares by the
        // label's position; a network address's as its text and compares
        // by `network_cmp`.
        if let Some(labels) = enum_order::enum_labels(self.ty) {
            return Ok(labels
                .iter()
                .position(|l| l == text)
                .map_or(datum.clone(), |i| Bson::Int64(i as i64)));
        }
        if matches!(self.ty, "inet" | "cidr") {
            return Ok(net::sort_key(text).map_or(datum.clone(), Bson::String));
        }
        Ok(datum)
    }
}

/// Two bound datums of one key, each as [`KeyColumn::comparable`] made it,
/// compared as `partsupfunc` compares them under the key's collation:
/// `None` where they do not compare, an error where the collation's
/// comparator raised one.
pub fn compare_bound_datums(a: &Bson, b: &Bson) -> Result<Option<std::cmp::Ordering>> {
    match collation::compare_tagged(a, b) {
        Some(ord) => ord.map(Some),
        None => Ok(compare_values(a, b)),
    }
}

/// What key `i` (`name`, an expression's text when `expression`, of type
/// `ty`) of the partitioned table `def` compares under, for
/// [`KeyColumn::collation`].
pub fn key_comparison(
    def: &TableDef,
    i: usize,
    name: &str,
    expression: bool,
    ty: &str,
) -> Option<String> {
    if collation::is_citext_type(ty) {
        return Some(collation::CITEXT.to_string());
    }
    let by = def.extra.get_document("partition_by").ok()?;
    let chosen = match by.get_array("collations") {
        Ok(a) => a.get(i)?.as_str()?.to_string(),
        // A table of before RP-1091 recorded none: the key's own.
        Err(_) => natural_collation(name, expression, def)?,
    };
    if chosen.is_empty() || chosen == collation::INDETERMINATE {
        return None;
    }
    // One that no longer resolves is kept: the comparison raises its 42704,
    // where byte order would route rows wrongly and say nothing.
    if collation::resolve(&chosen).map_or(true, |r| r.is_locale()) {
        // The pattern classes compare bytes whatever the collation
        // (`bttext_pattern_cmp`).
        let opclass = by
            .get_array("opclasses")
            .ok()
            .and_then(|a| a.get(i))
            .and_then(Bson::as_i64)
            .unwrap_or(0);
        let pattern = misc_alter::all_opclasses()
            .iter()
            .any(|c| c.oid == opclass && c.name.ends_with("_pattern_ops"));
        return Some(if pattern { "C".into() } else { chosen });
    }
    // Byte order: said only over a key that may carry another collation.
    let plain = !expression
        && def
            .column(name)
            .is_some_and(|c| collation::column_collation(c).is_none())
        && domains::declared_collation(ty).is_none();
    (!plain).then(|| "C".to_string())
}

fn cast(value: &str, ty: &str) -> String {
    // Stored datums are canonical text, so each goes back as a literal of
    // the key column's type.
    format!("'{}'::{ty}", value.replace('\'', "''"))
}

/// The condition a row of this partition satisfies, over the parent's
/// columns (bare names). `siblings` are the other partitions' bounds, which
/// a DEFAULT partition is the complement of. `values` are canonical texts;
/// `None` stands for a NULL list member.
pub fn bound_condition(key: &Key<'_>, bound: &Document, siblings: &[Document]) -> String {
    let strings = |field: &str| -> Vec<Option<String>> {
        bound
            .get_array(field)
            .map(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    match bound.get_str("kind").unwrap_or_default() {
        "list" => {
            let col = &key.columns[0];
            let values = strings("values");
            let listed: Vec<String> = values.iter().flatten().map(|v| cast(v, col.ty)).collect();
            let mut parts = Vec::new();
            if !listed.is_empty() {
                parts.push(format!("{} IN ({})", col.operand(), listed.join(", ")));
            }
            if values.iter().any(Option::is_none) {
                parts.push(format!("{} IS NULL", kq(col.name, col.expression)));
            }
            if parts.is_empty() {
                "false".into()
            } else {
                format!("({})", parts.join(" OR "))
            }
        }
        "range" => {
            let from = strings("from");
            let to = strings("to");
            let mut parts: Vec<String> = key
                .columns
                .iter()
                .map(|c| format!("{} IS NOT NULL", kq(c.name, c.expression)))
                .collect();
            if let Some(lo) = lexicographic(key, &from, ">") {
                parts.push(lo);
            }
            if let Some(hi) = lexicographic(key, &to, "<") {
                parts.push(hi);
            }
            format!("({})", parts.join(" AND "))
        }
        // The row's hash, as PostgreSQL routes it (see `hashpart`).
        "hash" => {
            // A collatable key hashes under its collation (`partcollation`).
            let keys: Vec<String> = key
                .columns
                .iter()
                .map(|c| {
                    // A `char(n)` key carries its width, `bpchar(n)`.
                    let ty = match c.ty {
                        "bpchar" | "character" if c.typmod > 4 => {
                            format!("bpchar({})", c.typmod - 4)
                        }
                        ty => ty.to_string(),
                    };
                    let ty = match c.collation.as_deref() {
                        Some(collation) => format!("{ty} COLLATE {collation}"),
                        None => ty,
                    };
                    format!(
                        "{}, {}",
                        scalar::quote_literal(&ty),
                        kq(c.name, c.expression)
                    )
                })
                .collect();
            format!(
                "secantus_hash_partition({}, {}, {})",
                bound.get_i32("modulus").unwrap_or(0),
                bound.get_i32("remainder").unwrap_or(0),
                keys.join(", ")
            )
        }
        "default" => {
            let others: Vec<String> = siblings
                .iter()
                .filter(|s| s.get_str("kind") != Ok("default"))
                .map(|s| bound_condition(key, s, &[]))
                .collect();
            if others.is_empty() {
                "true".into()
            } else {
                format!("(NOT coalesce(({}), false))", others.join(" OR "))
            }
        }
        _ => "false".into(),
    }
}

/// `(k1, k2, ...) OP (b1, b2, ...)` as PostgreSQL compares a range bound,
/// with `>` meaning "at or above the lower bound" and `<` "below the upper",
/// and MINVALUE / MAXVALUE ending the comparison at their column. `None`
/// when the bound constrains nothing.
fn lexicographic(key: &Key<'_>, bound: &[Option<String>], op: &str) -> Option<String> {
    let mut alternatives: Vec<String> = Vec::new();
    let mut prefix: Vec<String> = Vec::new();
    for (i, col) in key.columns.iter().enumerate() {
        let v = bound.get(i).cloned().flatten().unwrap_or_default();
        match (v.as_str(), op) {
            // Everything is above MINVALUE and below MAXVALUE: the rows equal
            // on the prefix all qualify.
            ("MINVALUE", ">") | ("MAXVALUE", "<") => {
                alternatives.push(conj(&prefix));
                return Some(disj(&alternatives));
            }
            // Nothing is above MAXVALUE or below MINVALUE.
            ("MAXVALUE", ">") | ("MINVALUE", "<") => {
                return if alternatives.is_empty() {
                    Some("false".into())
                } else {
                    Some(disj(&alternatives))
                };
            }
            _ => {}
        }
        let lit = cast(&v, col.ty);
        let operand = col.operand();
        let last = i + 1 == key.columns.len();
        let strict = format!("{operand} {op} {lit}");
        let mut here = prefix.clone();
        if last && op == ">" {
            here.push(format!("{operand} >= {lit}"));
        } else {
            here.push(strict);
        }
        alternatives.push(conj(&here));
        prefix.push(format!("{operand} = {lit}"));
    }
    Some(disj(&alternatives))
}

/// A key in a bound condition: a column by its quoted name, an expression
/// key (stored parenthesised) as written.
fn kq(c: &str, expression: bool) -> String {
    if expression {
        c.to_string()
    } else {
        scalar::quote_identifier(c)
    }
}

fn conj(parts: &[String]) -> String {
    if parts.is_empty() {
        "true".into()
    } else {
        format!("({})", parts.join(" AND "))
    }
}

fn disj(parts: &[String]) -> String {
    format!("({})", parts.join(" OR "))
}

/// One partition key as `pg_get_partition_constraintdef` prints the
/// constraint over it (`get_partition_qual_relid`): what
/// `RelationGetPartitionKey` holds of it, settled by the executor.
pub struct QualKey {
    /// The key as ruleutils prints it: a column's quoted name, an
    /// expression as `pg_get_expr` prints it.
    pub shown: String,
    /// `parttypid` / `parttypmod`: the type and modifier its bound datums
    /// are Consts of.
    pub ty: String,
    pub typmod: i32,
    /// `partcollation`: the collation the bounds' Consts carry
    /// (`transformPartitionBoundValue`); `None` for a type that takes none.
    pub collation: Option<String>,
    /// `parttypcoll`: the key's own collation, which a DEFAULT list
    /// partition's Consts carry (they are built from the bound info).
    pub type_collation: Option<String>,
    /// The type a comparison relabels the key to (`make_partition_op_expr`:
    /// when the operator class takes another type, or the key compares under
    /// a collation not its own), as `format_type_with_typemod` names it.
    pub relabel: Option<String>,
    /// The operator class's btree operators, by strategy: <, <=, =, >=, >.
    pub ops: [&'static str; 5],
    /// An array-typed key: a list bound's values are ORed equalities, never
    /// `= ANY (ARRAY[...])`.
    pub is_array: bool,
}

/// The partitioned table `parent`'s key, in declared order, as its
/// partitions' constraints compare it (`RelationGetPartitionKey`).
pub fn qual_keys(parent: &TableDef) -> Vec<QualKey> {
    let Ok(by) = parent.extra.get_document("partition_by") else {
        return Vec::new();
    };
    let strs = |k: &str| -> Vec<String> {
        by.get_array(k)
            .map(|a| {
                a.iter()
                    .map(|v| v.as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    let names = key_entries(by);
    let (types, collations) = (strs("key_types"), strs("collations"));
    let opclasses: Vec<i64> = by
        .get_array("opclasses")
        .map(|a| a.iter().map(|v| v.as_i64().unwrap_or(0)).collect())
        .unwrap_or_default();
    let all_classes = misc_alter::all_opclasses();
    names
        .iter()
        .enumerate()
        .map(|(i, (n, expression))| {
            let expression = *expression;
            // `parttypid` / `parttypmod`: a domain or enum column is of its
            // domain or enum, which carries no modifier.
            let (ty, typmod) = match parent.column(n).filter(|_| !expression) {
                Some(c) => match ["domain_type", "enum_type"]
                    .iter()
                    .find_map(|k| c.extra.get_str(k).ok())
                {
                    Some(t) => (t.to_string(), -1),
                    None => (c.pg_type.clone(), c.typmod),
                },
                None => (types.get(i).cloned().unwrap_or_default(), -1),
            };
            let shown = if expression {
                ruleutils::expr_def(n, parent).unwrap_or_else(|| n.clone())
            } else {
                scalar::quote_identifier(n)
            };
            let collation = collations.get(i).filter(|c| !c.is_empty()).cloned();
            let type_collation =
                natural_collation(n, expression, parent).filter(|c| c != collation::INDETERMINATE);
            let class = opclasses
                .get(i)
                .and_then(|oid| all_classes.iter().find(|c| c.oid == *oid));
            let intype = class.and_then(|c| pgtypes::type_name_of_oid(c.intype));
            // `get_partition_operator`'s `need_relabel`, or a collation not
            // the key's own.
            let other_type = intype
                .as_deref()
                .is_some_and(|t| t != ty && !is_polymorphic_intype(t));
            let relabel = (other_type || collation != type_collation).then(|| {
                let to = match intype.as_deref() {
                    Some(t) if !is_polymorphic_intype(t) => t.to_string(),
                    _ => ty.clone(),
                };
                scalar::format_type_text(&to, Some(-1))
            });
            QualKey {
                shown,
                is_array: ty.ends_with("[]"),
                ty,
                typmod,
                collation,
                type_collation,
                relabel,
                ops: btree_operators(class.map_or("", |c| c.name.as_str())),
            }
        })
        .collect()
}

/// The btree operators of the operator class `name`, by strategy number.
pub fn btree_operators(opclass: &str) -> [&'static str; 5] {
    if opclass.ends_with("_pattern_ops") {
        ["~<~", "~<=~", "=", "~>=~", "~>~"]
    } else if opclass == "record_image_ops" {
        ["*<", "*<=", "*=", "*>=", "*>"]
    } else {
        ["<", "<=", "=", ">=", ">"]
    }
}

const LT: usize = 0;
const LE: usize = 1;
const EQ: usize = 2;
const GE: usize = 3;
const GT: usize = 4;

/// The SQL of a polymorphic pseudo-type an operator class may take
/// (`IsPolymorphicType`, and `record`), which a key is never relabelled to.
pub fn is_polymorphic_intype(name: &str) -> bool {
    matches!(
        name,
        "anyelement"
            | "anyarray"
            | "anynonarray"
            | "anyenum"
            | "anyrange"
            | "anymultirange"
            | "anycompatible"
            | "anycompatiblearray"
            | "anycompatiblenonarray"
            | "anycompatiblerange"
            | "anycompatiblemultirange"
            | "record"
    )
}

/// ruleutils' `get_const_expr` before its label: the datum (its canonical
/// output text, a `char(n)`'s padded to its width) as printed, and whether
/// `showtype` 0 labels it with its type.
fn const_shown(text: &str, ty: &str, typmod: i32) -> (String, bool) {
    let base = ty.trim();
    let text = match base {
        "bpchar" | "character" if typmod > 4 => {
            let n = usize::try_from(typmod - 4).unwrap_or(0);
            let len = text.chars().count();
            format!("{text}{}", " ".repeat(n.saturating_sub(len)))
        }
        _ => text.to_string(),
    };
    match base {
        "int4" | "integer" | "int" => {
            if text.starts_with('-') {
                (format!("'{text}'"), true)
            } else {
                (text, false)
            }
        }
        "numeric" | "decimal" => {
            let float_like =
                text.starts_with(|c: char| c.is_ascii_digit()) && text.contains(['e', 'E', '.']);
            if float_like {
                // Labelled anyway when it carries a modifier.
                (text, typmod >= 0)
            } else {
                (format!("'{text}'"), true)
            }
        }
        "bool" | "boolean" => {
            let t = matches!(text.as_str(), "t" | "true");
            ((if t { "true" } else { "false" }).to_string(), false)
        }
        _ => (format!("'{}'", text.replace('\'', "''")), true),
    }
}

/// ruleutils' `get_const_expr` with `showtype` 0, for a bound datum (its
/// canonical text) of type `ty` / `typmod` carrying `collation`.
fn qual_const(text: &str, ty: &str, typmod: i32, collation: Option<&str>) -> String {
    let base = ty.trim();
    let (mut out, label) = const_shown(text, base, typmod);
    if label {
        out.push_str("::");
        out.push_str(&scalar::format_type_text(base, Some(typmod)));
    }
    // `get_const_collation`: a collation other than the type's own.
    if let Some(c) = collation.filter(|c| !c.is_empty()) {
        if type_collation(base).as_deref() != Some(c) {
            out.push_str(&format!(" COLLATE {}", scalar::quote_identifier(c)));
        }
    }
    out
}

/// `(key IS [NOT] NULL)`.
fn null_test(key: &QualKey, not: bool) -> String {
    let what = if not { "IS NOT NULL" } else { "IS NULL" };
    format!("({} {what})", key.shown)
}

/// The key as a comparison's left operand: relabelled where
/// `make_partition_op_expr` relabels it, `(t)::text`.
fn op_operand(key: &QualKey) -> String {
    match &key.relabel {
        Some(ty) => format!("({})::{ty}", key.shown),
        None => key.shown.clone(),
    }
}

/// `make_partition_op_expr` for a range key: `(key OP datum)`.
fn range_op(key: &QualKey, strategy: usize, datum: &str) -> String {
    let c = qual_const(datum, &key.ty, key.typmod, key.collation.as_deref());
    format!("({} {} {c})", op_operand(key), key.ops[strategy])
}

/// `makeBoolExpr` over `args`, printed as ruleutils prints it.
fn bool_expr(op: &str, args: &[String]) -> String {
    format!("({})", args.join(&format!(" {op} ")))
}

/// One argument alone, else `op` over all of them (`list_length > 1 ?
/// makeBoolExpr : linitial`).
fn one_or(op: &str, args: Vec<String>) -> String {
    if args.len() == 1 {
        args.into_iter().next().unwrap_or_default()
    } else {
        bool_expr(op, &args)
    }
}

/// `make_ands_explicit`.
fn ands_explicit(args: Vec<String>) -> String {
    if args.is_empty() {
        "true".to_string()
    } else {
        one_or("AND", args)
    }
}

fn bound_texts(bound: &Document, field: &str) -> Vec<Option<String>> {
    bound
        .get_array(field)
        .map(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// A range datum's value, `None` for MINVALUE / MAXVALUE.
fn range_value(d: Option<&Option<String>>) -> Option<&str> {
    match d?.as_deref() {
        Some("MINVALUE" | "MAXVALUE") | None => None,
        Some(v) => Some(v),
    }
}

fn is_kind(d: Option<&Option<String>>, kind: &str) -> bool {
    d.is_some_and(|d| d.as_deref() == Some(kind))
}

/// `partition_rbound_cmp` of two lower bounds, for the order of a
/// partition descriptor's range partitions.
fn lower_bound_order(
    a: &[Option<String>],
    b: &[Option<String>],
    cmp: &dyn Fn(usize, &str, &str) -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let rank = |d: &Option<String>| match d.as_deref() {
        Some("MINVALUE") => 0,
        Some("MAXVALUE") => 2,
        _ => 1,
    };
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let order = match (rank(x), rank(y)) {
            (1, 1) => cmp(
                i,
                x.as_deref().unwrap_or_default(),
                y.as_deref().unwrap_or_default(),
            ),
            (p, q) => p.cmp(&q),
        };
        if order != Ordering::Equal || rank(x) != 1 {
            return order;
        }
    }
    Ordering::Equal
}

/// `get_qual_from_partbound`: the implicit-AND list of one partition's own
/// constraint over its parent's key (`strategy` `list`, `range` or `hash`), each item as ruleutils prints it.
/// `siblings` are the parent's other partitions' bounds, which a DEFAULT
/// partition is the complement of; `parent_oid` is what a hash
/// partition's `satisfies_hash_partition` names; `cmp` orders two datums
/// of key `i` as its operator class and collation do.
pub fn partition_qual(
    strategy: &str,
    keys: &[QualKey],
    bound: &Document,
    siblings: &[Document],
    parent_oid: i64,
    cmp: &dyn Fn(usize, &str, &str) -> std::cmp::Ordering,
) -> Vec<String> {
    let default = bound.get_str("kind") == Ok("default");
    match strategy {
        "hash" => {
            let mut args = vec![
                format!("'{parent_oid}'::oid"),
                bound.get_i32("modulus").unwrap_or(0).to_string(),
                bound.get_i32("remainder").unwrap_or(0).to_string(),
            ];
            args.extend(keys.iter().map(|k| k.shown.clone()));
            vec![format!("satisfies_hash_partition({})", args.join(", "))]
        }
        "range" if default => {
            let mut others: Vec<&Document> = siblings
                .iter()
                .filter(|s| s.get_str("kind") != Ok("default"))
                .collect();
            others.sort_by(|a, b| {
                lower_bound_order(&bound_texts(a, "from"), &bound_texts(b, "from"), cmp)
            });
            let or_args: Vec<String> = others
                .iter()
                .map(|s| {
                    let part = range_qual(
                        keys,
                        &bound_texts(s, "from"),
                        &bound_texts(s, "to"),
                        true,
                        cmp,
                    );
                    one_or("AND", part)
                })
                .collect();
            if or_args.is_empty() {
                return Vec::new();
            }
            let mut all: Vec<String> = keys.iter().map(|k| null_test(k, true)).collect();
            all.push(one_or("OR", or_args));
            vec![format!("(NOT {})", bool_expr("AND", &all))]
        }
        "range" => range_qual(
            keys,
            &bound_texts(bound, "from"),
            &bound_texts(bound, "to"),
            false,
            cmp,
        ),
        _ => list_qual(keys, bound, siblings, default, cmp),
    }
}

/// `get_qual_for_list`.
fn list_qual(
    keys: &[QualKey],
    bound: &Document,
    siblings: &[Document],
    default: bool,
    cmp: &dyn Fn(usize, &str, &str) -> std::cmp::Ordering,
) -> Vec<String> {
    let Some(key) = keys.first() else {
        return Vec::new();
    };
    let mut has_null = false;
    let elems: Vec<String> = if default {
        // The bound info's datums: every other partition's, in order, once.
        let mut datums: Vec<String> = Vec::new();
        for s in siblings
            .iter()
            .filter(|s| s.get_str("kind") != Ok("default"))
        {
            for v in bound_texts(s, "values") {
                match v {
                    Some(v) => datums.push(v),
                    None => has_null = true,
                }
            }
        }
        datums.sort_by(|a, b| cmp(0, a, b));
        datums.dedup_by(|a, b| cmp(0, a, b) == std::cmp::Ordering::Equal);
        if datums.is_empty() && !has_null {
            return Vec::new();
        }
        datums
            .iter()
            .map(|d| qual_const(d, &key.ty, key.typmod, key.type_collation.as_deref()))
            .collect()
    } else {
        bound_texts(bound, "values")
            .into_iter()
            .filter_map(|v| {
                if v.is_none() {
                    has_null = true;
                }
                v
            })
            .map(|d| qual_const(&d, &key.ty, key.typmod, key.collation.as_deref()))
            .collect()
    };
    let operand = op_operand(key);
    let eq = key.ops[EQ];
    let opexpr = match elems.len() {
        0 => None,
        n if n > 1 && !key.is_array => Some(format!(
            "({operand} {eq} ANY (ARRAY[{}]))",
            elems.join(", ")
        )),
        _ => Some(one_or(
            "OR",
            elems
                .iter()
                .map(|e| format!("({operand} {eq} {e})"))
                .collect(),
        )),
    };
    let result = if has_null {
        let is_null = null_test(key, false);
        vec![match opexpr {
            Some(op) => bool_expr("OR", &[is_null, op]),
            None => is_null,
        }]
    } else {
        let mut r = vec![null_test(key, true)];
        r.extend(opexpr);
        r
    };
    if default {
        vec![format!("(NOT {})", ands_explicit(result))]
    } else {
        result
    }
}

/// `get_qual_for_range` over one partition's datums (MINVALUE / MAXVALUE
/// as those words); `for_default` when it is one arm of a DEFAULT
/// partition's complement, which leaves out the key's NOT NULL tests.
fn range_qual(
    keys: &[QualKey],
    lower: &[Option<String>],
    upper: &[Option<String>],
    for_default: bool,
    cmp: &dyn Fn(usize, &str, &str) -> std::cmp::Ordering,
) -> Vec<String> {
    let nulltests = || -> Vec<String> { keys.iter().map(|k| null_test(k, true)).collect() };
    let mut result = if for_default { Vec::new() } else { nulltests() };
    let n = keys.len().min(lower.len()).min(upper.len());
    // The leading columns whose two bounds are equal: `key = value`.
    let mut i = 0;
    while i < n {
        let (Some(lo), Some(hi)) = (range_value(lower.get(i)), range_value(upper.get(i))) else {
            break;
        };
        if cmp(i, lo, hi) != std::cmp::Ordering::Equal || i + 1 == n {
            break;
        }
        result.push(range_op(&keys[i], EQ, lo));
        i += 1;
    }
    let arms = n - i;
    let (mut lower_arms, mut upper_arms) = (Vec::new(), Vec::new());
    let (mut need_lower, mut need_upper) = (true, true);
    let mut current = 0;
    while current < arms {
        let (mut lower_args, mut upper_args) = (Vec::new(), Vec::new());
        let mut j = i;
        while j < n {
            let lo = range_value(lower.get(j));
            let hi = range_value(upper.get(j));
            if need_lower {
                if let Some(lo) = lo {
                    let strategy = if j - i < current {
                        EQ
                    } else if j + 1 == keys.len() || is_kind(lower.get(j + 1), "MINVALUE") {
                        GE
                    } else {
                        GT
                    };
                    lower_args.push(range_op(&keys[j], strategy, lo));
                }
            }
            if need_upper {
                if let Some(hi) = hi {
                    let strategy = if j - i < current {
                        EQ
                    } else if is_kind(upper.get(j + 1), "MAXVALUE") {
                        LE
                    } else {
                        LT
                    };
                    upper_args.push(range_op(&keys[j], strategy, hi));
                }
            }
            j += 1;
            if j - i > current {
                // No more arms once the next column, or this one, is
                // unbounded.
                let value_next =
                    |d: &[Option<String>]| d.get(j).is_some() && range_value(d.get(j)).is_some();
                if lo.is_none() || !value_next(lower) {
                    need_lower = false;
                }
                if hi.is_none() || !value_next(upper) {
                    need_upper = false;
                }
                break;
            }
        }
        if !lower_args.is_empty() {
            lower_arms.push(one_or("AND", lower_args));
        }
        if !upper_args.is_empty() {
            upper_arms.push(one_or("AND", upper_args));
        }
        if !need_lower && !need_upper {
            break;
        }
        current += 1;
    }
    if !lower_arms.is_empty() {
        result.push(one_or("OR", lower_arms));
    }
    if !upper_arms.is_empty() {
        result.push(one_or("OR", upper_arms));
    }
    if result.is_empty() {
        result = if for_default {
            nulltests()
        } else {
            vec!["true".to_string()]
        };
    }
    result
}

/// The partitioned table `parent`'s key as bounds compare it: in declared
/// order, each with its type and the collation it compares under (as the
/// executor's `key_of` builds it).
fn comparison_key(parent: &TableDef) -> Key<'_> {
    let by = parent.extra.get_document("partition_by").ok();
    let strs = |k: &str| -> Vec<&str> {
        by.and_then(|b| b.get_array(k).ok())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default()
    };
    let (names, types) = (strs("columns"), strs("key_types"));
    let expressions = key_expressions(by);
    Key {
        columns: names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                let expression = expressions.get(i).copied().unwrap_or(false);
                let ty = types.get(i).copied().or_else(|| {
                    parent
                        .column(n)
                        .filter(|_| !expression)
                        .map(|c| c.pg_type.as_str())
                })?;
                Some(KeyColumn {
                    name: n,
                    expression,
                    ty,
                    collation: key_comparison(parent, i, n, expression, ty),
                    typmod: key_typmod(parent, n, expression),
                })
            })
            .collect(),
    }
}

/// A bound datum (its canonical text) as key `col`'s comparisons see it:
/// the value of its type, under the key's collation.
fn comparable_datum(col: &KeyColumn<'_>, text: &str) -> Option<Bson> {
    let node = parse_select_target(&format!(
        "SELECT {}::{}",
        scalar::quote_literal(text),
        col.ty
    ))?;
    col.comparable(const_value(&node, &[]).ok()?).ok()
}

fn parse_select_target(sql: &str) -> Option<pg_query::protobuf::Node> {
    let parsed = pg_query::parse(sql).ok()?;
    let node = parsed.protobuf.stmts.first()?.stmt.as_deref()?;
    let Some(N::SelectStmt(s)) = node.node.as_ref() else {
        return None;
    };
    let Some(N::ResTarget(rt)) = s.target_list.first()?.node.as_ref() else {
        return None;
    };
    rt.val.as_deref().cloned()
}

/// `pg_get_partition_constraintdef` of every partition among `defs`, by
/// oid (`oid` names each relation's). Each is `generate_partition_qual`:
/// the parent's constraint items, then its own bound's
/// (`get_qual_from_partbound`), ANDed; a DEFAULT partition alone under
/// its parent has none, and so prints NULL.
pub fn partition_constraint_defs(
    defs: &[TableDef],
    oid: &dyn Fn(&str) -> Option<i64>,
) -> Vec<(i64, String)> {
    use std::collections::HashMap;
    let by_name: HashMap<&str, &TableDef> = defs.iter().map(|d| (d.name.as_str(), d)).collect();
    let parent_of = |d: &TableDef| -> Option<&TableDef> {
        by_name.get(d.extra.get_str("partition_of").ok()?).copied()
    };
    let mut children: HashMap<&str, Vec<&TableDef>> = HashMap::new();
    for d in defs {
        if let Ok(p) = d.extra.get_str("partition_of") {
            children.entry(p).or_default().push(d);
        }
    }
    // Each partition's own items, once.
    let mut own: HashMap<String, Vec<String>> = HashMap::new();
    let mut own_items = |part: &TableDef, parent: &TableDef| -> Vec<String> {
        if let Some(items) = own.get(&part.name) {
            return items.clone();
        }
        let strategy = parent
            .extra
            .get_document("partition_by")
            .and_then(|b| b.get_str("strategy"))
            .unwrap_or_default();
        let key = comparison_key(parent);
        let memo = std::cell::RefCell::new(HashMap::<(usize, String), Option<Bson>>::new());
        let value = |i: usize, t: &str| -> Option<Bson> {
            memo.borrow_mut()
                .entry((i, t.to_string()))
                .or_insert_with(|| comparable_datum(key.columns.get(i)?, t))
                .clone()
        };
        let cmp = |i: usize, a: &str, b: &str| -> std::cmp::Ordering {
            match (value(i, a), value(i, b)) {
                // A comparator that raised leaves the texts' own order, as
                // a datum that did not evaluate does: this prints a
                // constraint, and the statement that set the bound is
                // where the comparison's error was raised.
                (Some(x), Some(y)) => match compare_bound_datums(&x, &y) {
                    Ok(ord) => ord.unwrap_or(std::cmp::Ordering::Equal),
                    Err(_) => a.cmp(b),
                },
                _ => a.cmp(b),
            }
        };
        let siblings: Vec<Document> = children
            .get(parent.name.as_str())
            .map(|c| {
                c.iter()
                    .filter(|s| s.name != part.name)
                    .filter_map(|s| s.extra.get_document("partition_bound").ok().cloned())
                    .collect()
            })
            .unwrap_or_default();
        let bound = part
            .extra
            .get_document("partition_bound")
            .cloned()
            .unwrap_or_default();
        let items = partition_qual(
            strategy,
            &qual_keys(parent),
            &bound,
            &siblings,
            oid(&parent.name).unwrap_or(0),
            &cmp,
        );
        own.insert(part.name.clone(), items.clone());
        items
    };
    let mut out = Vec::new();
    for part in defs {
        let Some(part_oid) = parent_of(part).and_then(|_| oid(&part.name)) else {
            continue;
        };
        // The chain from the root down to `part`.
        let mut chain: Vec<(&TableDef, &TableDef)> = Vec::new();
        let mut cur = part;
        while let Some(parent) = parent_of(cur) {
            if chain.len() > 64 {
                break;
            }
            chain.push((cur, parent));
            cur = parent;
        }
        let items: Vec<String> = chain
            .iter()
            .rev()
            .flat_map(|(p, parent)| own_items(p, parent))
            .collect();
        if let Some(text) = partition_constraint_def(items) {
            out.push((part_oid, text));
        }
    }
    out
}

/// `get_partition_qual_relid`: a partition's whole constraint, its
/// ancestors' items first (`generate_partition_qual`), as one expression;
/// `None` when there is none.
pub fn partition_constraint_def(items: Vec<String>) -> Option<String> {
    (!items.is_empty()).then(|| one_or("AND", items))
}

thread_local! {
    /// `(relation, SQL of its tableoid)`: a constant for a table, a CASE over
    /// the partition bounds for a partitioned one. Published by the executor
    /// beside the views.
    static TABLEOIDS: crate::deferred::Slot<Vec<(String, String)>> =
        crate::deferred::Slot::default();
}

/// Install the `tableoid` expressions for the statements that follow.
pub fn set_tableoids(v: Vec<(String, String)>) {
    TABLEOIDS.with(|t| t.set(v));
}

/// The `tableoid` expressions `build` lists, at the first statement that
/// names the column (see [`crate::deferred`]).
pub fn defer_tableoids(build: impl FnOnce() -> Vec<(String, String)> + 'static) {
    TABLEOIDS.with(|t| t.defer(build));
}

fn tableoid_sql(name: &str) -> Option<String> {
    let partitioned = crate::deferred::read(&TABLEOIDS, |t| {
        t.iter().find(|(n, _)| n == name).map(|(_, s)| s.clone())
    });
    // Any other relation is its own oid -- except an inheritance parent,
    // whose rows come from several tables: its union carries the column.
    partitioned.or_else(|| {
        (!is_view(name) && crate::inherit::descendants(name).is_empty())
            .then(|| format!("{}::regclass::oid", crate::scalar::quote_literal(name)))
    })
}

/// A CHECK's `tableoid` over the table `name` (RP-859): the published
/// expression -- the table's oid, or the leaf partition's for a row of a
/// partitioned one -- or, while the table is still being created and has
/// none, `0::oid`, which only the CHECK's validation at CREATE reads.
pub(crate) fn check_tableoid_node(name: &str) -> Result<pg_query::protobuf::Node> {
    let published = crate::deferred::read(&TABLEOIDS, |t| {
        t.iter().find(|(n, _)| n == name).map(|(_, s)| s.clone())
    });
    domains::parse_default_sql(published.as_deref().unwrap_or("0::oid"))
}

/// Does the statement name the `tableoid` system column anywhere?
pub(crate) fn mentions_tableoid(s: &pg_query::protobuf::SelectStmt) -> bool {
    s.target_list
        .iter()
        .chain(s.where_clause.iter().map(|b| &**b))
        .chain(s.group_clause.iter())
        .chain(s.sort_clause.iter())
        .chain(s.from_clause.iter())
        .any(|n| {
            n.node.as_ref().is_some_and(|x| {
                x.nodes().iter().any(|(r, _, _, _)| {
                    matches!(r, pg_query::NodeRef::ColumnRef(c)
                        if matches!(c.fields.last().and_then(|f| f.node.as_ref()),
                            Some(N::String(s)) if s.sval == "tableoid"))
                })
            })
        })
}

/// Replace references to the `tableoid` system column with the expression
/// that computes it, for the relations named directly in this SELECT's
/// FROM. `None` when there is nothing to replace.
pub(crate) fn rewrite_tableoid(
    s: &pg_query::protobuf::SelectStmt,
) -> Result<Option<pg_query::protobuf::SelectStmt>> {
    // (qualifier, relation) for each relation in the FROM list, inside
    // JOINs too.
    fn collect(n: &pg_query::protobuf::Node, out: &mut Vec<(String, String)>) {
        match n.node.as_ref() {
            Some(N::RangeVar(r)) => {
                let alias = r
                    .alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| r.relname.clone());
                out.push((alias, r.relname.clone()));
            }
            Some(N::JoinExpr(j)) => {
                if let Some(l) = j.larg.as_deref() {
                    collect(l, out);
                }
                if let Some(r) = j.rarg.as_deref() {
                    collect(r, out);
                }
            }
            _ => {}
        }
    }
    if !mentions_tableoid(s) {
        return Ok(None);
    }
    let mut ranges: Vec<(String, String)> = Vec::new();
    for f in &s.from_clause {
        collect(f, &mut ranges);
    }
    if ranges.iter().all(|(_, r)| tableoid_sql(r).is_none()) {
        return Ok(None);
    }
    let names_tableoid = |c: &pg_query::protobuf::ColumnRef| -> Option<Option<String>> {
        let parts: Vec<String> = c
            .fields
            .iter()
            .filter_map(|f| match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.clone()),
                _ => None,
            })
            .collect();
        match parts.as_slice() {
            [c] if c == "tableoid" => Some(None),
            [q, c] if c == "tableoid" => Some(Some(q.clone())),
            _ => None,
        }
    };
    let mut changed = false;
    let mut replace = |n: &mut pg_query::protobuf::Node| -> Result<()> {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return Ok(());
        };
        let Some(qualifier) = names_tableoid(c) else {
            return Ok(());
        };
        let range = match qualifier {
            Some(q) => ranges.iter().find(|(a, _)| *a == q),
            None if ranges.len() == 1 => ranges.first(),
            None => None,
        };
        let Some((alias, rel)) = range else {
            return Ok(());
        };
        let Some(sql) = tableoid_sql(rel) else {
            return Ok(());
        };
        let mut expr = domains::parse_default_sql(&sql)?;
        // Its column references are the relation's.
        walk_expr(&mut expr, &mut |m| {
            if let Some(N::ColumnRef(cr)) = m.node.as_mut() {
                if cr.fields.len() == 1 {
                    cr.fields.insert(
                        0,
                        pg_query::protobuf::Node {
                            node: Some(N::String(pg_query::protobuf::String {
                                sval: alias.clone(),
                            })),
                        },
                    );
                }
            }
            Ok(())
        })?;
        *n = expr;
        changed = true;
        Ok(())
    };
    let mut out = s.clone();
    for t in &mut out.target_list {
        if let Some(N::ResTarget(rt)) = t.node.as_mut() {
            if let Some(v) = rt.val.as_deref_mut() {
                // `tableoid` and `tableoid::regclass` are both output as
                // "tableoid".
                let inner = match v.node.as_ref() {
                    Some(N::TypeCast(tc)) => tc.arg.as_deref(),
                    _ => Some(&*v),
                };
                if rt.name.is_empty() {
                    if let Some(N::ColumnRef(c)) = inner.and_then(|i| i.node.as_ref()) {
                        if names_tableoid(c).is_some() {
                            rt.name = "tableoid".into();
                        }
                    }
                }
                walk_expr(v, &mut replace)?;
            }
        }
    }
    if let Some(w) = out.where_clause.as_deref_mut() {
        walk_expr(w, &mut replace)?;
    }
    for sb in &mut out.sort_clause {
        if let Some(N::SortBy(b)) = sb.node.as_mut() {
            if let Some(n) = b.node.as_deref_mut() {
                walk_expr(n, &mut replace)?;
            }
        }
    }
    for g in &mut out.group_clause {
        walk_expr(g, &mut replace)?;
    }
    // A JOIN's ON clause (psql's `d.classoid = l.tableoid`).
    fn join_quals(
        n: &mut pg_query::protobuf::Node,
        f: &mut dyn FnMut(&mut pg_query::protobuf::Node) -> Result<()>,
    ) -> Result<()> {
        if let Some(N::JoinExpr(j)) = n.node.as_mut() {
            if let Some(l) = j.larg.as_deref_mut() {
                join_quals(l, f)?;
            }
            if let Some(r) = j.rarg.as_deref_mut() {
                join_quals(r, f)?;
            }
            if let Some(q) = j.quals.as_deref_mut() {
                walk_expr(q, f)?;
            }
        }
        Ok(())
    }
    for fc in &mut out.from_clause {
        join_quals(fc, &mut replace)?;
    }
    Ok(changed.then_some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key column's name may look like an expression's text: the stored
    /// flag tells them apart, and a table partitioned before it was kept
    /// reads its parenthesised entries as expressions (RP-1449).
    #[test]
    fn key_entries_tell_a_column_from_an_expression() {
        let flagged = bson::doc! {
            "columns": ["(x", "(a + 1)", "a"],
            "expression": [false, true, false],
        };
        assert_eq!(
            key_entries(&flagged),
            vec![
                ("(x".to_string(), false),
                ("(a + 1)".to_string(), true),
                ("a".to_string(), false),
            ]
        );
        let legacy = bson::doc! { "columns": ["a", "(a + 1)"] };
        assert_eq!(
            key_entries(&legacy),
            vec![("a".to_string(), false), ("(a + 1)".to_string(), true)]
        );
    }

    /// The collation a partition key has of itself, which decides whether
    /// `pg_get_partkeydef` prints its COLLATE, each measured on PostgreSQL
    /// 15.19 (RP-1091): a column's declared one, `name`'s "C", a cast's
    /// type's, a call's input's, a non-default implicit one over "default",
    /// and two different non-default ones conflicting.
    #[test]
    fn a_partition_key_has_the_collation_parse_analysis_gives_it() {
        let mut t = Column::new("t", "text", true);
        t.extra.insert("collation", "C");
        let mut u = Column::new("u", "text", true);
        u.extra.insert("collation", "POSIX");
        let def = TableDef::new(
            "p",
            vec![
                Column::new("x", "int4", true),
                t,
                u,
                Column::new("v", "text", true),
                Column::new("n", "name", true),
            ],
        );
        for (key, want) in [
            ("x", None),
            ("t", Some("C")),
            ("v", Some("default")),
            ("n", Some("C")),
            ("(x::text)", Some("default")),
            ("(upper(t))", Some("C")),
            ("(t || 'a')", Some("C")),
            ("(t || v)", Some("C")),
            ("(t || u)", Some(collation::INDETERMINATE)),
            ("((t || u) COLLATE \"default\")", Some("default")),
            ("(length(t))", None),
        ] {
            let expression = key.starts_with('(');
            assert_eq!(
                natural_collation(key, expression, &def).as_deref(),
                want,
                "{key}"
            );
        }
    }
}

#[cfg(test)]
mod qual_tests {
    use super::*;

    fn key(shown: &str, ty: &str) -> QualKey {
        QualKey {
            shown: shown.into(),
            ty: ty.into(),
            typmod: -1,
            collation: None,
            type_collation: None,
            relabel: None,
            ops: btree_operators("int4_ops"),
            is_array: false,
        }
    }

    fn by_number(_: usize, a: &str, b: &str) -> std::cmp::Ordering {
        a.parse::<i64>()
            .unwrap_or(0)
            .cmp(&b.parse::<i64>().unwrap_or(0))
    }

    /// `get_qual_for_range` over a two-column key, each answer measured on
    /// PostgreSQL 15.20 (RP-1437): an equal leading column as `=`, a
    /// MINVALUE / MAXVALUE ending its arm, and the DEFAULT partition as the
    /// NOT of its siblings in their lower bounds' order.
    #[test]
    fn range_partitions_print_as_get_qual_for_range_builds_them() {
        let keys = [key("a", "int4"), key("b", "int4")];
        let range = |from: [&str; 2], to: [&str; 2]| bson::doc! {"kind": "range", "from": from.to_vec(), "to": to.to_vec()};
        let qual = |bound: &Document, siblings: &[Document]| {
            partition_constraint_def(partition_qual(
                "range", &keys, bound, siblings, 0, &by_number,
            ))
        };
        let a = range(["1", "1"], ["2", "2"]);
        let b = range(["3", "MINVALUE"], ["4", "MAXVALUE"]);
        let c = range(["1", "MINVALUE"], ["1", "5"]);
        assert_eq!(
            qual(&a, &[]).as_deref(),
            Some("((a IS NOT NULL) AND (b IS NOT NULL) AND ((a > 1) OR ((a = 1) AND (b >= 1))) AND ((a < 2) OR ((a = 2) AND (b < 2))))")
        );
        assert_eq!(
            qual(&b, &[]).as_deref(),
            Some("((a IS NOT NULL) AND (b IS NOT NULL) AND (a >= 3) AND (a <= 4))")
        );
        assert_eq!(
            qual(&c, &[]).as_deref(),
            Some("((a IS NOT NULL) AND (b IS NOT NULL) AND (a = 1) AND (b < 5))")
        );
        let default = bson::doc! {"kind": "default"};
        assert_eq!(
            qual(&default, &[b.clone(), a.clone()]).as_deref(),
            Some("(NOT ((a IS NOT NULL) AND (b IS NOT NULL) AND ((((a > 1) OR ((a = 1) AND (b >= 1))) AND ((a < 2) OR ((a = 2) AND (b < 2)))) OR ((a >= 3) AND (a <= 4)))))")
        );
        assert_eq!(qual(&default, &[]), None);
    }

    /// `get_qual_for_list`: values as `= ANY (ARRAY[...])` in the order
    /// written, NULL as an OR'd `IS NULL`, and the DEFAULT partition's
    /// values sorted and once each (PostgreSQL 15.20).
    #[test]
    fn list_partitions_print_as_get_qual_for_list_builds_them() {
        let keys = [key("i", "int4")];
        let list = |v: Vec<Bson>| bson::doc! {"kind": "list", "values": v};
        let qual = |bound: &Document, siblings: &[Document]| {
            partition_constraint_def(partition_qual(
                "list", &keys, bound, siblings, 0, &by_number,
            ))
        };
        let a = list(vec!["3".into(), "-2".into(), "1".into()]);
        let b = list(vec![Bson::Null, "4".into(), "3".into()]);
        assert_eq!(
            qual(&a, &[]).as_deref(),
            Some("((i IS NOT NULL) AND (i = ANY (ARRAY[3, '-2'::integer, 1])))")
        );
        assert_eq!(
            qual(&b, &[]).as_deref(),
            Some("((i IS NULL) OR (i = ANY (ARRAY[4, 3])))")
        );
        assert_eq!(
            qual(&bson::doc! {"kind": "default"}, &[a, b]).as_deref(),
            Some("(NOT ((i IS NULL) OR (i = ANY (ARRAY['-2'::integer, 1, 3, 4]))))")
        );
    }
}
