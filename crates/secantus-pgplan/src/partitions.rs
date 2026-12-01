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
                        }
                        _ => columns.push(Bson::String(format!("({})", deparse_expr(inner)?))),
                    }
                }
                None if !e.name.is_empty() => columns.push(Bson::String(e.name.clone())),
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

/// Each partition key's type, in declared order: a column's own, an
/// expression's as it types over the table. Recorded as `key_types`.
pub(crate) fn key_types(def: &mut TableDef) -> Result<()> {
    let Ok(by) = def.extra.get_document("partition_by").cloned() else {
        return Ok(());
    };
    let names: Vec<String> = by
        .get_array("columns")
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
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
    for (i, n) in names.iter().enumerate() {
        let ty = if n.starts_with('(') {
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
                key_collation(i, n, &ty, key_collate, expr_collate, def)?,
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

/// The collation partition key `i` (`n`, of type `ty`) compares under, as
/// `ComputePartitionAttrs` settles it: the expression's own (the COLLATE at
/// its top, else the one it derives) must exist for a collatable type, then
/// the element's COLLATE overrides it -- 42804 for a type that takes none,
/// 42704 for one that does not exist. "" for a type that takes none.
fn key_collation(
    i: usize,
    n: &str,
    ty: &str,
    key_collate: Option<String>,
    expr_collate: Option<String>,
    def: &TableDef,
) -> Result<String> {
    let collatable = collation::collatable(ty);
    let mut chosen = match expr_collate {
        Some(c) => Some(c),
        None => natural_collation(n, def),
    };
    // `CheckAttributeType`, before the element's COLLATE is looked at.
    if n.starts_with('(')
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

/// The collation partition key `n` has of itself (`exprCollation`, or the
/// column's): a column's declared one, else its type's; an expression's as
/// parse analysis assigns it. `None` for a type that takes none;
/// [`collation::INDETERMINATE`] for implicit collations that conflict.
pub fn natural_collation(n: &str, def: &TableDef) -> Option<String> {
    if !n.starts_with('(') {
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
    let mut out = String::new();
    let collation = by
        .get_array("collations")
        .ok()
        .and_then(|a| a.get(i))
        .and_then(Bson::as_str)
        .unwrap_or_default();
    if !collation.is_empty() && natural_collation(n, def).as_deref() != Some(collation) {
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

/// `quote` a bound datum's canonical text as ruleutils prints it in
/// `pg_get_expr(relpartbound)`: numbers bare, everything else as a literal.
pub fn render_datum(text: &str, pg_type: &str) -> String {
    if text == "MINVALUE" || text == "MAXVALUE" {
        return text.to_string();
    }
    let numeric = matches!(
        pg_type,
        "int2"
            | "int4"
            | "int8"
            | "smallint"
            | "integer"
            | "int"
            | "bigint"
            | "numeric"
            | "decimal"
            | "float4"
            | "float8"
            | "real"
            | "double precision"
            | "oid"
    );
    if numeric && !text.starts_with('-') {
        text.to_string()
    } else if numeric {
        format!("'{text}'")
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// One key column or (parenthesised) expression, as bounds need it.
pub struct KeyColumn<'a> {
    pub name: &'a str,
    pub ty: &'a str,
    /// The collation its values compare under (`partcollation`, see
    /// [`key_comparison`]); `None` where a plain comparison already does.
    pub collation: Option<String>,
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
            None | Some(collation::CITEXT) => kq(self.name),
            Some(c) => format!("{} COLLATE {}", kq(self.name), scalar::quote_identifier(c)),
        }
    }

    /// A bound datum as bounds compare it: equal and ordered as
    /// `partsupfunc` has it under the key's collation.
    pub fn comparable(&self, datum: Bson) -> Result<Bson> {
        if let Some(c) = self.collation.as_deref() {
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

/// What key `i` (`name`, of type `ty`) of the partitioned table `def`
/// compares under, for [`KeyColumn::collation`].
pub fn key_comparison(def: &TableDef, i: usize, name: &str, ty: &str) -> Option<String> {
    if collation::is_citext_type(ty) {
        return Some(collation::CITEXT.to_string());
    }
    let by = def.extra.get_document("partition_by").ok()?;
    let chosen = match by.get_array("collations") {
        Ok(a) => a.get(i)?.as_str()?.to_string(),
        // A table of before RP-1091 recorded none: the key's own.
        Err(_) => natural_collation(name, def)?,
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
    let plain = !name.starts_with('(')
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
                parts.push(format!("{} IS NULL", kq(col.name)));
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
                .map(|c| format!("{} IS NOT NULL", kq(c.name)))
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
            let keys: Vec<String> = key
                .columns
                .iter()
                .map(|c| format!("'{}', {}", c.ty, kq(c.name)))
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
fn kq(c: &str) -> String {
    if c.starts_with('(') {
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
            assert_eq!(natural_collation(key, &def).as_deref(), want, "{key}");
        }
    }
}
