//! Enum ORDER: an enum value sorts and compares by its label's position in
//! the type's declaration, not by the label's text.
//!
//! This server stores an enum value as its label, so every order-sensitive
//! operation on one used to be text order: `ORDER BY mood`, `mood > 'ok'`,
//! `min(mood)`, a window's `ORDER BY mood` all answered for the labels'
//! spelling rather than the type. A SELECT is rewritten, before it is
//! planned, so each of those reads the label's POSITION instead:
//!
//! * a sort key `e` becomes `array_position(ARRAY[labels], e::text)`;
//! * a comparison `e op x` compares those positions (a literal label on the
//!   other side becomes its position; one that is not a label is 22P02);
//! * `min(e)` / `max(e)` / `greatest(...)` / `least(...)` pick by position and
//!   map back to the label.
//!
//! Equality, `IN` and `DISTINCT` are unaffected: two labels are equal exactly
//! when their positions are.
//!
//! The NETWORK types (`inet`, `cidr`) are stored as their canonical text and
//! had the same defect -- `10.0.0.1` sorted before `9.0.0.1`, and `a <
//! '9.255.0.0'::inet` compared strings. They take the same rewrite with an
//! order KEY (`__net_sortkey`, whose string order is PostgreSQL's
//! `network_cmp`) in place of the position; equality and `IN` go through it
//! too, so an unnormalised literal (`'10.0.0.1'` for `10.0.0.1/32`) matches.
//! A `timetz` takes the same key, whose order is then `timetz_cmp`'s.

use super::*;

/// The FROM items' tables by the name a column reference would qualify
/// them with (their alias, else their name).
fn scope(
    items: &[pg_query::protobuf::Node],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<(String, TableDef)>,
) {
    for item in items {
        match item.node.as_ref() {
            Some(N::RangeVar(rv)) => {
                if let Some(def) = lookup(&relation_name(rv)) {
                    let name = rv
                        .alias
                        .as_ref()
                        .map(|a| a.aliasname.clone())
                        .unwrap_or_else(|| rv.relname.clone());
                    out.push((name, def));
                }
            }
            // A derived table (a VALUES list, a subquery): its columns, with
            // the collation a `COLLATE` inside it gives each one, which
            // PostgreSQL carries out as the column's implicit collation.
            Some(N::RangeSubselect(rs)) => {
                let (Some(alias), Some(Some(N::SelectStmt(q)))) = (
                    rs.alias.as_ref(),
                    rs.subquery.as_deref().map(|n| n.node.as_ref()),
                ) else {
                    continue;
                };
                out.push((
                    alias.aliasname.clone(),
                    derived_def(&alias.aliasname, q, &alias.colnames, lookup),
                ));
            }
            Some(N::JoinExpr(j)) => {
                let sides: Vec<pg_query::protobuf::Node> = [j.larg.as_deref(), j.rarg.as_deref()]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect();
                scope(&sides, lookup, out);
            }
            _ => {}
        }
    }
}

/// The WITH items `with` puts in scope, each a derived relation, in
/// order: a later item sees the earlier ones, and a RECURSIVE item's own
/// name inside it is the item itself, whose columns are not known here.
fn with_scope(
    with: Option<&pg_query::protobuf::WithClause>,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Vec<(String, TableDef)> {
    let mut out: Vec<(String, TableDef)> = Vec::new();
    let Some(w) = with else {
        return out;
    };
    for c in &w.ctes {
        let Some(N::CommonTableExpr(cte)) = c.node.as_ref() else {
            continue;
        };
        let Some(N::SelectStmt(q)) = cte.ctequery.as_deref().and_then(|n| n.node.as_ref()) else {
            continue;
        };
        let def = {
            let earlier = |n: &str| {
                if w.recursive && n == cte.ctename {
                    return None;
                }
                out.iter()
                    .rev()
                    .find(|(c, _)| c == n)
                    .map(|(_, d)| d.clone())
                    .or_else(|| lookup(n))
            };
            derived_def(&cte.ctename, q, &cte.aliascolnames, &earlier)
        };
        out.push((cte.ctename.clone(), def));
    }
    out
}

/// The column a reference names among `scope`'s FROM items: a qualified
/// one in the item of that name, a bare one in the only item that has it.
fn scope_column<'a>(
    scope: &'a [(String, TableDef)],
    c: &pg_query::protobuf::ColumnRef,
) -> Option<&'a Column> {
    let parts: Vec<&str> = c
        .fields
        .iter()
        .filter_map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect();
    if parts.len() != c.fields.len() {
        return None;
    }
    match parts.as_slice() {
        [q, col] | [_, q, col] => scope
            .iter()
            .find(|(n, _)| n == q)
            .and_then(|(_, def)| def.column(col)),
        [col] => {
            let hits: Vec<&Column> = scope
                .iter()
                .filter_map(|(_, def)| def.column(col))
                .collect();
            match hits.as_slice() {
                [one] => Some(*one),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The `COLLATE` clause a cast keeps: `coerce_type` pushes a coercion
/// beneath a `CollateExpr` and keeps the clause over the result when the
/// target type is collatable (dropping it otherwise), so `(x COLLATE
/// "C")::d` carries the EXPLICIT collation `"C"`, whatever `d` declares.
fn cast_collate_clause(
    tc: &pg_query::protobuf::TypeCast,
) -> Option<&pg_query::protobuf::CollateClause> {
    if !crate::collation::collatable(&type_name_of(tc.type_name.as_ref()?)) {
        return None;
    }
    match tc.arg.as_deref()?.node.as_ref()? {
        N::CollateClause(cc) => Some(cc),
        N::TypeCast(inner) => cast_collate_clause(inner),
        _ => None,
    }
}

/// The collation a cast to a domain gives its value: the domain's
/// `typcollation` when a COLLATE clause named one other than `default`, as
/// an IMPLICIT collation that replaces whatever the argument carried
/// (`assign_collations_walker`'s `CoerceToDomain` case). `None` for a cast
/// to anything else, or to a domain whose collation is its base type's.
fn domain_cast_collation(tc: &pg_query::protobuf::TypeCast) -> Option<String> {
    let t = tc.type_name.as_ref()?;
    if !t.array_bounds.is_empty() {
        return None;
    }
    let name = type_name_of(t);
    if name.trim_end().ends_with("[]") {
        return None;
    }
    if cast_collate_clause(tc).is_some() {
        return None;
    }
    crate::domains::declared_collation(&name).filter(|c| c != "default")
}

/// One output column of a derived relation's leg (or VALUES row): its
/// expression, its name, and the FROM item's column it passes through
/// when it is a bare reference to one.
struct LegColumn {
    expr: Option<pg_query::protobuf::Node>,
    name: String,
    column: Option<Column>,
}

/// Every leg's (or VALUES row's) output columns, by position, with the
/// leg's own WITH and the enclosing ones in scope.
fn legs(
    q: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<Vec<LegColumn>>,
) {
    let ctes = with_scope(q.with_clause.as_ref(), lookup);
    let inner = |n: &str| {
        ctes.iter()
            .find(|(c, _)| c == n)
            .map(|(_, d)| d.clone())
            .or_else(|| lookup(n))
    };
    if q.op != pg_query::protobuf::SetOperation::SetopNone as i32 {
        for side in [q.larg.as_deref(), q.rarg.as_deref()].into_iter().flatten() {
            legs(side, &inner, out);
        }
        return;
    }
    if !q.values_lists.is_empty() {
        for vl in &q.values_lists {
            if let Some(N::List(l)) = vl.node.as_ref() {
                out.push(
                    l.items
                        .iter()
                        .enumerate()
                        .map(|(i, e)| LegColumn {
                            expr: Some(e.clone()),
                            name: format!("column{}", i + 1),
                            column: None,
                        })
                        .collect(),
                );
            }
        }
        return;
    }
    let mut from = Vec::new();
    scope(&q.from_clause, &inner, &mut from);
    // A join that merges columns (USING, NATURAL) or renames them behind an
    // alias: a `*` over it is not the sides' columns in order.
    fn merges(n: &pg_query::protobuf::Node) -> bool {
        match n.node.as_ref() {
            Some(N::JoinExpr(j)) => {
                j.is_natural
                    || !j.using_clause.is_empty()
                    || j.alias.is_some()
                    || j.larg.as_deref().is_some_and(merges)
                    || j.rarg.as_deref().is_some_and(merges)
            }
            _ => false,
        }
    }
    let starable = q.from_clause.iter().all(|f| {
        !merges(f)
            && matches!(
                f.node.as_ref(),
                Some(N::RangeVar(_) | N::RangeSubselect(_) | N::JoinExpr(_))
            )
    }) && from.len() == q.from_clause.iter().map(count_items).sum::<usize>();
    fn count_items(n: &pg_query::protobuf::Node) -> usize {
        match n.node.as_ref() {
            Some(N::JoinExpr(j)) => {
                j.larg.as_deref().map_or(0, count_items) + j.rarg.as_deref().map_or(0, count_items)
            }
            _ => 1,
        }
    }
    let passed = |c: &Column, name: &str| {
        let mut col = Column::new(name, &c.pg_type, false);
        for key in ["enum_type", "collation"] {
            if let Ok(v) = c.extra.get_str(key) {
                col.extra.insert(key, v.to_string());
            }
        }
        col
    };
    let mut leg = Vec::new();
    for t in &q.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            continue;
        };
        let Some(val) = rt.val.as_deref() else {
            continue;
        };
        if let Some(N::ColumnRef(c)) = val.node.as_ref() {
            if matches!(
                c.fields.last().and_then(|f| f.node.as_ref()),
                Some(N::AStar(_))
            ) {
                // `*` / `q.*`: the FROM items' columns, each passed through.
                let items: Vec<&(String, TableDef)> = match &c.fields[..c.fields.len() - 1] {
                    [] => from.iter().collect(),
                    [q] => match q.node.as_ref() {
                        Some(N::String(s)) => from.iter().filter(|(n, _)| *n == s.sval).collect(),
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                if !starable || items.is_empty() {
                    // Columns this does not know: no leg of it is typed, as
                    // before.
                    out.push(
                        q.target_list
                            .iter()
                            .filter_map(|t| match t.node.as_ref() {
                                Some(N::ResTarget(rt)) => Some(LegColumn {
                                    expr: rt.val.as_deref().cloned(),
                                    name: if rt.name.is_empty() {
                                        rt.val
                                            .as_deref()
                                            .map(expression_column_name)
                                            .unwrap_or_default()
                                    } else {
                                        rt.name.clone()
                                    },
                                    column: None,
                                }),
                                _ => None,
                            })
                            .collect(),
                    );
                    return;
                }
                for (_, def) in items {
                    for col in &def.columns {
                        leg.push(LegColumn {
                            expr: None,
                            name: col.name.clone(),
                            column: Some(passed(col, &col.name)),
                        });
                    }
                }
                continue;
            }
        }
        let name = if rt.name.is_empty() {
            expression_column_name(val)
        } else {
            rt.name.clone()
        };
        let column = match val.node.as_ref() {
            Some(N::ColumnRef(c)) => scope_column(&from, c).map(|col| passed(col, &name)),
            _ if values_of(val).is_empty() => None,
            _ => {
                let over = Rewriter::over(&from);
                over.enum_of(val)
                    .map(|(ty, _)| ty)
                    .or_else(|| over.net_of(val))
                    .or_else(|| over.range_of(val))
                    .map(|ty| Column::new(&name, &ty, false))
            }
        };
        leg.push(LegColumn {
            expr: Some(val.clone()),
            name,
            column,
        });
    }
    out.push(leg);
}

/// A derived relation's columns: named by `colnames` (an alias list), else
/// by its first leg's targets (`columnN` for VALUES). A column a leg passes
/// through from its own FROM keeps that column's type and collation, as
/// PostgreSQL's Var does (`exprType`, `exprCollation`), so an enum read
/// through a subquery or a WITH still sorts by declaration (RP-768);
/// anything else is `text` here -- the rewriter reads only its collation
/// -- carrying the collation an explicit `COLLATE` in any row or leg gives
/// it.
fn derived_def(
    name: &str,
    q: &pg_query::protobuf::SelectStmt,
    colnames: &[pg_query::protobuf::Node],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> TableDef {
    let mut all = Vec::new();
    legs(q, lookup, &mut all);
    let mut names: Vec<String> = all
        .first()
        .map(|leg| leg.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();
    for (i, n) in colnames.iter().enumerate() {
        if let (Some(N::String(s)), Some(slot)) = (n.node.as_ref(), names.get_mut(i)) {
            *slot = s.sval.clone();
        }
    }
    fn expr_at(r: &[LegColumn], i: usize) -> Option<&pg_query::protobuf::Node> {
        r.get(i).and_then(|c| c.expr.as_ref())
    }
    let columns = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            // The first leg that passes a FROM item's column through types
            // it: `select_common_type` resolves the other legs' unknown
            // literals to that type.
            let mut c = all
                .iter()
                .find_map(|r| r.get(i)?.column.as_ref())
                .map(|col| {
                    let mut col = col.clone();
                    col.name = n.clone();
                    col
                })
                .unwrap_or_else(|| Column::new(n, "text", false));
            // An explicit `COLLATE` wins; otherwise the non-default implicit
            // collation the rows' casts to a collated domain, and the columns
            // the legs pass through, agree on (RP-796). Two different ones
            // leave the column with none, `INDETERMINATE`
            // (`select_common_collation` with `none_ok`, as
            // `transformValuesClause` and a set operation call it), and a
            // passed-through column of none takes no part (RP-803).
            c.extra.remove("collation");
            let collation = all
                .iter()
                .find_map(|r| match expr_at(r, i)?.node.as_ref() {
                    Some(N::CollateClause(cc)) => Some(crate::collation::clause_name(cc)),
                    Some(N::TypeCast(tc)) => {
                        cast_collate_clause(tc).map(crate::collation::clause_name)
                    }
                    _ => None,
                })
                .or_else(|| {
                    let implicit: Vec<String> = all
                        .iter()
                        .filter_map(|r| {
                            let leg = r.get(i)?;
                            if let Some(col) = &leg.column {
                                return col.extra.get_str("collation").ok().map(str::to_string);
                            }
                            match leg.expr.as_ref()?.node.as_ref() {
                                Some(N::TypeCast(tc)) => domain_cast_collation(tc),
                                _ => None,
                            }
                        })
                        .filter(|n| n != "default" && n != crate::collation::INDETERMINATE)
                        .collect();
                    let none = |r: &Vec<LegColumn>| {
                        r.get(i)
                            .and_then(|l| l.column.as_ref())
                            .and_then(|c| c.extra.get_str("collation").ok())
                            == Some(crate::collation::INDETERMINATE)
                    };
                    // Every leg passing a column of none through: still none.
                    if implicit.is_empty() && !all.is_empty() && all.iter().all(none) {
                        return Some(crate::collation::INDETERMINATE.to_string());
                    }
                    let first = implicit.first()?;
                    Some(if implicit.iter().all(|n| n == first) {
                        first.clone()
                    } else {
                        crate::collation::INDETERMINATE.to_string()
                    })
                });
            if let Some(coll) = collation {
                c.extra.insert("collation", coll);
            }
            // A range, multirange, `"char"` or citext column: a row casting
            // to one types it, so ORDER BY sorts it by `__range_sortkey` and
            // a citext compares as citext (RP-182).
            let ranged = all.iter().find_map(|r| match expr_at(r, i)?.node.as_ref() {
                Some(N::TypeCast(tc)) => {
                    let t = type_name_of(tc.type_name.as_ref()?);
                    let scalar = tc.type_name.as_ref()?.array_bounds.is_empty();
                    (crate::range::is_range_type(&t)
                        || crate::range::is_multirange_type(&t)
                        || t == crate::QUOTED_CHAR
                        || scalar && crate::collation::is_citext(&t)
                        // A network type: its comparisons go by
                        // `__net_sortkey`, not by the text (RP-610).
                        || scalar && matches!(t.as_str(), "inet" | "cidr" | "timetz")
                        // An enum: a row casting to one types the column,
                        // as `select_common_type` resolves the other rows'
                        // unknown literals to it, so it sorts and compares
                        // by declaration (RP-766).
                        || scalar && enum_labels(&t).is_some())
                    .then_some(t)
                }
                _ => None,
            });
            if let Some(t) = ranged {
                c.pg_type = t;
            }
            // An `oidvector` or `oidvector[]` column: a row casting to one,
            // or building an `ARRAY[...]` of them, types it, so it orders by
            // `btoidvectorcmp` (RP-611).
            if let Some(t) = all
                .iter()
                .find_map(|r| oidvector_type(expr_at(r, i)?, &|_| None))
            {
                c.pg_type = t.to_string();
            }
            c
        })
        .collect();
    TableDef::new(name, columns)
}

/// `oidvector` or `oidvector[]` when `node` statically is one: a cast to
/// one, a column `column` types as one, or an `ARRAY[...]` of them
/// (RP-603, RP-611).
fn oidvector_type(
    node: &pg_query::protobuf::Node,
    column: &dyn Fn(&pg_query::protobuf::ColumnRef) -> Option<String>,
) -> Option<&'static str> {
    let named = |t: &str| match t.trim() {
        "oidvector" => Some("oidvector"),
        "oidvector[]" => Some("oidvector[]"),
        _ => None,
    };
    match node.node.as_ref()? {
        N::ColumnRef(c) => column(c).as_deref().and_then(named),
        N::TypeCast(tc) => named(&type_name_of(tc.type_name.as_ref()?)),
        N::AArrayExpr(a) => a
            .elements
            .iter()
            .any(|x| match oidvector_type(x, column) {
                Some("oidvector") => true,
                Some(_) => matches!(x.node.as_ref(), Some(N::AArrayExpr(_))),
                None => false,
            })
            .then_some("oidvector[]"),
        _ => None,
    }
}

thread_local! {
    /// Set while EXPLAIN plans a statement for its estimate only: a
    /// column's ordering comparison with a constant under its declared
    /// locale collation is left as the comparison, which lowers to the
    /// filter the estimate reads (RP-1806).
    static COLLATED_RANGE_AS_FILTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `COLLATED_RANGE_AS_FILTER` for as long as the guard lives.
pub(crate) struct CollatedRangeAsFilter(bool);

impl CollatedRangeAsFilter {
    pub(crate) fn set() -> Self {
        Self(COLLATED_RANGE_AS_FILTER.with(|f| f.replace(true)))
    }
}

impl Drop for CollatedRangeAsFilter {
    fn drop(&mut self) {
        COLLATED_RANGE_AS_FILTER.with(|f| f.set(self.0));
    }
}

/// The labels of `ty` when it is an ENUM. The user-type table the planner
/// holds carries composites and other user types beside enums, and treating
/// one of those as an enum with no labels turned every ordering comparison
/// of it into NULL.
pub(crate) fn enum_labels(ty: &str) -> Option<Vec<String>> {
    if user_composite(ty).is_some() || crate::range::is_range_type(ty) {
        return None;
    }
    user_enum(ty).map(|(_, labels)| labels)
}

/// How the values of a type carried as text sort, where that is not as text.
pub enum TextOrder {
    /// By the labels' declared positions.
    Enum(Vec<String>),
    /// An `inet` or a `cidr`, as `network_cmp` has it.
    Network,
}

impl TextOrder {
    /// The order of the type named `ty`, or `None` when it has none of its own.
    pub fn of(ty: &str) -> Option<TextOrder> {
        if matches!(ty, "inet" | "cidr") {
            return Some(TextOrder::Network);
        }
        enum_labels(ty).map(TextOrder::Enum)
    }

    /// A value that compares as `text` does in the type.
    pub fn key(&self, text: &str) -> Option<Bson> {
        match self {
            TextOrder::Enum(labels) => labels
                .iter()
                .position(|l| l == text)
                .and_then(|p| i64::try_from(p).ok())
                .map(Bson::Int64),
            TextOrder::Network => crate::net::sort_key(text).map(Bson::String),
        }
    }
}

/// The enum a column's declared type names, if any.
/// A type nothing below rewrites a comparison or an ordering of: built in,
/// and no enum, network type, range, multirange or citext. A pseudo-type
/// (a polymorphic result) takes its arguments' types, which are checked
/// where they are written.
fn plain_type(t: &str) -> bool {
    let base = t.trim().trim_end_matches("[]").trim_end();
    if base.starts_with("any") || matches!(base, "void" | "record" | "trigger" | "internal") {
        return true;
    }
    !matches!(base, "inet" | "cidr" | "timetz")
        && base != "oidvector"
        && !crate::collation::is_citext(base)
        && !crate::range::is_range_type(base)
        && !crate::range::is_multirange_type(base)
        && crate::pgtypes::oid_of_name(base).is_some()
        && enum_labels(base).is_none()
}

/// A type `regclass` and its kin, stored apart from the oid each stands for.
fn is_reg_type(t: &str) -> bool {
    matches!(
        t,
        "regclass"
            | "regtype"
            | "regproc"
            | "regprocedure"
            | "regoper"
            | "regoperator"
            | "regrole"
            | "regnamespace"
            | "regconfig"
            | "regdictionary"
            | "regcollation"
    )
}

/// Is `def` a system catalog or an information_schema view?
fn system_catalog(def: &TableDef) -> bool {
    (def.name.starts_with("pg_") && !def.name.starts_with("pg_temp"))
        || def.name.starts_with("information_schema.")
}

/// Whether this rewrite can change nothing in `s`, read in place: the
/// statement was copied to find out, 40 ms over a 200,000-item `IN` list
/// (RP-202). Every value in it must come from somewhere this module would
/// look at: a plain table's plain column with no collation of its own, a
/// literal, an operator, or a built-in call whose every overload returns a
/// plain type. A cast, a COLLATE, a subquery, `pg_collation_for` or a user
/// function, a WITH, VALUES, or a FROM item that is not a table, and the
/// rewrite runs as before.
fn over_plain_values(s: &pg_query::protobuf::SelectStmt, defs: &[(String, TableDef)]) -> bool {
    fn from_plain(n: &pg_query::protobuf::Node, quals: &mut Vec<pg_query::protobuf::Node>) -> bool {
        match n.node.as_ref() {
            Some(N::RangeVar(_)) => true,
            Some(N::JoinExpr(j)) => {
                if let Some(q) = j.quals.as_deref() {
                    quals.push(q.clone());
                }
                j.larg.as_deref().is_some_and(|l| from_plain(l, quals))
                    && j.rarg.as_deref().is_some_and(|r| from_plain(r, quals))
            }
            _ => false,
        }
    }
    if s.with_clause.is_some() || !s.values_lists.is_empty() {
        return false;
    }
    let mut quals = Vec::new();
    if !s.from_clause.iter().all(|f| from_plain(f, &mut quals)) {
        return false;
    }
    if !defs.iter().all(|(_, d)| {
        d.columns.iter().all(plain_column)
            && (system_catalog(d) || !d.columns.iter().any(|c| is_reg_type(&c.pg_type)))
    }) {
        return false;
    }
    !s.target_list
        .iter()
        .chain(s.where_clause.as_deref())
        .chain(s.having_clause.as_deref())
        .chain(s.group_clause.iter())
        .chain(s.sort_clause.iter())
        .chain(s.distinct_clause.iter())
        .chain(s.window_clause.iter())
        .chain(quals.iter())
        .any(|n| crate::expr_any(n, &opaque))
}

/// A column [`over_plain_values`] need not look at: a plain type's, with no
/// collation of its own.
fn plain_column(c: &Column) -> bool {
    c.extra.get_str("enum_type").is_err()
        && crate::collation::column_collation(c).is_none()
        && plain_type(&c.pg_type)
}

/// A node that may bring in a value [`plain_column`] says nothing about.
fn opaque(n: &pg_query::protobuf::Node) -> bool {
    match n.node.as_ref() {
        // A cast to a plain type gives nothing below a type to act on.
        Some(N::TypeCast(tc)) => !tc
            .type_name
            .as_ref()
            .is_some_and(|t| plain_type(&crate::type_name_of(t))),
        Some(N::CollateClause(_) | N::SubLink(_)) => true,
        Some(N::FuncCall(f)) => match crate::func_name(f) {
            Some(name) => {
                name == "pg_collation_for"
                    || crate::correlated::user_function_named(&name)
                    || !crate::funcsig::builtin_returns_all(&name, &plain_type)
            }
            None => true,
        },
        _ => false,
    }
}

/// The comparison rewrite over an expression of one table's columns: a
/// CHECK, a partial index's predicate, a partition's bound condition. They
/// compare as a WHERE over the table does (RP-1439). `true` when anything
/// changed.
pub(crate) fn rewrite_expression(
    node: &mut pg_query::protobuf::Node,
    def: &TableDef,
) -> Result<bool> {
    // Read in place first: this runs for each row a constraint checks.
    if def.columns.iter().all(plain_column) && !crate::expr_any(node, &opaque) {
        return Ok(false);
    }
    let defs = [(def.name.clone(), def.clone())];
    let mut r = Rewriter {
        scope: &defs,
        changed: false,
        collate_locations: std::cell::RefCell::new(Vec::new()),
        derived: std::cell::RefCell::new(Vec::new()),
        in_qual: std::cell::Cell::new(false),
        stored_expression: true,
    };
    r.expr(node)?;
    Ok(r.changed)
}

thread_local! {
    /// Where, in a stored expression's own text, the COLLATE clause of the
    /// last 42P21 [`rewrite_expression`] raised sits.
    static STORED_COLLATE_LOCATION: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// The location [`rewrite_expression`]'s last collation conflict recorded,
/// consumed: an offset into the text it was given (`SELECT <expression>`).
pub(crate) fn take_stored_collate_location() -> Option<i32> {
    STORED_COLLATE_LOCATION.with(std::cell::Cell::take)
}

/// Every `COLLATE` clause's location under `node`, in the tree's order:
/// the same order in an expression and in its deparsed text parsed again.
pub(crate) fn collate_clause_locations(node: &pg_query::protobuf::Node) -> Vec<i32> {
    let found = std::cell::RefCell::new(Vec::new());
    crate::expr_any(node, &|n| {
        if let Some(N::CollateClause(cc)) = n.node.as_ref() {
            found.borrow_mut().push(cc.location);
        }
        false
    });
    found.into_inner()
}

fn column_enum(c: &Column) -> Option<(String, Vec<String>)> {
    let ty = c.extra.get_str("enum_type").unwrap_or(&c.pg_type);
    enum_labels(ty).map(|labels| (ty.to_string(), labels))
}

/// The type of a correlated scalar subquery (`exprType` of its SubLink) or
/// of a user function's call.
fn call_type(node: &pg_query::protobuf::Node) -> Option<String> {
    let Some(N::FuncCall(f)) = node.node.as_ref() else {
        return None;
    };
    crate::correlated::correlated_type(f).or_else(|| {
        let name = func_name(f)?;
        let called = crate::correlated::user_function_for(&name, &f.args)?;
        called.columns.is_empty().then_some(called.return_type)
    })
}

/// The parts of `node` one of which is its value, and whose type it has
/// (`select_common_type`, `exprType`): the arms of a COALESCE, a CASE or a
/// GREATEST, NULLIF's first operand, and the argument of an aggregate or a
/// window function that answers one of its inputs.
fn values_of(node: &pg_query::protobuf::Node) -> Vec<&pg_query::protobuf::Node> {
    match node.node.as_ref() {
        Some(N::CoalesceExpr(c)) => c.args.iter().collect(),
        Some(N::MinMaxExpr(m)) => m.args.iter().collect(),
        Some(N::CaseExpr(c)) => c
            .args
            .iter()
            .filter_map(|w| match w.node.as_ref() {
                Some(N::CaseWhen(w)) => w.result.as_deref(),
                _ => None,
            })
            .chain(c.defresult.as_deref())
            .collect(),
        Some(N::AExpr(e)) if e.kind == AExprKind::AexprNullif as i32 => {
            e.lexpr.as_deref().into_iter().collect()
        }
        // `(array[a, b])[i]`.
        Some(N::AIndirection(i)) => match (
            i.arg.as_deref().and_then(|a| a.node.as_ref()),
            i.indirection.as_slice(),
        ) {
            (Some(N::AArrayExpr(a)), [index]) if matches!(index.node.as_ref(), Some(N::AIndices(x)) if !x.is_slice) => {
                a.elements.iter().collect()
            }
            _ => Vec::new(),
        },
        Some(N::FuncCall(f)) => match func_name(f).as_deref() {
            Some("min" | "max" | "lag" | "lead" | "first_value" | "last_value" | "nth_value") => {
                f.args.first().into_iter().collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

struct Rewriter<'a> {
    scope: &'a [(String, TableDef)],
    changed: bool,
    /// Where each explicit `COLLATE` seen so far was written, for a
    /// conflict's cursor.
    collate_locations: std::cell::RefCell<Vec<(String, i32)>>,
    /// Expressions this rewrite produced that carry a collation: a grouped
    /// nondeterministic column's representative value.
    derived: std::cell::RefCell<Vec<(pg_query::protobuf::Node, String)>>,
    /// Visiting a qual (WHERE / HAVING / ON), where the planner reduces
    /// `x = x` to `x IS NOT NULL` and so compares nothing.
    in_qual: std::cell::Cell<bool>,
    /// Rewriting a stored expression ([`rewrite_expression`]), not a
    /// statement. Two conflicting implicit collations fail when the
    /// comparison runs (`check_collation_set`), not here: a CHECK over them
    /// is created, and a row with a NULL operand passes it (RP-1439).
    stored_expression: bool,
}

impl<'a> Rewriter<'a> {
    fn over(scope: &'a [(String, TableDef)]) -> Self {
        Rewriter {
            scope,
            changed: false,
            collate_locations: std::cell::RefCell::new(Vec::new()),
            derived: std::cell::RefCell::new(Vec::new()),
            in_qual: std::cell::Cell::new(false),
            stored_expression: false,
        }
    }
}

impl Rewriter<'_> {
    /// The enum type `node` statically has: a column of an enum type, or a
    /// cast to one.
    fn enum_of(&self, node: &pg_query::protobuf::Node) -> Option<(String, Vec<String>)> {
        match node.node.as_ref() {
            Some(N::ColumnRef(c)) => {
                let parts: Vec<&str> = c
                    .fields
                    .iter()
                    .filter_map(|f| match f.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.as_str()),
                        _ => None,
                    })
                    .collect();
                match parts.as_slice() {
                    [q, col] | [_, q, col] => self
                        .scope
                        .iter()
                        .find(|(n, _)| n == q)
                        .and_then(|(_, def)| def.column(col))
                        .and_then(column_enum),
                    [col] => {
                        let hits: Vec<&Column> = self
                            .scope
                            .iter()
                            .filter_map(|(_, def)| def.column(col))
                            .collect();
                        match hits.as_slice() {
                            [one] => column_enum(one),
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            Some(N::TypeCast(tc)) => {
                let ty = tc.type_name.as_ref().map(type_name_of)?;
                enum_labels(&ty).map(|labels| (ty, labels))
            }
            _ => match call_type(node) {
                Some(ty) => enum_labels(&ty).map(|labels| (ty, labels)),
                None => values_of(node).into_iter().find_map(|v| self.enum_of(v)),
            },
        }
    }

    /// The network type `node` statically has: an `inet` / `cidr` column in
    /// scope, or a cast to one. A `timetz` too, which `timetz_cmp` orders by
    /// its instant and then its zone, neither of which its text leads with.
    fn net_of(&self, node: &pg_query::protobuf::Node) -> Option<String> {
        let net = |t: &str| matches!(t, "inet" | "cidr" | "timetz").then(|| t.to_string());
        match node.node.as_ref() {
            Some(N::ColumnRef(c)) => {
                let parts: Vec<&str> = c
                    .fields
                    .iter()
                    .filter_map(|f| match f.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.as_str()),
                        _ => None,
                    })
                    .collect();
                let column = match parts.as_slice() {
                    [q, col] | [_, q, col] => self
                        .scope
                        .iter()
                        .find(|(n, _)| n == q)
                        .and_then(|(_, def)| def.column(col)),
                    [col] => {
                        let hits: Vec<&Column> = self
                            .scope
                            .iter()
                            .filter_map(|(_, def)| def.column(col))
                            .collect();
                        match hits.as_slice() {
                            [one] => Some(*one),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                column.and_then(|c| net(&c.pg_type))
            }
            Some(N::TypeCast(tc)) => net(&tc.type_name.as_ref().map(type_name_of)?),
            _ => match call_type(node) {
                Some(ty) => net(&ty),
                None => values_of(node).into_iter().find_map(|v| self.net_of(v)),
            },
        }
    }

    /// The range or multirange type `node` statically has: a column of one
    /// in scope, or a cast to one.
    fn range_of(&self, node: &pg_query::protobuf::Node) -> Option<String> {
        let ranged = |t: &str| {
            (crate::range::is_range_type(t) || crate::range::is_multirange_type(t))
                .then(|| t.to_string())
        };
        match node.node.as_ref() {
            Some(N::ColumnRef(c)) => self.column_of(c).and_then(|c| ranged(&c.pg_type)),
            Some(N::TypeCast(tc)) => ranged(&tc.type_name.as_ref().map(type_name_of)?),
            _ => match call_type(node) {
                Some(ty) => ranged(&ty),
                None => values_of(node).into_iter().find_map(|v| self.range_of(v)),
            },
        }
    }

    /// Whether `node` is statically a `"char"`, which sorts by its byte
    /// (`charlt`), where its text form spells a high byte as `\ooo`.
    fn char_of(&self, node: &pg_query::protobuf::Node) -> bool {
        match node.node.as_ref() {
            Some(N::ColumnRef(c)) => self
                .column_of(c)
                .is_some_and(|c| c.pg_type == crate::QUOTED_CHAR),
            Some(N::TypeCast(tc)) => tc
                .type_name
                .as_ref()
                .is_some_and(|t| type_name_of(t) == crate::QUOTED_CHAR),
            _ => false,
        }
    }

    /// Whether `node` is statically an `oidvector` -- a column of one in
    /// scope, or a cast to one -- whose ordering operators are
    /// `btoidvectorcmp`'s, not an array's (RP-603).
    fn oidvec_of(&self, node: &pg_query::protobuf::Node) -> bool {
        self.oidvector_type(node) == Some("oidvector")
    }

    /// Whether `node` is statically an `oidvector[]` -- a column of one, a
    /// cast to one, an `ARRAY[...]` of `oidvector`s -- which `array_cmp`
    /// orders element by element with `btoidvectorcmp` (RP-611).
    fn oidvec_arr_of(&self, node: &pg_query::protobuf::Node) -> bool {
        self.oidvector_type(node) == Some("oidvector[]")
    }

    fn oidvector_type(&self, node: &pg_query::protobuf::Node) -> Option<&'static str> {
        oidvector_type(node, &|c| self.column_of(c).map(|c| c.pg_type.clone()))
    }

    /// One side of an ordering comparison against an `oidvector[]`, as its
    /// order key under `tag`: an `oidvector[]` as it is, anything else cast
    /// to one first.
    fn oidvec_arr_side(
        &self,
        node: &pg_query::protobuf::Node,
        tag: &str,
    ) -> pg_query::protobuf::Node {
        if self.oidvec_arr_of(node) {
            return Self::range_key(node.clone(), tag);
        }
        Self::range_key(
            pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(node.clone())),
                    type_name: Some(type_name_node("oidvector[]")),
                    location: -1,
                }))),
            },
            tag,
        )
    }

    /// One side of an ordering comparison against an `oidvector`, as its
    /// order key: an `oidvector` as it is, anything else -- a literal, a
    /// parameter -- cast to one first, as the operator's input is.
    fn oidvec_side(&self, node: &pg_query::protobuf::Node) -> pg_query::protobuf::Node {
        if self.oidvec_of(node) {
            return Self::range_key(node.clone(), "oidvector");
        }
        Self::range_key(
            pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(node.clone())),
                    type_name: Some(type_name_node("oidvector")),
                    location: -1,
                }))),
            },
            "oidvector",
        )
    }

    /// `__range_sortkey(node, 'type')`.
    fn range_key(node: pg_query::protobuf::Node, ty: &str) -> pg_query::protobuf::Node {
        let ty = pg_query::protobuf::Node {
            node: Some(N::AConst(pg_query::protobuf::AConst {
                isnull: false,
                location: -1,
                val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                    sval: ty.into(),
                })),
            })),
        };
        pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                funcname: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: "__range_sortkey".into(),
                    })),
                }],
                args: vec![node, ty],
                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                location: -1,
                ..Default::default()
            }))),
        }
    }

    /// The column `c` names in scope, when it names exactly one.
    fn column_of(&self, c: &pg_query::protobuf::ColumnRef) -> Option<&Column> {
        scope_column(self.scope, c)
    }

    /// Is `node` a table's column of a `reg*` type? (A system catalog's is
    /// left as it is: its readers compare the names it is written with.)
    fn reg_column(&self, node: &pg_query::protobuf::Node) -> bool {
        let Some(N::ColumnRef(c)) = node.node.as_ref() else {
            return false;
        };
        self.column_of(c).is_some_and(|column| {
            is_reg_type(&column.pg_type)
                && !self.scope.iter().any(|(_, def)| {
                    system_catalog(def) && def.columns.iter().any(|c| std::ptr::eq(c, column))
                })
        })
    }

    /// Is an operand of `e`, or a member of its list, a [`Self::reg_column`]?
    fn reg_operand(&self, e: &pg_query::protobuf::AExpr) -> bool {
        e.lexpr.as_deref().is_some_and(|n| self.reg_column(n))
            || match e.rexpr.as_deref() {
                Some(pg_query::protobuf::Node {
                    node: Some(N::List(items)),
                }) => items.items.iter().any(|n| self.reg_column(n)),
                Some(n) => self.reg_column(n),
                None => false,
            }
    }

    /// Is `node` a column of no collation -- a VALUES or set-operation
    /// column whose rows' implicit collations conflict (RP-803)?
    fn indeterminate(&self, node: &pg_query::protobuf::Node) -> bool {
        match node.node.as_ref() {
            Some(N::ColumnRef(c)) => self.column_of(c).is_some_and(|col| {
                col.extra.get_str("collation") == Ok(crate::collation::INDETERMINATE)
            }),
            _ => false,
        }
    }

    /// The LOCALE collation (one that orders differently from bytes) a
    /// text operand carries: an explicit `COLLATE`, or its column's
    /// declared collation. `(name, explicit)`.
    fn coll_of(&self, node: &pg_query::protobuf::Node) -> Option<(String, bool)> {
        let locale = |name: &str| {
            crate::collation::resolve(name)
                .ok()
                .filter(crate::collation::Resolved::is_locale)
                .map(|_| name.to_string())
        };
        if let Some((_, c)) = self
            .derived
            .borrow()
            .iter()
            .find(|(d, _)| crate::same_expression(d, node))
        {
            return Some((c.clone(), false));
        }
        match node.node.as_ref() {
            Some(N::CollateClause(cc)) => {
                locale(&crate::collation::clause_name(cc)).map(|n| (n, true))
            }
            Some(N::ColumnRef(c)) => self
                .column_of(c)
                .and_then(crate::collation::column_collation)
                .and_then(|n| locale(&n))
                .map(|n| (n, false)),
            Some(N::TypeCast(tc)) if Self::is_citext_cast(tc) => {
                Some((crate::collation::CITEXT.to_string(), false))
            }
            // A cast keeps a COLLATE it was written over, explicit; a cast
            // to a collated domain gives the domain's, implicit (RP-796).
            Some(N::TypeCast(tc)) => match cast_collate_clause(tc) {
                Some(cc) => locale(&crate::collation::clause_name(cc)).map(|n| (n, true)),
                None => domain_cast_collation(tc)
                    .and_then(|n| locale(&n))
                    .map(|n| (n, false)),
            },
            _ => None,
        }
    }

    /// `x::citext`: a citext value, which carries citext's comparison.
    fn is_citext_cast(tc: &pg_query::protobuf::TypeCast) -> bool {
        tc.type_name.as_ref().is_some_and(|t| {
            t.array_bounds.is_empty() && crate::collation::is_citext(&type_name_of(t))
        })
    }

    /// Is `node` statically a `citext[]` -- a cast to one or a column of one?
    fn citext_array(&self, node: &pg_query::protobuf::Node) -> bool {
        let arr = |t: &str| {
            t.trim()
                .strip_suffix("[]")
                .is_some_and(|e| crate::collation::is_citext(e.trim_end()))
        };
        match node.node.as_ref() {
            Some(N::TypeCast(tc)) => tc.type_name.as_ref().is_some_and(|t| {
                !t.array_bounds.is_empty() && crate::collation::is_citext(&type_name_of(t))
                    || arr(&type_name_of(t))
            }),
            Some(N::ColumnRef(c)) => self.column_of(c).is_some_and(|col| arr(&col.pg_type)),
            _ => false,
        }
    }

    /// Is `node` statically a string of a type OTHER than citext -- a
    /// `text` / `varchar` column or cast? PostgreSQL resolves `citext =
    /// text` to text's operator (citext casts implicitly to text), so such
    /// an operand takes citext's comparison away.
    fn plain_string(&self, node: &pg_query::protobuf::Node) -> bool {
        let plain = |t: &str| {
            let t = t.trim();
            !crate::collation::is_citext(t)
                && matches!(
                    t,
                    "text" | "varchar" | "bpchar" | "name" | "character varying" | "character"
                )
                || t.starts_with("varchar(")
                || t.starts_with("character varying(")
        };
        match node.node.as_ref() {
            Some(N::TypeCast(tc)) => tc
                .type_name
                .as_ref()
                .is_some_and(|t| t.array_bounds.is_empty() && plain(&type_name_of(t))),
            Some(N::ColumnRef(c)) => self.column_of(c).is_some_and(|col| plain(&col.pg_type)),
            _ => false,
        }
    }

    /// The collation a comparison or ordering of these operands uses: an
    /// explicit one wins; two different explicit ones are PostgreSQL's
    /// 42P21, two different implicit ones its 42P22.
    fn coll_between(&self, nodes: &[&pg_query::protobuf::Node]) -> Result<Option<String>> {
        // Every collation in play, a `C`-family one included: an explicit
        // `COLLATE "C"` still conflicts with an explicit ICU collation.
        let any = |n: &pg_query::protobuf::Node| -> Option<(String, bool)> {
            match n.node.as_ref() {
                Some(N::CollateClause(cc)) => {
                    let name = crate::collation::clause_name(cc);
                    self.collate_locations
                        .borrow_mut()
                        .push((name.clone(), cc.location));
                    Some((name, true))
                }
                // A column of no collation takes no part (`COLLATE_NONE`)
                // (RP-803).
                Some(N::ColumnRef(c)) => self
                    .column_of(c)
                    .and_then(crate::collation::column_collation)
                    .filter(|name| name != crate::collation::INDETERMINATE)
                    .map(|name| (name, false)),
                Some(N::TypeCast(tc)) if Self::is_citext_cast(tc) => {
                    Some((crate::collation::CITEXT.to_string(), false))
                }
                // A cast keeps a COLLATE it was written over, explicit; a
                // cast to a collated domain gives the domain's, implicit
                // (RP-796).
                Some(N::TypeCast(tc)) => match cast_collate_clause(tc) {
                    Some(cc) => {
                        let name = crate::collation::clause_name(cc);
                        self.collate_locations
                            .borrow_mut()
                            .push((name.clone(), cc.location));
                        Some((name, true))
                    }
                    None => domain_cast_collation(tc).map(|name| (name, false)),
                },
                _ => None,
            }
        };
        let found: Vec<(String, bool)> = nodes.iter().filter_map(|n| any(n)).collect();
        // citext against a plain string type is text's comparison.
        if found
            .iter()
            .all(|(n, e)| n == crate::collation::CITEXT && !e)
            && nodes.iter().any(|n| self.plain_string(n))
        {
            return Ok(None);
        }
        let winner = self.coll_winner(&found)?;
        Ok(winner.filter(|name| {
            name == crate::collation::INDETERMINATE
                || crate::collation::resolve(name).is_ok_and(|r| r.is_locale())
        }))
    }

    fn coll_winner(&self, found: &[(String, bool)]) -> Result<Option<String>> {
        let explicit: Vec<&String> = found.iter().filter(|(_, e)| *e).map(|(n, _)| n).collect();
        if let Some(first) = explicit.first() {
            if let Some(other) = explicit.iter().find(|n| *n != first) {
                // PostgreSQL's cursor is at the conflicting clause. A stored
                // expression's locations are in its own text, not the
                // statement's: the statement that wrote it maps this one
                // back ([`take_stored_collate_location`]).
                if let Some((_, loc)) = self
                    .collate_locations
                    .borrow()
                    .iter()
                    .rev()
                    .find(|(n, _)| n == *other)
                {
                    if self.stored_expression {
                        STORED_COLLATE_LOCATION.with(|l| l.set(Some(*loc)));
                    } else {
                        set_error_location(*loc);
                    }
                }
                return Err(Error::Sqlstate(
                    "42P21",
                    format!("collation mismatch between explicit collations \"{first}\" and \"{other}\""),
                ));
            }
            return Ok(Some((*first).clone()));
        }
        let implicit: Vec<&String> = found.iter().map(|(n, _)| n).collect();
        if let Some(first) = implicit.first() {
            if implicit.iter().any(|n| n != first) {
                if self.stored_expression {
                    return Ok(Some(crate::collation::INDETERMINATE.to_string()));
                }
                return Err(Error::Sqlstate(
                    "42P22",
                    "could not determine which collation to use for string comparison".into(),
                ));
            }
            return Ok(Some((*first).clone()));
        }
        Ok(None)
    }

    /// `min` / `max` call `f` over `arg`, a column of no collation: `CASE
    /// WHEN count(arg) < 2 THEN f(arg::text) ELSE __coll_key(<none>,
    /// f(arg::text)) END`, the count with `f`'s FILTER, DISTINCT and
    /// window, so it fails as `text_larger` does, on the first comparison.
    /// The cast keeps the rewritten call from matching again.
    fn indeterminate_extreme(
        f: &pg_query::protobuf::FuncCall,
        arg: &pg_query::protobuf::Node,
    ) -> pg_query::protobuf::Node {
        let call = |name: &str, a: pg_query::protobuf::Node| {
            let mut g = f.clone();
            g.funcname = vec![string_node(name)];
            g.args = vec![a];
            pg_query::protobuf::Node {
                node: Some(N::FuncCall(Box::new(g))),
            }
        };
        let extreme = call(
            &func_name(f).unwrap_or_default(),
            pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(arg.clone())),
                    type_name: Some(type_name_node("text")),
                    location: -1,
                }))),
            },
        );
        let fewer_than_two = pg_query::protobuf::Node {
            node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
                kind: pg_query::protobuf::AExprKind::AexprOp as i32,
                name: vec![string_node("<")],
                lexpr: Some(Box::new(call("count", arg.clone()))),
                rexpr: Some(Box::new(int_const(2))),
                location: -1,
            }))),
        };
        pg_query::protobuf::Node {
            node: Some(N::CaseExpr(Box::new(pg_query::protobuf::CaseExpr {
                args: vec![pg_query::protobuf::Node {
                    node: Some(N::CaseWhen(Box::new(pg_query::protobuf::CaseWhen {
                        expr: Some(Box::new(fewer_than_two)),
                        result: Some(Box::new(extreme.clone())),
                        location: -1,
                        ..Default::default()
                    }))),
                }],
                defresult: Some(Box::new(Self::coll_key(
                    &extreme,
                    crate::collation::INDETERMINATE,
                ))),
                location: -1,
                ..Default::default()
            }))),
        }
    }

    /// `__coll_key('collation', node)`, the `COLLATE` wrapper stripped.
    fn coll_key(node: &pg_query::protobuf::Node, collation: &str) -> pg_query::protobuf::Node {
        Self::coll_call("__coll_key", node, collation)
    }

    /// The type `node` statically has: a column's, a cast's, or that of
    /// what a `COLLATE` is over.
    fn static_type(&self, node: &pg_query::protobuf::Node) -> Option<String> {
        match node.node.as_ref()? {
            N::CollateClause(cc) => self.static_type(cc.arg.as_deref()?),
            N::ColumnRef(c) => self.column_of(c).map(|c| c.pg_type.clone()),
            N::TypeCast(tc) => tc.type_name.as_ref().map(type_name_of),
            _ => None,
        }
    }

    /// Is `node` statically an array?
    fn array_of(&self, node: &pg_query::protobuf::Node) -> bool {
        match node.node.as_ref() {
            Some(N::CollateClause(cc)) => cc.arg.as_deref().is_some_and(|a| self.array_of(a)),
            Some(N::AArrayExpr(_)) => true,
            _ => self.static_type(node).is_some_and(|t| t.ends_with("[]")),
        }
    }

    /// Is `node` statically a `char(n)`?
    fn padded(&self, node: &pg_query::protobuf::Node) -> bool {
        self.static_type(node).is_some_and(|t| {
            let base = t.split('(').next().unwrap_or_default().trim();
            matches!(base, "bpchar" | "char" | "character")
        })
    }

    /// One side of a string comparison against `peer`, as its sort key. An
    /// untyped string literal against a `char(n)` resolves to `bpchar`
    /// (the operator is `bpchareq`, `bpcharlt`, ...), so its trailing blanks
    /// take no part either: `k = 'r  '` holds for a `char(3)` `'r'`
    /// (RP-1832).
    fn coll_side_against(
        &self,
        node: &pg_query::protobuf::Node,
        peer: &pg_query::protobuf::Node,
        collation: &str,
    ) -> pg_query::protobuf::Node {
        // The literal's own COLLATE has done its work: `collation` is the
        // comparison's.
        let bare = match node.node.as_ref() {
            Some(N::CollateClause(cc)) => cc.arg.as_deref().unwrap_or(node),
            _ => node,
        };
        let untyped = matches!(
            bare.node.as_ref(),
            Some(N::AConst(c)) if matches!(c.val, Some(a_const::Val::Sval(_)))
        );
        if untyped && self.padded(peer) {
            return self.coll_side(&Self::cast_to(bare, "bpchar"), collation);
        }
        self.coll_side(node, collation)
    }

    /// One side of a string comparison as its sort key. A `char(n)`'s
    /// padding takes no part (`bpcharcmp` compares `bcTruelen` bytes), and
    /// its cast to `text` drops it.
    fn coll_side(
        &self,
        node: &pg_query::protobuf::Node,
        collation: &str,
    ) -> pg_query::protobuf::Node {
        if !self.padded(node) {
            return Self::coll_key(node, collation);
        }
        let bare = match node.node.as_ref() {
            Some(N::CollateClause(cc)) => cc.arg.as_deref().unwrap_or(node),
            _ => node,
        };
        Self::coll_key(&Self::cast_to(bare, "text"), collation)
    }

    /// One side of an array comparison, each element its sort key, as
    /// `array_cmp` compares the elements under the operator's collation. A
    /// side of no known type (a literal) is a `text[]`.
    fn coll_array_side(
        &self,
        node: &pg_query::protobuf::Node,
        collation: &str,
    ) -> pg_query::protobuf::Node {
        if self.array_of(node) {
            return Self::coll_call("__coll_keys", node, collation);
        }
        let bare = match node.node.as_ref() {
            Some(N::CollateClause(cc)) => cc.arg.as_deref().unwrap_or(node),
            _ => node,
        };
        Self::coll_call("__coll_keys", &Self::cast_to(bare, "text[]"), collation)
    }

    /// `l op r` with no collation to compare by: the operator is strict, so
    /// NULL when either side is, and 42P22 otherwise. `l || r` is NULL in
    /// exactly those cases, and `__coll_keyv` reads its text only when it
    /// is not.
    fn undetermined(
        l: &pg_query::protobuf::Node,
        r: &pg_query::protobuf::Node,
    ) -> pg_query::protobuf::Node {
        let both = op_expr("||", Self::cast_to(l, "text"), Self::cast_to(r, "text"));
        op_expr(
            "=",
            Self::coll_keyv(&both, crate::collation::INDETERMINATE),
            Self::cast_to(&string_const(""), "text"),
        )
    }

    fn cast_to(node: &pg_query::protobuf::Node, ty: &str) -> pg_query::protobuf::Node {
        pg_query::protobuf::Node {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(node.clone())),
                type_name: Some(type_name_node(ty)),
                location: -1,
            }))),
        }
    }

    /// `__coll_keyv(...)`: the key with its text, for an extreme.
    fn coll_keyv(node: &pg_query::protobuf::Node, collation: &str) -> pg_query::protobuf::Node {
        Self::coll_call("__coll_keyv", node, collation)
    }

    /// The value a `__coll_key(collation, value)` call keys.
    fn keyed_value(key: &pg_query::protobuf::Node) -> pg_query::protobuf::Node {
        match key.node.as_ref() {
            Some(N::FuncCall(f)) if f.args.len() == 2 => f.args[1].clone(),
            _ => key.clone(),
        }
    }

    /// Whether `l op r` is a column under its declared collation
    /// `collation`, a locale one, and a string constant, in either order
    /// (RP-1806; a nondeterministic one's equality too, RP-1838).
    fn declared_range(
        &self,
        l: &pg_query::protobuf::Node,
        r: &pg_query::protobuf::Node,
        collation: &str,
    ) -> bool {
        let column = |n: &pg_query::protobuf::Node| {
            matches!(n.node.as_ref(), Some(N::ColumnRef(_)))
                && self
                    .coll_of(n)
                    .is_some_and(|(c, explicit)| !explicit && c == collation)
        };
        let constant = |n: &pg_query::protobuf::Node| {
            match n.node.as_ref() {
            Some(N::AConst(c)) => matches!(c.val, Some(a_const::Val::Sval(_))),
            Some(N::TypeCast(tc)) => {
                tc.arg.as_deref().is_some_and(|a| {
                    matches!(a.node.as_ref(), Some(N::AConst(c)) if matches!(c.val, Some(a_const::Val::Sval(_))))
                }) && tc.type_name.as_ref().is_some_and(|t| {
                    matches!(
                        crate::type_name_of(t).as_str(),
                        "text" | "varchar" | "pg_catalog.text" | "pg_catalog.varchar"
                    )
                })
            }
            _ => false,
        }
        };
        // `Lower` is citext's, whose equality is not a collation's.
        crate::collation::resolve(collation)
            .is_ok_and(|r| r.is_locale() && !matches!(r, crate::collation::Resolved::Lower))
            && ((column(l) && constant(r)) || (constant(l) && column(r)))
    }

    /// `__coll_compare('collation', l, r)` over two `__coll_key` sides: the
    /// collation's comparator on the values they key (RP-2116).
    fn coll_compare(
        l: &pg_query::protobuf::Node,
        r: &pg_query::protobuf::Node,
        collation: &str,
    ) -> pg_query::protobuf::Node {
        let mut call = Self::coll_call(
            crate::collation::COMPARE_FN,
            &Self::keyed_value(l),
            collation,
        );
        if let Some(N::FuncCall(f)) = call.node.as_mut() {
            f.args.push(Self::keyed_value(r));
        }
        call
    }

    /// `__coll_extreme('collation', which, values)`: the least or greatest
    /// of an array's non-null texts by the collation's comparator, where a
    /// key cannot stand for a value (RP-2116).
    fn coll_extreme(
        which: &str,
        values: pg_query::protobuf::Node,
        collation: &str,
    ) -> pg_query::protobuf::Node {
        let sconst = |v: &str| pg_query::protobuf::Node {
            node: Some(N::AConst(pg_query::protobuf::AConst {
                isnull: false,
                location: -1,
                val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                    sval: v.to_string(),
                })),
            })),
        };
        pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                funcname: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: crate::collation::EXTREME_FN.into(),
                    })),
                }],
                args: vec![sconst(collation), sconst(which), values],
                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                location: -1,
                ..Default::default()
            }))),
        }
    }

    /// `min(arg)` / `max(arg)` under a collation that orders by its
    /// comparator: the extreme of `array_agg(arg)`, over the same window
    /// when there is one (RP-2116).
    fn coll_extreme_agg(
        &mut self,
        f: &pg_query::protobuf::FuncCall,
        which: &str,
        arg: &pg_query::protobuf::Node,
        collation: &str,
    ) -> Result<pg_query::protobuf::Node> {
        let bare = match arg.node.as_ref() {
            Some(N::CollateClause(cc)) => cc.arg.as_deref().unwrap_or(arg),
            _ => arg,
        };
        let mut agg = f.clone();
        agg.funcname = vec![pg_query::protobuf::Node {
            node: Some(N::String(pg_query::protobuf::String {
                sval: "array_agg".into(),
            })),
        }];
        agg.args = vec![Self::cast_to(bare, "text")];
        if let Some(w) = agg.over.as_deref_mut() {
            self.window(w)?;
        }
        let values = pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(agg))),
        };
        Ok(Self::coll_extreme(which, values, collation))
    }

    fn int_const(v: i32) -> pg_query::protobuf::Node {
        pg_query::protobuf::Node {
            node: Some(N::AConst(pg_query::protobuf::AConst {
                isnull: false,
                location: -1,
                val: Some(a_const::Val::Ival(pg_query::protobuf::Integer { ival: v })),
            })),
        }
    }

    fn coll_call(
        function: &str,
        node: &pg_query::protobuf::Node,
        collation: &str,
    ) -> pg_query::protobuf::Node {
        let inner = match node.node.as_ref() {
            Some(N::CollateClause(cc)) => {
                cc.arg.as_deref().cloned().unwrap_or_else(|| node.clone())
            }
            _ => node.clone(),
        };
        let name = pg_query::protobuf::Node {
            node: Some(N::AConst(pg_query::protobuf::AConst {
                isnull: false,
                location: -1,
                val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                    sval: collation.to_string(),
                })),
            })),
        };
        pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                funcname: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: function.into(),
                    })),
                }],
                args: vec![name, inner],
                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                location: -1,
                ..Default::default()
            }))),
        }
    }

    /// `hashtext(x)` (`hashbpchar`, `hashtextextended`,
    /// `hashbpcharextended`) whose argument has a nondeterministic ICU
    /// collation: `__coll_hash('collation', 'hashtext', x[, seed])`.
    fn collated_hash(&self, f: &pg_query::protobuf::FuncCall) -> Option<pg_query::protobuf::Node> {
        if f.over.is_some() || f.agg_star || f.agg_distinct || f.funcname.len() > 2 {
            return None;
        }
        let name = func_name(f)?;
        let arity = match name.as_str() {
            "hashtext" | "hashbpchar" => 1,
            "hashtextextended" | "hashbpcharextended" => 2,
            _ => return None,
        };
        if f.args.len() != arity {
            return None;
        }
        let (collation, _) = self.coll_of(&f.args[0])?;
        if !matches!(
            crate::collation::resolve(&collation),
            Ok(crate::collation::Resolved::Icu {
                deterministic: false,
                ..
            })
        ) {
            return None;
        }
        let internal = if arity == 2 {
            "__coll_hash_extended"
        } else {
            "__coll_hash"
        };
        let mut call = Self::coll_call(internal, &f.args[0], &collation);
        if let Some(N::FuncCall(g)) = call.node.as_mut() {
            let value = g.args.pop()?;
            g.args.push(string_const(&name));
            g.args.push(value);
            g.args.extend(f.args[1..].iter().cloned());
            g.location = f.location;
        }
        Some(call)
    }

    /// A call of one of the string functions the citext extension
    /// overloads for a citext first argument, as the extension's SQL body
    /// defines it (citext--1.4.sql): the match is case-insensitive.
    fn citext_function(
        &self,
        f: &pg_query::protobuf::FuncCall,
    ) -> Option<pg_query::protobuf::Node> {
        if f.over.is_some() || f.agg_star || f.agg_distinct || f.funcname.len() > 2 {
            return None;
        }
        let name = func_name(f)?;
        // The functions only the extension has, whatever their arguments'
        // types: PostgreSQL finds no other candidate.
        if let Some(template) = crate::collation::citext_only_function(&name, f.args.len()) {
            return Self::substituted(template, &f.args);
        }
        let first = f.args.first()?;
        let citext = crate::collation::CITEXT;
        if !self.coll_of(first).is_some_and(|(c, x)| !x && c == citext) {
            return None;
        }
        // A pattern written as a plain text value picks text's function.
        if f.args.get(1).is_some_and(|a| self.plain_string(a)) {
            return None;
        }
        const QUOTE: &str = "__regex_quote(($2)::text)";
        let template = match (name.as_str(), f.args.len()) {
            ("strpos", 2) => "strpos(lower(($1)::text), lower(($2)::text))".to_string(),
            ("replace", 3) => format!("regexp_replace(($1)::text, {QUOTE}, ($3)::text, 'gi')"),
            ("split_part", 3) => {
                format!("(regexp_split_to_array(($1)::text, {QUOTE}, 'i'))[$3]")
            }
            (
                "regexp_match" | "regexp_matches" | "regexp_split_to_array"
                | "regexp_split_to_table",
                2,
            ) => format!("{name}(($1)::text, '(?i)' || ($2)::text)"),
            ("regexp_replace", 3) => "regexp_replace(($1)::text, ($2)::text, ($3)::text, 'i')".into(),
            // With flags: case-insensitive unless they ask for `c`.
            (
                "regexp_match" | "regexp_matches" | "regexp_split_to_array"
                | "regexp_split_to_table",
                3,
            ) => format!("{name}(($1)::text, ($2)::text, {})", Self::CITEXT_FLAGS.replace("$f", "$3")),
            ("regexp_replace", 4) => format!(
                "regexp_replace(($1)::text, ($2)::text, ($3)::text, {})",
                Self::CITEXT_FLAGS.replace("$f", "$4")
            ),
            ("translate", 3) => {
                "translate(translate(($1)::text, lower(($2)::text), ($3)::text), upper(($2)::text), ($3)::text)"
                    .into()
            }
            _ => return None,
        };
        Self::substituted(&template, &f.args)
    }

    /// citext's flags rule for the regexp functions (citext--1.4.sql):
    /// `$f`, with `i` added unless it holds `c`.
    const CITEXT_FLAGS: &'static str =
        "(case when strpos(($f)::text, 'c') = 0 then ($f)::text || 'i' else ($f)::text end)";

    /// `template` parsed, its `$n` replaced by the call's arguments.
    fn substituted(
        template: &str,
        args: &[pg_query::protobuf::Node],
    ) -> Option<pg_query::protobuf::Node> {
        let mut out = parse_expr(&format!("select {template}"))?;
        fn subst(node: &mut pg_query::protobuf::Node, args: &[pg_query::protobuf::Node]) {
            match node.node.as_mut() {
                Some(N::ParamRef(p)) => {
                    if let Some(a) = usize::try_from(p.number)
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|n| args.get(n))
                    {
                        *node = a.clone();
                    }
                }
                Some(N::FuncCall(f)) => f.args.iter_mut().for_each(|a| subst(a, args)),
                Some(N::BoolExpr(b)) => b.args.iter_mut().for_each(|a| subst(a, args)),
                Some(N::CollateClause(c)) => {
                    if let Some(a) = c.arg.as_deref_mut() {
                        subst(a, args);
                    }
                }
                Some(N::CaseExpr(c)) => {
                    for w in &mut c.args {
                        if let Some(N::CaseWhen(w)) = w.node.as_mut() {
                            for part in [w.expr.as_deref_mut(), w.result.as_deref_mut()]
                                .into_iter()
                                .flatten()
                            {
                                subst(part, args);
                            }
                        }
                    }
                    if let Some(d) = c.defresult.as_deref_mut() {
                        subst(d, args);
                    }
                }
                Some(N::AExpr(e)) => {
                    for side in [e.lexpr.as_deref_mut(), e.rexpr.as_deref_mut()]
                        .into_iter()
                        .flatten()
                    {
                        subst(side, args);
                    }
                }
                Some(N::TypeCast(tc)) => {
                    if let Some(a) = tc.arg.as_deref_mut() {
                        subst(a, args);
                    }
                }
                Some(N::AIndirection(ind)) => {
                    if let Some(a) = ind.arg.as_deref_mut() {
                        subst(a, args);
                    }
                    for i in &mut ind.indirection {
                        if let Some(N::AIndices(x)) = i.node.as_mut() {
                            if let Some(u) = x.uidx.as_deref_mut() {
                                subst(u, args);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        subst(&mut out, args);
        Some(out)
    }

    /// An extreme read back under citext's collation is a citext again.
    fn typed_value(value: pg_query::protobuf::Node, collation: &str) -> pg_query::protobuf::Node {
        if collation != crate::collation::CITEXT {
            return value;
        }
        pg_query::protobuf::Node {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(value)),
                type_name: Some(type_name_node("citext")),
                location: -1,
            }))),
        }
    }

    /// `__coll_value(key)`: an extreme key back to its text.
    fn coll_value(key: pg_query::protobuf::Node) -> pg_query::protobuf::Node {
        pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                funcname: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: "__coll_value".into(),
                    })),
                }],
                args: vec![key],
                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                location: -1,
                ..Default::default()
            }))),
        }
    }

    /// `__net_sortkey(node)`.
    fn net_key(node: pg_query::protobuf::Node) -> pg_query::protobuf::Node {
        pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                funcname: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: "__net_sortkey".into(),
                    })),
                }],
                args: vec![node],
                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                location: -1,
                ..Default::default()
            }))),
        }
    }

    /// One side of a comparison against network type `ty`, as its key: a
    /// value of the type as it is, anything else cast to it first (which
    /// validates and normalises a literal).
    fn net_side(&self, node: &pg_query::protobuf::Node, ty: &str) -> pg_query::protobuf::Node {
        if self.net_of(node).is_some() {
            return Self::net_key(node.clone());
        }
        Self::net_key(pg_query::protobuf::Node {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(node.clone())),
                type_name: Some(type_name_node(ty)),
                location: -1,
            }))),
        })
    }

    /// `split_part(key, '|', 2)::ty`: an extreme key back to its value.
    fn net_value(key: pg_query::protobuf::Node, ty: &str) -> pg_query::protobuf::Node {
        let mut node = parse_expr(&format!("SELECT split_part(NULL::text, '|', 2)::{ty}"))
            .expect("a fixed shape parses");
        if let Some(N::TypeCast(tc)) = node.node.as_mut() {
            if let Some(N::FuncCall(f)) = tc.arg.as_deref_mut().and_then(|a| a.node.as_mut()) {
                f.args[0] = key;
            }
        }
        node
    }

    /// `array_position(ARRAY[labels]::text[], node::text)`.
    fn ord(node: pg_query::protobuf::Node, labels: &[String]) -> pg_query::protobuf::Node {
        let quoted: Vec<String> = labels
            .iter()
            .map(|l| format!("'{}'", l.replace('\'', "''")))
            .collect();
        let sql = format!(
            "SELECT array_position(ARRAY[{}]::text[], NULL::text)",
            quoted.join(", ")
        );
        let mut call = parse_expr(&sql).expect("a fixed shape parses");
        if let Some(N::FuncCall(f)) = call.node.as_mut() {
            f.args[1] = pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(node)),
                    type_name: Some(type_name_node("text")),
                    location: -1,
                }))),
            };
        }
        call
    }

    /// `CASE position WHEN 1 THEN 'first' ... END::enum` -- a position back
    /// to its label, typed as the enum.
    fn label_of(
        position: pg_query::protobuf::Node,
        ty: &str,
        labels: &[String],
    ) -> pg_query::protobuf::Node {
        let whens: Vec<String> = labels
            .iter()
            .enumerate()
            .map(|(i, l)| format!("WHEN {} THEN '{}'", i + 1, l.replace('\'', "''")))
            .collect();
        let sql = format!("SELECT (CASE NULL::int4 {} END)::{ty}", whens.join(" "));
        let mut node = parse_expr(&sql).expect("a fixed shape parses");
        if let Some(N::TypeCast(tc)) = node.node.as_mut() {
            if let Some(N::CaseExpr(c)) = tc.arg.as_deref_mut().and_then(|a| a.node.as_mut()) {
                c.arg = Some(Box::new(position));
            }
        }
        node
    }

    /// One side of a comparison against enum `labels`: an enum-typed operand
    /// by position, a literal label as its position.
    fn side(
        &self,
        node: &pg_query::protobuf::Node,
        ty: &str,
        labels: &[String],
    ) -> Result<pg_query::protobuf::Node> {
        if self.enum_of(node).is_some() {
            return Ok(Self::ord(node.clone(), labels));
        }
        if let Some(N::AConst(c)) = node.node.as_ref() {
            if let Some(a_const::Val::Sval(sv)) = c.val.as_ref() {
                let Some(i) = labels.iter().position(|l| *l == sv.sval) else {
                    return Err(Error::Sqlstate(
                        "22P02",
                        format!(
                            "invalid input value for enum {}: \"{}\"",
                            crate::user_enum(ty).map_or_else(
                                || crate::schemas::type_visible_name(ty),
                                |(oid, _)| crate::regtype_text(oid)
                            ),
                            sv.sval
                        ),
                    ));
                };
                return Ok(int_const((i + 1) as i64));
            }
        }
        // Anything else -- a parameter, an expression -- is cast to the
        // enum (which checks the label) and ranked.
        Ok(Self::ord(
            pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(node.clone())),
                    type_name: Some(type_name_node(ty)),
                    location: -1,
                }))),
            },
            labels,
        ))
    }

    /// A sort key: one whose own type orders by something other than its
    /// stored form is keyed; any other is an expression like the select
    /// list's, its comparisons rewritten (`order by x > '9.5.0.0'::inet`
    /// compares by `network_cmp`, not the text, RP-762).
    fn sort_by(&mut self, item: &mut pg_query::protobuf::Node) -> Result<()> {
        if let Some(N::SortBy(sb)) = item.node.as_mut() {
            // What a computed key is computed from is rewritten first: a
            // key over `max(mood)` is over the greatest mood.
            if let Some(key) = sb.node.as_deref_mut() {
                if !values_of(key).is_empty()
                    && (self.enum_of(key).is_some()
                        || self.net_of(key).is_some()
                        || self.range_of(key).is_some())
                {
                    self.expr(key)?;
                }
            }
            if let Some(key) = sb.node.as_deref() {
                if let Some((_, labels)) = self.enum_of(key) {
                    sb.node = Some(Box::new(Self::ord(key.clone(), &labels)));
                    self.changed = true;
                } else if self.net_of(key).is_some() {
                    sb.node = Some(Box::new(Self::net_key(key.clone())));
                    self.changed = true;
                } else if let Some(ty) = self.range_of(key) {
                    sb.node = Some(Box::new(Self::range_key(key.clone(), &ty)));
                    self.changed = true;
                } else if self.oidvec_of(key) {
                    sb.node = Some(Box::new(Self::range_key(key.clone(), "oidvector")));
                    self.changed = true;
                } else if self.oidvec_arr_of(key) {
                    sb.node = Some(Box::new(Self::range_key(key.clone(), "oidvector[]")));
                    self.changed = true;
                } else if self.range_of(key).is_none() && self.char_of(key) {
                    sb.node = Some(Box::new(Self::range_key(key.clone(), crate::QUOTED_CHAR)));
                    self.changed = true;
                } else if self.indeterminate(key) {
                    // A sort by a column of no collation fails as it starts
                    // (`varstr_sortsupport`'s `check_collation_set`) (RP-803),
                    // over no rows too (RP-820).
                    return Err(crate::collation::indeterminate());
                } else if let Some((collation, _)) = self.coll_of(key) {
                    // A libc collation on Windows is compared, not keyed
                    // (RP-2116).
                    sb.node = Some(Box::new(
                        if crate::collation::orders_by_comparator(&collation) {
                            Self::coll_call(crate::collation::COMPARATOR_KEY, key, &collation)
                        } else {
                            Self::coll_key(key, &collation)
                        },
                    ));
                    self.changed = true;
                } else if let Some(key) = sb.node.as_deref_mut() {
                    self.expr(key)?;
                }
            }
        }
        Ok(())
    }

    fn window(&mut self, w: &mut pg_query::protobuf::WindowDef) -> Result<()> {
        for o in &mut w.order_clause {
            self.sort_by(o)?;
        }
        Ok(())
    }

    /// Rewrite an expression tree in place.
    fn expr(&mut self, node: &mut pg_query::protobuf::Node) -> Result<()> {
        // The comparison itself, before its operands are visited.
        if let Some(N::AExpr(e)) = node.node.as_ref() {
            let kind = AExprKind::try_from(e.kind);
            let op = operator_name(e).ok().map(str::to_string);
            let ordered = matches!(op.as_deref(), Some("<" | "<=" | ">" | ">="));
            let equality = matches!(op.as_deref(), Some("=" | "<>" | "!="));
            // Two citext arrays compare element keys.
            if kind == Ok(AExprKind::AexprOp) && (ordered || equality) {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if self.citext_array(l) || self.citext_array(r) {
                        let citext = crate::collation::CITEXT;
                        let nl = Self::coll_call("__coll_keys", l, citext);
                        let nr = Self::coll_call("__coll_keys", r, citext);
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // The `reg*` types have no comparison operators: each is
            // compared as the oid it is binary-coercible to.
            let compared = match kind {
                Ok(
                    AExprKind::AexprOp
                    | AExprKind::AexprOpAny
                    | AExprKind::AexprOpAll
                    | AExprKind::AexprIn
                    | AExprKind::AexprDistinct
                    | AExprKind::AexprNotDistinct,
                ) => ordered || equality,
                Ok(
                    AExprKind::AexprBetween
                    | AExprKind::AexprNotBetween
                    | AExprKind::AexprBetweenSym
                    | AExprKind::AexprNotBetweenSym,
                ) => true,
                _ => false,
            };
            if compared && self.reg_operand(e) {
                if let Some(N::AExpr(e)) = node.node.as_mut() {
                    let cast = |n: &mut pg_query::protobuf::Node| {
                        if self.reg_column(n) {
                            *n = Self::cast_to(n, "oid");
                        }
                    };
                    if let Some(l) = e.lexpr.as_deref_mut() {
                        cast(l);
                    }
                    match e.rexpr.as_deref_mut() {
                        Some(pg_query::protobuf::Node {
                            node: Some(N::List(items)),
                        }) => items.items.iter_mut().for_each(cast),
                        Some(r) => cast(r),
                        None => {}
                    }
                }
                self.changed = true;
                return self.expr(node);
            }
            // A string comparison between columns of no collation fails on
            // each row it compares (`texteq` / `text_lt`'s
            // `check_collation_set`), except `x = x` in a qual, which the
            // planner reduces to `x IS NOT NULL` (RP-820).
            if kind == Ok(AExprKind::AexprOp) && (ordered || equality) {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    let reduced = self.in_qual.get()
                        && op.as_deref() == Some("=")
                        && crate::same_expression(l, r);
                    if self.indeterminate(l) && self.indeterminate(r) && !reduced {
                        let none = crate::collation::INDETERMINATE;
                        let (nl, nr) = (Self::coll_key(l, none), Self::coll_key(r, none));
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // BETWEEN under a locale collation: as the comparisons it
            // abbreviates, each then compared by key.
            if matches!(
                kind,
                Ok(AExprKind::AexprBetween | AExprKind::AexprNotBetween)
            ) {
                if let (Some(l), Some(N::List(bounds))) = (
                    e.lexpr.as_deref(),
                    e.rexpr.as_deref().and_then(|r| r.node.as_ref()),
                ) {
                    if let [lo, hi] = bounds.items.as_slice() {
                        if self.coll_between(&[l, lo, hi])?.is_some() {
                            let negated = kind == Ok(AExprKind::AexprNotBetween);
                            let cmp =
                                |op: &str,
                                 a: &pg_query::protobuf::Node,
                                 b: &pg_query::protobuf::Node| {
                                    pg_query::protobuf::Node {
                                        node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
                                            kind: AExprKind::AexprOp as i32,
                                            name: vec![pg_query::protobuf::Node {
                                                node: Some(N::String(pg_query::protobuf::String {
                                                    sval: op.to_string(),
                                                })),
                                            }],
                                            lexpr: Some(Box::new(a.clone())),
                                            rexpr: Some(Box::new(b.clone())),
                                            location: -1,
                                        }))),
                                    }
                                };
                            let (a, b) = if negated {
                                (cmp("<", l, lo), cmp(">", l, hi))
                            } else {
                                (cmp(">=", l, lo), cmp("<=", l, hi))
                            };
                            *node = pg_query::protobuf::Node {
                                node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                                    xpr: None,
                                    boolop: if negated {
                                        BoolExprType::OrExpr as i32
                                    } else {
                                        BoolExprType::AndExpr as i32
                                    },
                                    args: vec![a, b],
                                    location: -1,
                                }))),
                            };
                            self.changed = true;
                            return self.expr(node);
                        }
                    }
                }
            }
            // A comparison under a LOCALE collation compares sort keys --
            // but `texteq` / `bpchareq` under a deterministic one compare
            // the bytes (`memcmp`), as a plain comparison does, which a
            // storage filter, an index and ANALYZE's statistics then serve
            // (RP-1500).
            if kind == Ok(AExprKind::AexprOp) && (ordered || equality) {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    let collation = self.coll_between(&[l, r])?;
                    let bytewise_eq = |c: &str| -> Result<bool> {
                        Ok(equality
                            && c != crate::collation::INDETERMINATE
                            && c != crate::collation::CITEXT
                            && !self.array_of(l)
                            && !self.array_of(r)
                            && crate::collation::resolve(c)?.deterministic())
                    };
                    let collation = match collation {
                        Some(c) if bytewise_eq(&c)? => None,
                        c => c,
                    };
                    if let Some(collation) = collation {
                        if collation == crate::collation::INDETERMINATE {
                            *node = Self::undetermined(l, r);
                            self.changed = true;
                            return Ok(());
                        }
                        let arrays = self.array_of(l) || self.array_of(r);
                        // While EXPLAIN plans for its estimate only, a
                        // column compared under its own deterministic
                        // locale collation with a constant is the filter
                        // the estimate reads under that collation
                        // (RP-1806); the statement, when it runs, compares
                        // sort keys.
                        if !arrays
                            && COLLATED_RANGE_AS_FILTER.with(std::cell::Cell::get)
                            && self.declared_range(l, r, &collation)
                        {
                            return Ok(());
                        }
                        // A libc collation on Windows is compared, not
                        // keyed: `l < r` is `__coll_compare(l, r) < 0`
                        // (RP-2116). Equality of two texts is the bytes',
                        // above; of two arrays it is `array_eq`'s, here.
                        if crate::collation::orders_by_comparator(&collation) {
                            let call = if arrays {
                                Self::coll_compare(
                                    &self.coll_array_side(l, &collation),
                                    &self.coll_array_side(r, &collation),
                                    &collation,
                                )
                            } else {
                                Self::coll_compare(
                                    &self.coll_side_against(l, r, &collation),
                                    &self.coll_side_against(r, l, &collation),
                                    &collation,
                                )
                            };
                            if let Some(N::AExpr(e)) = node.node.as_mut() {
                                e.lexpr = Some(Box::new(call));
                                e.rexpr = Some(Box::new(Self::int_const(0)));
                            }
                            self.changed = true;
                            return Ok(());
                        }
                        let (nl, nr) = if arrays {
                            (
                                self.coll_array_side(l, &collation),
                                self.coll_array_side(r, &collation),
                            )
                        } else {
                            (
                                self.coll_side_against(l, r, &collation),
                                self.coll_side_against(r, l, &collation),
                            )
                        };
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // citext's pattern operators are case-insensitive: LIKE is
            // ILIKE and `~` is `~*` over a citext left operand, whatever
            // the pattern's type.
            if matches!(kind, Ok(AExprKind::AexprLike))
                || (kind == Ok(AExprKind::AexprOp)
                    && matches!(op.as_deref(), Some("~~" | "!~~" | "~" | "!~")))
            {
                if let Some(l) = e.lexpr.as_deref() {
                    if self
                        .coll_of(l)
                        .is_some_and(|(c, explicit)| !explicit && c == crate::collation::CITEXT)
                    {
                        let to = format!("{}*", op.clone().unwrap_or_default());
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            if e.kind == AExprKind::AexprLike as i32 {
                                e.kind = AExprKind::AexprIlike as i32;
                            }
                            e.name = vec![pg_query::protobuf::Node {
                                node: Some(N::String(pg_query::protobuf::String { sval: to })),
                            }];
                        }
                        self.changed = true;
                        // Still visit the operands (a pattern's own subquery).
                        return self.expr(node);
                    }
                }
            }
            // LIKE has no meaning under a nondeterministic collation.
            if matches!(kind, Ok(AExprKind::AexprLike | AExprKind::AexprIlike))
                || (kind == Ok(AExprKind::AexprOp)
                    && matches!(op.as_deref(), Some("~~" | "~~*" | "!~~" | "!~~*")))
            {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if let Some(collation) = self.coll_between(&[l, r])? {
                        if collation != crate::collation::CITEXT
                            && collation != crate::collation::INDETERMINATE
                            && !crate::collation::resolve(&collation)?.deterministic()
                        {
                            return Err(Error::FeatureNotSupported(
                                "nondeterministic collations are not supported for LIKE".into(),
                            ));
                        }
                    }
                }
            }
            // `x = ANY(array)` over citext compares keys.
            if matches!(kind, Ok(AExprKind::AexprOpAny | AExprKind::AexprOpAll))
                && (ordered || equality)
            {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    let citext = crate::collation::CITEXT;
                    // `citext = ANY(ARRAY['A'])` is text's: the array is text[].
                    if self.citext_array(r) && !self.plain_string(l) {
                        let nl = Self::coll_key(l, citext);
                        let nr = Self::coll_call("__coll_keys", r, citext);
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            if matches!(kind, Ok(AExprKind::AexprIn)) {
                if let (Some(l), Some(N::List(items))) = (
                    e.lexpr.as_deref(),
                    e.rexpr.as_deref().and_then(|r| r.node.as_ref()),
                ) {
                    let mut all: Vec<&pg_query::protobuf::Node> = vec![l];
                    all.extend(items.items.iter());
                    let arrays = all.iter().any(|n| self.array_of(n));
                    // `= ANY` of `texteq` under a deterministic collation
                    // compares the bytes, as `=` does (RP-1500).
                    let collation = match self.coll_between(&all)? {
                        Some(c)
                            if !arrays
                                && c != crate::collation::INDETERMINATE
                                && c != crate::collation::CITEXT
                                && crate::collation::resolve(&c)?.deterministic() =>
                        {
                            None
                        }
                        c => c,
                    };
                    if let Some(collation) = collation {
                        // While EXPLAIN plans for its estimate only, a
                        // column's IN list of string constants under its
                        // own collation is the `= ANY` the estimate reads
                        // under it (RP-1838), as a comparison is.
                        if !arrays
                            && COLLATED_RANGE_AS_FILTER.with(std::cell::Cell::get)
                            && !items.items.is_empty()
                            && items
                                .items
                                .iter()
                                .all(|i| self.declared_range(l, i, &collation))
                        {
                            return Ok(());
                        }
                        // A libc collation on Windows is compared, not
                        // keyed (RP-2116): `transformAExprIn` makes an IN
                        // over arrays the OR of its `=`s (an array type has
                        // no array type for a ScalarArrayOpExpr), NOT IN
                        // the AND of its `<>`s, each `array_eq`'s.
                        if arrays && crate::collation::orders_by_comparator(&collation) {
                            let negated = op.as_deref() == Some("<>");
                            let lside = self.coll_array_side(l, &collation);
                            let mut args: Vec<pg_query::protobuf::Node> = items
                                .items
                                .iter()
                                .map(|i| {
                                    op_expr(
                                        if negated { "<>" } else { "=" },
                                        Self::coll_compare(
                                            &lside,
                                            &self.coll_array_side(i, &collation),
                                            &collation,
                                        ),
                                        Self::int_const(0),
                                    )
                                })
                                .collect();
                            *node = if args.len() == 1 {
                                args.remove(0)
                            } else {
                                pg_query::protobuf::Node {
                                    node: Some(N::BoolExpr(Box::new(
                                        pg_query::protobuf::BoolExpr {
                                            xpr: None,
                                            boolop: if negated {
                                                BoolExprType::AndExpr as i32
                                            } else {
                                                BoolExprType::OrExpr as i32
                                            },
                                            args,
                                            location: -1,
                                        },
                                    ))),
                                }
                            };
                            self.changed = true;
                            return Ok(());
                        }
                        let key = |n: &pg_query::protobuf::Node| {
                            if arrays {
                                self.coll_array_side(n, &collation)
                            } else {
                                self.coll_side_against(n, l, &collation)
                            }
                        };
                        let items: Vec<pg_query::protobuf::Node> =
                            items.items.iter().map(key).collect();
                        let lkey = key(l);
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(lkey));
                            e.rexpr = Some(Box::new(pg_query::protobuf::Node {
                                node: Some(N::List(pg_query::protobuf::List { items })),
                            }));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            if kind == Ok(AExprKind::AexprOp) && (ordered || equality) {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if let Some(ty) = self.net_of(l).or_else(|| self.net_of(r)) {
                        let (nl, nr) = (self.net_side(l, &ty), self.net_side(r, &ty));
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // An `oidvector`'s ordering operators are `oidvectorlt` ..
            // `oidvectorge`, over `btoidvectorcmp`: the shorter vector first,
            // not an array's element-by-element order. Each side compares as
            // its order key (RP-603); `=` and `<>` agree with an array's.
            if kind == Ok(AExprKind::AexprOp) && ordered {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if self.oidvec_of(l) || self.oidvec_of(r) {
                        let (nl, nr) = (self.oidvec_side(l), self.oidvec_side(r));
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // Two `oidvector[]`s: `array_cmp`, which compares element by
            // element with the element type's B-tree support function,
            // `btoidvectorcmp`. Each side compares as its order key (RP-611).
            if kind == Ok(AExprKind::AexprOp) && ordered {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if self.oidvec_arr_of(l) || self.oidvec_arr_of(r) {
                        let nl = self.oidvec_arr_side(l, "oidvector[]");
                        let nr = self.oidvec_arr_side(r, "oidvector[]");
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // `v < ANY (vs)` / `ALL` over an `oidvector[]` that is not an
            // `ARRAY[...]` written in place: each element of it keyed as the
            // left side is (RP-611).
            if matches!(kind, Ok(AExprKind::AexprOpAny | AExprKind::AexprOpAll)) && ordered {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if !matches!(r.node.as_ref(), Some(N::AArrayExpr(_)))
                        && (self.oidvec_of(l) || self.oidvec_arr_of(r))
                    {
                        let nl = self.oidvec_side(l);
                        let nr = self.oidvec_arr_side(r, crate::range_ops::OIDVECTOR_ELEMENTS);
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(nr));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // `v < ANY (ARRAY[...])` / `ALL` over an `oidvector`: each
            // element of the array keyed as the left side is.
            if matches!(kind, Ok(AExprKind::AexprOpAny | AExprKind::AexprOpAll)) && ordered {
                if let (
                    Some(l),
                    Some(
                        r @ pg_query::protobuf::Node {
                            node: Some(N::AArrayExpr(a)),
                        },
                    ),
                ) = (e.lexpr.as_deref(), e.rexpr.as_deref())
                {
                    if self.oidvec_of(l) || self.oidvec_arr_of(r) {
                        let mut keyed = a.clone();
                        keyed.elements = a.elements.iter().map(|x| self.oidvec_side(x)).collect();
                        let nl = self.oidvec_side(l);
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(nl));
                            e.rexpr = Some(Box::new(pg_query::protobuf::Node {
                                node: Some(N::AArrayExpr(keyed)),
                            }));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // The containment operators (`<<`, `<<=`, `>>`, `>>=`, `&&`):
            // `__net_op(op, l, r)`, each side cast to the network type.
            if kind == Ok(AExprKind::AexprOp)
                && matches!(op.as_deref(), Some("<<" | "<<=" | ">>" | ">>=" | "&&"))
            {
                if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                    if let Some(ty) = self.net_of(l).or_else(|| self.net_of(r)) {
                        let cast = |n: &pg_query::protobuf::Node| -> pg_query::protobuf::Node {
                            if self.net_of(n).is_some() {
                                return n.clone();
                            }
                            pg_query::protobuf::Node {
                                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                                    arg: Some(Box::new(n.clone())),
                                    type_name: Some(type_name_node(&ty)),
                                    location: -1,
                                }))),
                            }
                        };
                        let op_text = pg_query::protobuf::Node {
                            node: Some(N::AConst(pg_query::protobuf::AConst {
                                isnull: false,
                                location: -1,
                                val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                                    sval: op.clone().unwrap_or_default(),
                                })),
                            })),
                        };
                        *node = pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                                funcname: vec![pg_query::protobuf::Node {
                                    node: Some(N::String(pg_query::protobuf::String {
                                        sval: "__net_op".into(),
                                    })),
                                }],
                                args: vec![op_text, cast(l), cast(r)],
                                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall
                                    as i32,
                                location: -1,
                                ..Default::default()
                            }))),
                        };
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            // Network arithmetic: `inet + n`, `n + inet`, `inet - n`,
            // `inet - inet` (a bigint), `~inet`, `inet & inet`, `inet | inet`.
            if kind == Ok(AExprKind::AexprOp)
                && matches!(op.as_deref(), Some("+" | "-" | "&" | "|" | "~"))
            {
                let (l, r) = (e.lexpr.as_deref(), e.rexpr.as_deref());
                let net_side = l
                    .and_then(|n| self.net_of(n))
                    .or_else(|| r.and_then(|n| self.net_of(n)))
                    .filter(|ty| ty != "timetz");
                if let (Some(ty), Some(r)) = (net_side, r) {
                    let op = op.clone().unwrap_or_default();
                    let untyped = |n: &pg_query::protobuf::Node| {
                        matches!(n.node.as_ref(), Some(N::AConst(c))
                            if matches!(c.val, Some(a_const::Val::Sval(_))))
                    };
                    let as_net = |n: &pg_query::protobuf::Node| -> pg_query::protobuf::Node {
                        if self.net_of(n).is_some() {
                            return n.clone();
                        }
                        pg_query::protobuf::Node {
                            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                                arg: Some(Box::new(n.clone())),
                                type_name: Some(type_name_node(&ty)),
                                location: -1,
                            }))),
                        }
                    };
                    let both_net = l.is_some_and(|l| self.net_of(l).is_some() || untyped(l))
                        && (self.net_of(r).is_some() || untyped(r));
                    let call = |name: &str, args: Vec<pg_query::protobuf::Node>| {
                        pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                                funcname: vec![pg_query::protobuf::Node {
                                    node: Some(N::String(pg_query::protobuf::String {
                                        sval: name.into(),
                                    })),
                                }],
                                args,
                                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall
                                    as i32,
                                location: -1,
                                ..Default::default()
                            }))),
                        }
                    };
                    let text = |v: &str| pg_query::protobuf::Node {
                        node: Some(N::AConst(pg_query::protobuf::AConst {
                            isnull: false,
                            location: -1,
                            val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                                sval: v.into(),
                            })),
                        })),
                    };
                    // The result is an inet, or for two of them a bigint:
                    // cast, so it is TYPED as one.
                    let inet = |n: pg_query::protobuf::Node| Self::cast_to(&n, "inet");
                    *node = match (op.as_str(), l) {
                        ("-", Some(l)) if both_net => {
                            Self::cast_to(&call("__net_diff", vec![as_net(l), as_net(r)]), "int8")
                        }
                        ("&" | "|", Some(l)) => {
                            inet(call("__net_arith", vec![text(&op), as_net(l), as_net(r)]))
                        }
                        // A NULL placeholder would short-circuit the call.
                        ("~", None) => {
                            inet(call("__net_arith", vec![text("~"), text(""), as_net(r)]))
                        }
                        (_, Some(l)) => {
                            inet(call("__net_arith", vec![text(&op), l.clone(), r.clone()]))
                        }
                        _ => return Ok(()),
                    };
                    self.changed = true;
                    return Ok(());
                }
            }
            // `inet_col IN (...)`: each member cast to the type, so a literal
            // is compared in its canonical form.
            if matches!(kind, Ok(AExprKind::AexprIn)) {
                if let (Some(l), Some(N::List(items))) = (
                    e.lexpr.as_deref(),
                    e.rexpr.as_deref().and_then(|r| r.node.as_ref()),
                ) {
                    if let Some(ty) = self.net_of(l) {
                        let items: Vec<pg_query::protobuf::Node> =
                            items.items.iter().map(|i| self.net_side(i, &ty)).collect();
                        let lkey = Self::net_key(l.clone());
                        if let Some(N::AExpr(e)) = node.node.as_mut() {
                            e.lexpr = Some(Box::new(lkey));
                            e.rexpr = Some(Box::new(pg_query::protobuf::Node {
                                node: Some(N::List(pg_query::protobuf::List { items })),
                            }));
                        }
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
            if kind == Ok(AExprKind::AexprOp) && ordered {
                let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
                    return Ok(());
                };
                if let Some((ty, labels)) = self.enum_of(l).or_else(|| self.enum_of(r)) {
                    let (nl, nr) = (self.side(l, &ty, &labels)?, self.side(r, &ty, &labels)?);
                    if let Some(N::AExpr(e)) = node.node.as_mut() {
                        e.lexpr = Some(Box::new(nl));
                        e.rexpr = Some(Box::new(nr));
                    }
                    self.changed = true;
                    return Ok(());
                }
            }
            // A BETWEEN over a network type: as the comparisons
            // `transformAExprBetween` expands it into, `a >= b AND a <= c`
            // (SYMMETRIC: OR'd with the bounds swapped), each then resolved
            // and keyed by `__net_sortkey` on its own, as PostgreSQL
            // resolves each comparison on its own (RP-610).
            if matches!(
                kind,
                Ok(AExprKind::AexprBetween
                    | AExprKind::AexprNotBetween
                    | AExprKind::AexprBetweenSym
                    | AExprKind::AexprNotBetweenSym)
            ) {
                if let (Some(l), Some(N::List(bounds))) = (
                    e.lexpr.as_deref(),
                    e.rexpr.as_deref().and_then(|r| r.node.as_ref()),
                ) {
                    if let [lo, hi] = bounds.items.as_slice() {
                        if [l, lo, hi].iter().any(|n| self.net_of(n).is_some()) {
                            let negated = matches!(
                                kind,
                                Ok(AExprKind::AexprNotBetween | AExprKind::AexprNotBetweenSym)
                            );
                            let symmetric = matches!(
                                kind,
                                Ok(AExprKind::AexprBetweenSym | AExprKind::AexprNotBetweenSym)
                            );
                            let forward =
                                between_as_comparisons(l.clone(), lo.clone(), hi.clone(), negated);
                            *node = if symmetric {
                                let swapped = between_as_comparisons(
                                    l.clone(),
                                    hi.clone(),
                                    lo.clone(),
                                    negated,
                                );
                                bool_expr(
                                    if negated {
                                        BoolExprType::AndExpr
                                    } else {
                                        BoolExprType::OrExpr
                                    },
                                    vec![forward, swapped],
                                )
                            } else {
                                forward
                            };
                            self.changed = true;
                            return self.expr(node);
                        }
                    }
                }
            }
            if matches!(
                kind,
                Ok(AExprKind::AexprBetween | AExprKind::AexprNotBetween)
            ) {
                if let (Some(l), Some(N::List(bounds))) = (
                    e.lexpr.as_deref(),
                    e.rexpr.as_deref().and_then(|r| r.node.as_ref()),
                ) {
                    // An `oidvector` BETWEEN: as the comparisons it
                    // abbreviates, over the order keys (RP-603).
                    if let ([lo, hi], true) = (bounds.items.as_slice(), self.oidvec_of(l)) {
                        let negated = kind == Ok(AExprKind::AexprNotBetween);
                        let key = self.oidvec_side(l);
                        let (lo, hi) = (self.oidvec_side(lo), self.oidvec_side(hi));
                        *node = between_as_comparisons(key, lo, hi, negated);
                        self.changed = true;
                        return Ok(());
                    }
                    // An `oidvector[]` BETWEEN, likewise (RP-611).
                    if let ([lo, hi], true) = (bounds.items.as_slice(), self.oidvec_arr_of(l)) {
                        let negated = kind == Ok(AExprKind::AexprNotBetween);
                        let tag = "oidvector[]";
                        let key = self.oidvec_arr_side(l, tag);
                        let (lo, hi) =
                            (self.oidvec_arr_side(lo, tag), self.oidvec_arr_side(hi, tag));
                        *node = between_as_comparisons(key, lo, hi, negated);
                        self.changed = true;
                        return Ok(());
                    }
                    if let Some((ty, labels)) = self.enum_of(l) {
                        // As the comparisons it abbreviates: the lowering has
                        // no BETWEEN over an expression.
                        let [lo, hi] = bounds.items.as_slice() else {
                            return Ok(());
                        };
                        let negated = kind == Ok(AExprKind::AexprNotBetween);
                        let cmp =
                            |op: &str, a: pg_query::protobuf::Node, b: pg_query::protobuf::Node| {
                                pg_query::protobuf::Node {
                                    node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
                                        kind: AExprKind::AexprOp as i32,
                                        name: vec![pg_query::protobuf::Node {
                                            node: Some(N::String(pg_query::protobuf::String {
                                                sval: op.to_string(),
                                            })),
                                        }],
                                        lexpr: Some(Box::new(a)),
                                        rexpr: Some(Box::new(b)),
                                        location: -1,
                                    }))),
                                }
                            };
                        let pos = self.side(l, &ty, &labels)?;
                        let (lo, hi) = (self.side(lo, &ty, &labels)?, self.side(hi, &ty, &labels)?);
                        let (a, b) = if negated {
                            (cmp("<", pos.clone(), lo), cmp(">", pos, hi))
                        } else {
                            (cmp(">=", pos.clone(), lo), cmp("<=", pos, hi))
                        };
                        *node = pg_query::protobuf::Node {
                            node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                                xpr: None,
                                boolop: if negated {
                                    BoolExprType::OrExpr as i32
                                } else {
                                    BoolExprType::AndExpr as i32
                                },
                                args: vec![a, b],
                                location: -1,
                            }))),
                        };
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
        }
        // `pg_collation_for(x)` / `COLLATION FOR (x)`: the collation the
        // operand carries, known here -- an explicit COLLATE, the column's
        // declared one, `"default"` for other text, NULL for a type that
        // takes none.
        if let Some(N::FuncCall(f)) = node.node.as_ref() {
            if func_name(f).as_deref() == Some("pg_collation_for")
                && f.args.len() == 1
                && !matches!(f.funcname.first().and_then(|n| n.node.as_ref()),
                    Some(N::String(s)) if s.sval == crate::COLLATION_FOR_SCHEMA)
            {
                let arg = &f.args[0];
                let rendered: Option<String> = match arg.node.as_ref() {
                    Some(N::CollateClause(cc)) => Some(crate::collation::clause_name(cc)),
                    Some(N::ColumnRef(c)) => match self.column_of(c) {
                        Some(col) => match col.extra.get_str("collation") {
                            Ok(name) => Some(name.to_string()),
                            // `name` is collatable, and always "C".
                            Err(_) if col.pg_type == "name" => Some("C".into()),
                            // Text -- or a VALUES / subquery column whose
                            // type is only settled when the statement runs.
                            Err(_) if crate::collation::collatable(&col.pg_type) => None,
                            // A parse-analysis error in PostgreSQL: raised
                            // whether or not a row is read. It names the
                            // column's type, a domain rather than its base.
                            Err(_) => {
                                return Err(Error::DatatypeMismatch(format!(
                                    "collations are not supported by type {}",
                                    col.extra.get_str("domain_type").map_or_else(
                                        |_| crate::display_type(&col.pg_type),
                                        |d| crate::pgtypes::user_type_catalog_name(d).to_string()
                                    )
                                )))
                            }
                        },
                        None => None,
                    },
                    _ => None,
                };
                // Anything else is decided by the operand's static type when
                // the statement runs (`collation_for_type`): NULL for an
                // untyped literal, "C" for `name`, "default" for other text,
                // 42804 for a type that takes no collation. A collation known
                // here rides as a marked string. Either way the call keeps its
                // name, so the column is still `pg_collation_for`.
                let hidden_arg = match rendered {
                    Some(name) => pg_query::protobuf::Node {
                        node: Some(N::AConst(pg_query::protobuf::AConst {
                            isnull: false,
                            location: -1,
                            val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                                sval: format!("\u{1f}{name}"),
                            })),
                        })),
                    },
                    None => {
                        let typeof_arg = pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                                funcname: vec![string_node("pg_typeof")],
                                args: vec![arg.clone()],
                                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall
                                    as i32,
                                location: -1,
                                ..Default::default()
                            }))),
                        };
                        pg_query::protobuf::Node {
                            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                                arg: Some(Box::new(typeof_arg)),
                                type_name: Some(type_name_node("text")),
                                location: -1,
                            }))),
                        }
                    }
                };
                *node = pg_query::protobuf::Node {
                    node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                        funcname: vec![
                            string_node(crate::COLLATION_FOR_SCHEMA),
                            string_node("pg_collation_for"),
                        ],
                        args: vec![hidden_arg],
                        funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                        location: f.location,
                        ..Default::default()
                    }))),
                };
                self.changed = true;
                return Ok(());
            }
        }
        // `hashtext` / `hashbpchar` (and their extended forms) take the
        // call's input collation and hash ICU's sort key under a
        // nondeterministic one (`PG_GET_COLLATION`).
        if let Some(N::FuncCall(f)) = node.node.as_ref() {
            if let Some(rewritten) = self.collated_hash(f) {
                *node = rewritten;
                self.changed = true;
                return Ok(());
            }
        }
        // citext's own string functions: case-insensitive matching.
        if let Some(N::FuncCall(f)) = node.node.as_ref() {
            if let Some(rewritten) = self.citext_function(f) {
                *node = rewritten;
                self.changed = true;
                return self.expr(node);
            }
        }
        // `array_larger(a, b)` / `array_smaller(a, b)` of `oidvector[]`s:
        // `array_cmp` over `btoidvectorcmp`, strict, and the second argument
        // on a tie, as PostgreSQL's (RP-611).
        if let Some(N::FuncCall(f)) = node.node.as_ref() {
            let name = func_name(f);
            if let (Some(which @ ("array_larger" | "array_smaller")), [a, b], None) =
                (name.as_deref(), f.args.as_slice(), f.over.as_ref())
            {
                if self.oidvec_arr_of(a) || self.oidvec_arr_of(b) {
                    let (ka, kb) = (
                        self.oidvec_arr_side(a, "oidvector[]"),
                        self.oidvec_arr_side(b, "oidvector[]"),
                    );
                    let (first, second) = if which == "array_larger" {
                        (">", "<=")
                    } else {
                        ("<", ">=")
                    };
                    let when =
                        |op: &str, result: pg_query::protobuf::Node| pg_query::protobuf::Node {
                            node: Some(N::CaseWhen(Box::new(pg_query::protobuf::CaseWhen {
                                expr: Some(Box::new(op_expr(op, ka.clone(), kb.clone()))),
                                result: Some(Box::new(result)),
                                location: -1,
                                ..Default::default()
                            }))),
                        };
                    let case = pg_query::protobuf::Node {
                        node: Some(N::CaseExpr(Box::new(pg_query::protobuf::CaseExpr {
                            args: vec![when(first, ka.clone()), when(second, kb.clone())],
                            location: -1,
                            ..Default::default()
                        }))),
                    };
                    *node = Self::net_value(case, "oidvector[]");
                    self.changed = true;
                    return Ok(());
                }
            }
        }
        // `min(e)` / `max(e)`: the extreme POSITION, mapped back.
        if let Some(N::FuncCall(f)) = node.node.as_ref() {
            let name = func_name(f);
            // Over a column of no collation, `text_larger` / `text_smaller`
            // fail when they first compare two values: an aggregate (or a
            // window frame) of fewer than two non-NULL inputs answers
            // (RP-803).
            if let (Some("min" | "max"), [arg]) = (name.as_deref(), f.args.as_slice()) {
                if self.indeterminate(arg) {
                    *node = Self::indeterminate_extreme(f, arg);
                    self.changed = true;
                    return Ok(());
                }
            }
            // A windowed `min` / `max` over a network value picks by
            // `network_cmp` as the plain aggregate does: the window function
            // over the key, its ORDER BY keyed too, read back as the
            // overload's type (RP-754).
            // Under a locale collation it picks by the collation's order
            // (`text_larger` / `text_smaller` compare by the input's
            // collation), and over an enum by its labels' positions, again
            // as the plain aggregate does (RP-763).
            if let (Some("min" | "max"), [arg], Some(_)) =
                (name.as_deref(), f.args.as_slice(), f.over.as_ref())
            {
                let windowed = |this: &mut Self, key: pg_query::protobuf::Node| {
                    let mut agg = (**f).clone();
                    agg.args = vec![key];
                    if let Some(w) = agg.over.as_deref_mut() {
                        this.window(w)?;
                    }
                    Ok::<_, Error>(pg_query::protobuf::Node {
                        node: Some(N::FuncCall(Box::new(agg))),
                    })
                };
                if let Some(ty) = self.net_of(arg) {
                    let call = windowed(self, Self::net_key(arg.clone()))?;
                    *node = Self::net_value(call, &crate::min_max_result_type(&ty));
                    self.changed = true;
                    return Ok(());
                }
                if let Some((collation, _)) = self.coll_of(arg) {
                    if crate::collation::orders_by_comparator(&collation) {
                        let which = name.as_deref().unwrap_or_default().to_string();
                        let (f, arg) = ((**f).clone(), arg.clone());
                        *node = self.coll_extreme_agg(&f, &which, &arg, &collation)?;
                        self.changed = true;
                        return Ok(());
                    }
                    let call = windowed(self, Self::coll_keyv(arg, &collation))?;
                    *node = Self::typed_value(Self::coll_value(call), &collation);
                    self.changed = true;
                    return Ok(());
                }
                if let Some((ty, labels)) = self.enum_of(arg) {
                    let call = windowed(self, Self::ord(arg.clone(), &labels))?;
                    *node = Self::label_of(call, &ty, &labels);
                    self.changed = true;
                    return Ok(());
                }
            }
            if matches!(name.as_deref(), Some("min" | "max")) && f.over.is_none() {
                if let [arg] = f.args.as_slice() {
                    if let Some((collation, _)) = self.coll_of(arg) {
                        if crate::collation::orders_by_comparator(&collation) {
                            let which = name.as_deref().unwrap_or_default().to_string();
                            let (f, arg) = ((**f).clone(), arg.clone());
                            *node = self.coll_extreme_agg(&f, &which, &arg, &collation)?;
                            self.changed = true;
                            return Ok(());
                        }
                        let mut agg = (**f).clone();
                        agg.args = vec![Self::coll_keyv(arg, &collation)];
                        let call = pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(agg))),
                        };
                        *node = Self::typed_value(Self::coll_value(call), &collation);
                        self.changed = true;
                        return Ok(());
                    }
                    // `max` / `min` of an `oidvector[]`: `array_larger` /
                    // `array_smaller`, by `array_cmp` over `btoidvectorcmp`
                    // (RP-611).
                    if self.oidvec_arr_of(arg) {
                        let mut agg = (**f).clone();
                        agg.args = vec![Self::range_key(arg.clone(), "oidvector[]")];
                        let call = pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(agg))),
                        };
                        *node = Self::net_value(call, "oidvector[]");
                        self.changed = true;
                        return Ok(());
                    }
                    if let Some(ty) = self.net_of(arg) {
                        let mut agg = (**f).clone();
                        agg.args = vec![Self::net_key(arg.clone())];
                        let call = pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(agg))),
                        };
                        // Read back as the overload's type: `max(cidr)` is
                        // `max(inet)`, its input coerced, so an `inet`
                        // (15.19, RP-706).
                        *node = Self::net_value(call, &crate::min_max_result_type(&ty));
                        self.changed = true;
                        return Ok(());
                    }
                    if let Some((ty, labels)) = self.enum_of(arg) {
                        let mut agg = (**f).clone();
                        agg.args = vec![Self::ord(arg.clone(), &labels)];
                        let call = pg_query::protobuf::Node {
                            node: Some(N::FuncCall(Box::new(agg))),
                        };
                        *node = Self::label_of(call, &ty, &labels);
                        self.changed = true;
                        return Ok(());
                    }
                }
            }
        }
        // `greatest(max(e), min(e))`: the aggregates first, so that each is
        // typed as what it picks from.
        if let Some(N::MinMaxExpr(m)) = node.node.as_mut() {
            for a in &mut m.args {
                if matches!(a.node, Some(N::FuncCall(_))) {
                    self.expr(a)?;
                }
            }
        }
        if let Some(N::MinMaxExpr(m)) = node.node.as_ref() {
            let args: Vec<&pg_query::protobuf::Node> = m.args.iter().collect();
            if let Some(collation) = self.coll_between(&args)? {
                if crate::collation::orders_by_comparator(&collation) {
                    // GREATEST / LEAST by the comparator (RP-2116).
                    let which = if m.op == pg_query::protobuf::MinMaxOp::IsGreatest as i32 {
                        "max"
                    } else {
                        "min"
                    };
                    let elements = m
                        .args
                        .iter()
                        .map(|a| match a.node.as_ref() {
                            Some(N::CollateClause(cc)) => {
                                Self::cast_to(cc.arg.as_deref().unwrap_or(a), "text")
                            }
                            _ => Self::cast_to(a, "text"),
                        })
                        .collect();
                    let values = pg_query::protobuf::Node {
                        node: Some(N::AArrayExpr(pg_query::protobuf::AArrayExpr {
                            elements,
                            location: -1,
                        })),
                    };
                    *node = Self::coll_extreme(which, values, &collation);
                    self.changed = true;
                    return Ok(());
                }
                let mut mm = (**m).clone();
                mm.args = m
                    .args
                    .iter()
                    .map(|a| Self::coll_keyv(a, &collation))
                    .collect();
                let inner = pg_query::protobuf::Node {
                    node: Some(N::MinMaxExpr(Box::new(mm))),
                };
                *node = Self::typed_value(Self::coll_value(inner), &collation);
                self.changed = true;
                return Ok(());
            }
            // `greatest` / `least` over `oidvector`s pick by
            // `btoidvectorcmp` (the type's default B-tree opclass), and read
            // the value back from the key's tail. `max` / `min` are
            // `array_larger` / `array_smaller` over `anyarray`, an array's
            // order, so they are left alone (RP-603).
            // Over `oidvector[]`s, by `array_cmp` over `btoidvectorcmp`
            // (RP-611).
            if m.args.iter().any(|a| self.oidvec_arr_of(a)) {
                let mut mm = (**m).clone();
                mm.args = m
                    .args
                    .iter()
                    .map(|a| self.oidvec_arr_side(a, "oidvector[]"))
                    .collect();
                let inner = pg_query::protobuf::Node {
                    node: Some(N::MinMaxExpr(Box::new(mm))),
                };
                *node = Self::net_value(inner, "oidvector[]");
                self.changed = true;
                return Ok(());
            }
            if m.args.iter().any(|a| self.oidvec_of(a)) {
                let mut mm = (**m).clone();
                mm.args = m.args.iter().map(|a| self.oidvec_side(a)).collect();
                let inner = pg_query::protobuf::Node {
                    node: Some(N::MinMaxExpr(Box::new(mm))),
                };
                *node = Self::net_value(inner, "oidvector");
                self.changed = true;
                return Ok(());
            }
            if let Some(ty) = m.args.iter().find_map(|a| self.net_of(a)) {
                let mut mm = (**m).clone();
                mm.args = m.args.iter().map(|a| self.net_side(a, &ty)).collect();
                let inner = pg_query::protobuf::Node {
                    node: Some(N::MinMaxExpr(Box::new(mm))),
                };
                *node = Self::net_value(inner, &ty);
                self.changed = true;
                return Ok(());
            }
            if let Some((ty, labels)) = m.args.iter().find_map(|a| self.enum_of(a)) {
                let mut mm = (**m).clone();
                mm.args = m
                    .args
                    .iter()
                    .map(|a| self.side(a, &ty, &labels))
                    .collect::<Result<Vec<_>>>()?;
                let inner = pg_query::protobuf::Node {
                    node: Some(N::MinMaxExpr(Box::new(mm))),
                };
                *node = Self::label_of(inner, &ty, &labels);
                self.changed = true;
                return Ok(());
            }
        }
        // Window and aggregate ORDER BYs inside the expression.
        if let Some(N::FuncCall(f)) = node.node.as_mut() {
            for o in &mut f.agg_order {
                self.sort_by(o)?;
            }
            if let Some(w) = f.over.as_deref_mut() {
                self.window(w)?;
            }
        }
        // Then the children.
        let mut kids: Vec<&mut pg_query::protobuf::Node> = Vec::new();
        match node.node.as_mut() {
            Some(N::AExpr(e)) => {
                kids.extend(e.lexpr.as_deref_mut());
                kids.extend(e.rexpr.as_deref_mut());
            }
            Some(N::BoolExpr(b)) => kids.extend(b.args.iter_mut()),
            Some(N::FuncCall(f)) => {
                kids.extend(f.args.iter_mut());
                kids.extend(f.agg_filter.as_deref_mut());
            }
            Some(N::TypeCast(t)) => kids.extend(t.arg.as_deref_mut()),
            Some(N::NullTest(t)) => kids.extend(t.arg.as_deref_mut()),
            Some(N::BooleanTest(t)) => kids.extend(t.arg.as_deref_mut()),
            Some(N::NamedArgExpr(a)) => kids.extend(a.arg.as_deref_mut()),
            Some(N::AIndirection(i)) => kids.extend(i.arg.as_deref_mut()),
            Some(N::CoalesceExpr(c)) => kids.extend(c.args.iter_mut()),
            Some(N::MinMaxExpr(m)) => kids.extend(m.args.iter_mut()),
            Some(N::RowExpr(r)) => kids.extend(r.args.iter_mut()),
            Some(N::AArrayExpr(a)) => kids.extend(a.elements.iter_mut()),
            Some(N::CaseExpr(c)) => {
                kids.extend(c.arg.as_deref_mut());
                for w in &mut c.args {
                    if let Some(N::CaseWhen(cw)) = w.node.as_mut() {
                        kids.extend(cw.expr.as_deref_mut());
                        kids.extend(cw.result.as_deref_mut());
                    }
                }
                kids.extend(c.defresult.as_deref_mut());
            }
            Some(N::ResTarget(rt)) => kids.extend(rt.val.as_deref_mut()),
            Some(N::List(l)) => kids.extend(l.items.iter_mut()),
            _ => {}
        }
        for k in kids {
            self.expr(k)?;
        }
        Ok(())
    }
}

/// `a op b`.
fn op_expr(
    op: &str,
    a: pg_query::protobuf::Node,
    b: pg_query::protobuf::Node,
) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
            kind: AExprKind::AexprOp as i32,
            name: vec![pg_query::protobuf::Node {
                node: Some(N::String(pg_query::protobuf::String {
                    sval: op.to_string(),
                })),
            }],
            lexpr: Some(Box::new(a)),
            rexpr: Some(Box::new(b)),
            location: -1,
        }))),
    }
}

/// `key >= lo AND key <= hi`, or `key < lo OR key > hi` for NOT BETWEEN.
fn between_as_comparisons(
    key: pg_query::protobuf::Node,
    lo: pg_query::protobuf::Node,
    hi: pg_query::protobuf::Node,
    negated: bool,
) -> pg_query::protobuf::Node {
    let cmp = op_expr;
    let (a, b) = if negated {
        (cmp("<", key.clone(), lo), cmp(">", key, hi))
    } else {
        (cmp(">=", key.clone(), lo), cmp("<=", key, hi))
    };
    bool_expr(
        if negated {
            BoolExprType::OrExpr
        } else {
            BoolExprType::AndExpr
        },
        vec![a, b],
    )
}

/// `args` joined by `op`.
fn bool_expr(op: BoolExprType, args: Vec<pg_query::protobuf::Node>) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
            xpr: None,
            boolop: op as i32,
            args,
            location: -1,
        }))),
    }
}

fn string_const(v: &str) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: false,
            location: -1,
            val: Some(a_const::Val::Sval(pg_query::protobuf::String {
                sval: v.into(),
            })),
        })),
    }
}

fn int_const(v: i64) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: false,
            location: -1,
            val: Some(a_const::Val::Ival(pg_query::protobuf::Integer {
                ival: v as i32,
            })),
        })),
    }
}

/// The expression of `SELECT <expr>`.
pub(crate) fn parse_expr(sql: &str) -> Option<pg_query::protobuf::Node> {
    let parsed = pg_query::parse(sql).ok()?;
    let stmt = parsed.protobuf.stmts.first()?.stmt.clone()?;
    let Some(N::SelectStmt(sel)) = stmt.node else {
        return None;
    };
    match sel.target_list.first()?.node.clone()? {
        N::ResTarget(rt) => rt.val.map(|v| *v),
        _ => None,
    }
}

/// Replace the grouped columns inside `node` (outside aggregates) with
/// their group's value.
fn nested(
    node: &mut pg_query::protobuf::Node,
    grouped: &[(pg_query::protobuf::Node, String)],
    first: &dyn Fn(&pg_query::protobuf::Node) -> pg_query::protobuf::Node,
) {
    if let Some((col, _)) = grouped
        .iter()
        .find(|(g, _)| crate::same_expression(g, node))
    {
        *node = first(col);
        return;
    }
    match node.node.as_mut() {
        Some(N::TypeCast(tc)) => {
            if let Some(a) = tc.arg.as_deref_mut() {
                nested(a, grouped, first);
            }
        }
        Some(N::AExpr(e)) => {
            for side in [e.lexpr.as_deref_mut(), e.rexpr.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                nested(side, grouped, first);
            }
        }
        Some(N::FuncCall(f)) if !crate::is_aggregate_call(f) && f.over.is_none() => {
            for a in &mut f.args {
                nested(a, grouped, first);
            }
        }
        _ => {}
    }
}

/// A `*`'s columns over one FROM item, each with the reference that reads it
/// (`expandNSItemAttrs`): a join's merged columns first, then the left side's
/// and the right side's. `None` for an item `defs` lacks or a join with a
/// name of its own.
fn starred_columns(
    item: &pg_query::protobuf::Node,
    defs: &[(String, TableDef)],
) -> Option<Vec<(String, pg_query::protobuf::Node)>> {
    use pg_query::protobuf::JoinType;
    let named = |alias: Option<&pg_query::protobuf::Alias>| alias.map(|a| a.aliasname.clone());
    match item.node.as_ref()? {
        N::RangeVar(rv) => relation_columns(
            &named(rv.alias.as_ref()).unwrap_or_else(|| rv.relname.clone()),
            defs,
        ),
        N::RangeSubselect(rs) => relation_columns(&named(rs.alias.as_ref())?, defs),
        N::JoinExpr(j) if j.alias.is_none() => {
            let left = starred_columns(j.larg.as_deref()?, defs)?;
            let right = starred_columns(j.rarg.as_deref()?, defs)?;
            let has = |side: &[(String, pg_query::protobuf::Node)], name: &str| {
                side.iter().any(|(n, _)| n == name)
            };
            let merged: Vec<String> = if j.is_natural {
                left.iter()
                    .filter(|(n, _)| has(&right, n))
                    .map(|(n, _)| n.clone())
                    .collect()
            } else {
                j.using_clause
                    .iter()
                    .filter_map(|n| match n.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.clone()),
                        _ => None,
                    })
                    .collect()
            };
            // The left side's column, where the join keeps every left row.
            let of_left = matches!(
                JoinType::try_from(j.jointype),
                Ok(JoinType::JoinInner | JoinType::JoinLeft)
            );
            let mut out = Vec::new();
            for name in &merged {
                let (_, column) = left.iter().find(|(n, _)| n == name)?;
                let column = if of_left {
                    column.clone()
                } else {
                    reference(&[name])
                };
                out.push((name.clone(), column));
            }
            out.extend(
                left.into_iter()
                    .chain(right)
                    .filter(|(n, _)| !merged.contains(n)),
            );
            Some(out)
        }
        _ => None,
    }
}

/// The columns of the FROM item called `name`, each with its reference.
fn relation_columns(
    name: &str,
    defs: &[(String, TableDef)],
) -> Option<Vec<(String, pg_query::protobuf::Node)>> {
    let (_, def) = defs.iter().find(|(n, _)| n == name)?;
    Some(
        def.columns
            .iter()
            .map(|c| (c.name.clone(), reference(&[name, &c.name])))
            .collect(),
    )
}

fn reference(parts: &[&str]) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields: parts
                .iter()
                .map(|v| pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: v.to_string(),
                    })),
                })
                .collect(),
            location: -1,
        })),
    }
}

/// The expression at each output position, a `*` or an `x.*` standing for its
/// relation's columns. It ends at a star whose columns are not told.
fn target_positions(
    s: &pg_query::protobuf::SelectStmt,
    defs: &[(String, TableDef)],
) -> Vec<pg_query::protobuf::Node> {
    let mut out = Vec::new();
    for t in &s.target_list {
        let Some(val) = (match t.node.as_ref() {
            Some(N::ResTarget(rt)) => rt.val.as_deref(),
            _ => None,
        }) else {
            break;
        };
        if !crate::optype::is_star(val) {
            out.push(val.clone());
            continue;
        }
        let starred = match val.node.as_ref() {
            Some(N::ColumnRef(c)) => match c.fields.as_slice() {
                [_] => s
                    .from_clause
                    .iter()
                    .map(|f| starred_columns(f, defs))
                    .collect::<Option<Vec<_>>>()
                    .map(|items| items.concat()),
                [q, _] => match q.node.as_ref() {
                    Some(N::String(q)) => relation_columns(&q.sval, defs),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        };
        let Some(starred) = starred else {
            break;
        };
        out.extend(starred.into_iter().map(|(_, n)| n));
    }
    out
}

/// Rewrite a SELECT so its enum ordering is the declaration's; `None` when
/// it has nothing enum-ordered in it.
pub(crate) fn rewrite(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<Option<pg_query::protobuf::SelectStmt>> {
    // A CTE is a derived relation too, and shadows a table of its name.
    let ctes = with_scope(s.with_clause.as_ref(), lookup);
    let with_ctes = |name: &str| {
        ctes.iter()
            .find(|(n, _)| n == name)
            .map(|(_, d)| d.clone())
            .or_else(|| lookup(name))
    };
    let mut defs = Vec::new();
    scope(&s.from_clause, &with_ctes, &mut defs);
    if over_plain_values(s, &defs) {
        return Ok(None);
    }
    let mut out = s.clone();
    let mut r = Rewriter {
        scope: &defs,
        changed: false,
        collate_locations: std::cell::RefCell::new(Vec::new()),
        derived: std::cell::RefCell::new(Vec::new()),
        in_qual: std::cell::Cell::new(false),
        stored_expression: false,
    };
    // `ORDER BY <position>` / `ORDER BY <output name>` naming a plain enum
    // column: the sort is over the target's expression.
    let targets: Vec<(String, pg_query::protobuf::Node)> = out
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => Some((rt.name.clone(), rt.val.as_deref()?.clone())),
            _ => None,
        })
        .collect();
    let positions = target_positions(&out, &defs);
    for item in &mut out.sort_clause {
        let Some(N::SortBy(sb)) = item.node.as_mut() else {
            continue;
        };
        let target = match sb.node.as_deref().and_then(|n| n.node.as_ref()) {
            Some(N::AConst(c)) => match c.val.as_ref() {
                Some(a_const::Val::Ival(i)) => usize::try_from(i.ival)
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| positions.get(i))
                    .cloned(),
                _ => None,
            },
            // An output column's name, before any input column's: its
            // explicit alias, or the name a cast of a column keeps
            // (`x::text` is `x`).
            Some(N::ColumnRef(c)) if c.fields.len() == 1 => {
                let name = column_ref_name(c).unwrap_or_default();
                let implicit = |v: &pg_query::protobuf::Node| match v.node.as_ref() {
                    Some(N::TypeCast(tc)) => cast_chain_over_column(tc)
                        .ok()
                        .is_some_and(|(col, _)| col == name),
                    _ => false,
                };
                targets
                    .iter()
                    .find(|(n, _)| *n == name)
                    .or_else(|| targets.iter().find(|(n, v)| n.is_empty() && implicit(v)))
                    .map(|(_, v)| v.clone())
            }
            _ => None,
        };
        if let Some(t) = target {
            // An enum target is sorted by position (below); a non-enum one
            // named like an enum column is sorted as itself. A window call
            // is computed in the select list only, so a target holding one
            // whose own value needs no key stays named by position: copied
            // here, `(max(x) over (order by x))::text` was a second window
            // call the sort could not run (RP-754).
            let windowed = || {
                crate::expr_any(
                    &t,
                    &|n| matches!(n.node.as_ref(), Some(N::FuncCall(f)) if f.over.is_some()),
                )
            };
            // A computed value holding a window call is the sort's too only
            // by position.
            if !values_of(&t).is_empty() && windowed()
                || matches!(t.node.as_ref(), Some(N::AConst(_)))
            {
                continue;
            }
            if r.enum_of(&t).is_some()
                || r.net_of(&t).is_some()
                || r.oidvec_of(&t)
                || r.oidvec_arr_of(&t)
                || r.coll_of(&t).is_some()
                || r.indeterminate(&t)
                || (!matches!(t.node.as_ref(), Some(N::ColumnRef(_))) && !windowed())
            {
                sb.node = Some(Box::new(t));
            }
        }
    }
    // A computed key is the expression the select list has: both are
    // rewritten (`group by m < 'happy'`).
    fn computed_keys(g: &mut pg_query::protobuf::Node, r: &mut Rewriter) -> Result<()> {
        match g.node.as_mut() {
            Some(N::GroupingSet(set)) => {
                for g in &mut set.content {
                    computed_keys(g, r)?;
                }
                Ok(())
            }
            None | Some(N::ColumnRef(_) | N::AConst(_)) => Ok(()),
            Some(_) => r.expr(g),
        }
    }
    for g in &mut out.group_clause {
        computed_keys(g, &mut r)?;
    }
    // `GROUP BY` a column of a NONDETERMINISTIC collation groups what the
    // collation calls equal: by its key, answering the group's FIRST value in
    // input order (PostgreSQL's hash aggregate keeps the row that opened the
    // group), which still orders by the collation.
    let mut grouped: Vec<(pg_query::protobuf::Node, String)> = Vec::new();
    for g in &mut out.group_clause {
        // A column of no collation fails as each row is hashed (`hashtext`'s
        // `check_collation_set`) (RP-820); the select list reads the
        // group's value, as over a nondeterministic collation.
        if r.indeterminate(g) {
            grouped.push((g.clone(), crate::collation::INDETERMINATE.to_string()));
            *g = Rewriter::coll_key(g, crate::collation::INDETERMINATE_HASH);
            r.changed = true;
            continue;
        }
        if let Some((c, _)) = r.coll_of(g) {
            if !crate::collation::resolve(&c)?.deterministic() {
                grouped.push((g.clone(), c.clone()));
                *g = Rewriter::coll_key(g, &c);
                r.changed = true;
            }
        }
    }
    if !grouped.is_empty() {
        let fcall = |name: &str, args: Vec<pg_query::protobuf::Node>| pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
                funcname: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String { sval: name.into() })),
                }],
                args,
                funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
                location: -1,
                ..Default::default()
            }))),
        };
        // `(array_agg(col))[1]`: array_agg keeps input order.
        let first_of_group = |col: &pg_query::protobuf::Node| pg_query::protobuf::Node {
            node: Some(N::AIndirection(Box::new(
                pg_query::protobuf::AIndirection {
                    arg: Some(Box::new(fcall(
                        "array_agg",
                        vec![match col.node.as_ref() {
                            Some(N::CollateClause(cc)) => {
                                cc.arg.as_deref().cloned().unwrap_or_else(|| col.clone())
                            }
                            _ => col.clone(),
                        }],
                    ))),
                    indirection: vec![pg_query::protobuf::Node {
                        node: Some(N::AIndices(Box::new(pg_query::protobuf::AIndices {
                            is_slice: false,
                            lidx: None,
                            uidx: Some(Box::new(pg_query::protobuf::Node {
                                node: Some(N::AConst(pg_query::protobuf::AConst {
                                    val: Some(a_const::Val::Ival(pg_query::protobuf::Integer {
                                        ival: 1,
                                    })),
                                    ..Default::default()
                                })),
                            })),
                        }))),
                    }],
                },
            ))),
        };
        for t in &mut out.target_list {
            let Some(N::ResTarget(rt)) = t.node.as_mut() else {
                continue;
            };
            let Some(v) = rt.val.as_deref() else {
                continue;
            };
            if let Some((col, c)) = grouped.iter().find(|(g, _)| crate::same_expression(g, v)) {
                if rt.name.is_empty() {
                    if let Some(N::ColumnRef(cr)) = col.node.as_ref() {
                        rt.name = column_ref_name(cr).unwrap_or_default();
                    }
                }
                let value = first_of_group(col);
                r.derived.borrow_mut().push((value.clone(), c.clone()));
                rt.val = Some(Box::new(value));
            } else if let Some(v) = rt.val.as_deref_mut() {
                // The grouped column INSIDE an expression (`lower(x::text)`)
                // reads the group's value too; an aggregate's argument
                // still reads the rows.
                nested(v, &grouped, &first_of_group);
            }
        }
        // A sort term naming the grouped column orders by the group's key.
        for item in &mut out.sort_clause {
            let Some(N::SortBy(sb)) = item.node.as_mut() else {
                continue;
            };
            let Some(key) = sb.node.as_deref() else {
                continue;
            };
            if let Some((col, c)) = grouped.iter().find(|(g, _)| crate::same_expression(g, key)) {
                // By the group's collation key, which every member shares.
                sb.node = Some(Box::new(fcall("min", vec![Rewriter::coll_key(col, c)])));
            } else if let Some(k) = sb.node.as_deref_mut() {
                nested(k, &grouped, &first_of_group);
            }
        }
    }
    // `SELECT DISTINCT` over a NONDETERMINISTIC collation: rows are the same
    // when the collation says so, so it is DISTINCT ON their keys.
    if matches!(out.distinct_clause.as_slice(), [d] if d.node.is_none()) {
        let mut keys = Vec::new();
        let mut any = false;
        for t in &out.target_list {
            let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                keys.clear();
                break;
            };
            let Some(v) = rt.val.as_deref() else {
                keys.clear();
                break;
            };
            // A column of no collation fails as rows are compared (RP-820).
            if r.indeterminate(v) {
                any = true;
                keys.push(Rewriter::coll_key(v, crate::collation::INDETERMINATE));
                continue;
            }
            match r.coll_of(v) {
                Some((c, _)) if !crate::collation::resolve(&c)?.deterministic() => {
                    any = true;
                    keys.push(Rewriter::coll_key(v, &c));
                }
                _ => keys.push(v.clone()),
            }
        }
        if any && keys.len() == out.target_list.len() {
            out.distinct_clause = keys;
            r.changed = true;
        }
    }
    // `count(DISTINCT x)` over a NONDETERMINISTIC collation counts what the
    // collation calls distinct: the distinct KEYS.
    for n in out
        .target_list
        .iter_mut()
        .chain(out.having_clause.as_deref_mut())
    {
        let mut failed = None;
        crate::walk_expr(n, &mut |node| {
            let Some(N::FuncCall(f)) = node.node.as_mut() else {
                return Ok(());
            };
            if !f.agg_distinct || crate::func_name(f).as_deref() != Some("count") {
                return Ok(());
            }
            if let [arg] = f.args.as_mut_slice() {
                // Over a column of no collation it fails as values are
                // compared (RP-820).
                if r.indeterminate(arg) {
                    *arg = Rewriter::coll_key(arg, crate::collation::INDETERMINATE);
                    r.changed = true;
                    return Ok(());
                }
                if let Some((c, _)) = r.coll_of(arg) {
                    match crate::collation::resolve(&c) {
                        Ok(res) if !res.deterministic() => {
                            *arg = Rewriter::coll_key(arg, &c);
                            r.changed = true;
                        }
                        Ok(_) => {}
                        Err(e) => failed = Some(e),
                    }
                }
            }
            Ok(())
        })?;
        if let Some(e) = failed {
            return Err(e);
        }
    }
    for item in &mut out.sort_clause {
        r.sort_by(item)?;
    }
    // A JOIN's ON condition compares like a WHERE.
    fn join_quals(node: &mut pg_query::protobuf::Node, r: &mut Rewriter) -> Result<()> {
        if let Some(N::JoinExpr(j)) = node.node.as_mut() {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                join_quals(side, r)?;
            }
            if let Some(q) = j.quals.as_deref_mut() {
                r.expr(q)?;
            }
        }
        Ok(())
    }
    // A function in FROM (`regexp_split_to_table(x::citext, ...)`) is an
    // expression like any other: `functions` holds `[call, column list]`.
    fn range_functions(node: &mut pg_query::protobuf::Node, r: &mut Rewriter) -> Result<()> {
        match node.node.as_mut() {
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                    .into_iter()
                    .flatten()
                {
                    range_functions(side, r)?;
                }
            }
            Some(N::RangeFunction(rf)) => {
                for f in &mut rf.functions {
                    if let Some(N::List(l)) = f.node.as_mut() {
                        if let Some(call) = l.items.first_mut() {
                            r.expr(call)?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    for item in &mut out.from_clause {
        join_quals(item, &mut r)?;
        range_functions(item, &mut r)?;
    }
    for t in &mut out.target_list {
        r.expr(t)?;
    }
    for n in out
        .where_clause
        .as_deref_mut()
        .into_iter()
        .chain(out.having_clause.as_deref_mut())
    {
        r.in_qual.set(true);
        let done = r.expr(n);
        r.in_qual.set(false);
        done?;
    }
    for w in &mut out.window_clause {
        if let Some(N::WindowDef(def)) = w.node.as_mut() {
            r.window(def)?;
        }
    }
    Ok(r.changed.then_some(out))
}

/// The comparison rewrite over an UPDATE / DELETE: its WHERE against the
/// target relation (and a DELETE's USING / an UPDATE's FROM). `true` when
/// anything changed.
pub(crate) fn rewrite_dml(
    node: &mut pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<bool> {
    let (relation, extra, where_clause) = match node.node.as_mut() {
        Some(N::UpdateStmt(u)) => (
            u.relation.clone(),
            u.from_clause.clone(),
            u.where_clause.as_deref_mut(),
        ),
        Some(N::DeleteStmt(d)) => (
            d.relation.clone(),
            d.using_clause.clone(),
            d.where_clause.as_deref_mut(),
        ),
        _ => return Ok(false),
    };
    let Some(where_clause) = where_clause else {
        return Ok(false);
    };
    let mut items: Vec<pg_query::protobuf::Node> = relation
        .map(|rv| pg_query::protobuf::Node {
            node: Some(N::RangeVar(rv)),
        })
        .into_iter()
        .collect();
    items.extend(extra);
    let mut defs = Vec::new();
    scope(&items, lookup, &mut defs);
    let mut r = Rewriter {
        scope: &defs,
        changed: false,
        collate_locations: std::cell::RefCell::new(Vec::new()),
        derived: std::cell::RefCell::new(Vec::new()),
        in_qual: std::cell::Cell::new(false),
        stored_expression: false,
    };
    r.in_qual.set(true);
    r.expr(where_clause)?;
    Ok(r.changed)
}

/// `ORDER BY v COLLATE "C"` (or a select-list target of that shape) over a
/// column of a type that takes no collation: PostgreSQL's 42804 is a
/// parse-analysis error, raised whether or not a row is read -- it was
/// raised here only when a row was sorted, so the same statement over an
/// empty table answered. Only a stored table's column is typed here (a
/// derived relation's columns are not known yet), and only a type known to
/// take no collation is refused.
pub(crate) fn check_collate_operands(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<()> {
    // A number or a boolean written in place, whatever the FROM: `ORDER BY
    // 2 COLLATE "C"` is the integer 2 under a collation, not the second
    // output column (measured on 15.20).
    for e in s
        .sort_clause
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::SortBy(sb)) => sb.node.as_deref(),
            _ => None,
        })
        .chain(s.target_list.iter().filter_map(|n| match n.node.as_ref() {
            Some(N::ResTarget(rt)) => rt.val.as_deref(),
            _ => None,
        }))
    {
        let Some(N::CollateClause(cc)) = e.node.as_ref() else {
            continue;
        };
        let Some(Some(N::AConst(k))) = cc.arg.as_deref().map(|a| a.node.as_ref()) else {
            continue;
        };
        let ty = match k.val.as_ref() {
            Some(a_const::Val::Ival(_)) => "integer",
            // `make_const`: digits past int4 are a bigint while they fit
            // one, and a numeric otherwise.
            Some(a_const::Val::Fval(f)) if f.fval.parse::<i64>().is_ok() => "bigint",
            Some(a_const::Val::Fval(_)) => "numeric",
            Some(a_const::Val::Boolval(_)) => "boolean",
            _ => continue,
        };
        set_error_location(cc.location);
        return Err(Error::DatatypeMismatch(format!(
            "collations are not supported by type {ty}"
        )));
    }
    let ctes: Vec<String> = s
        .with_clause
        .iter()
        .flat_map(|w| &w.ctes)
        .filter_map(|c| match c.node.as_ref() {
            Some(N::CommonTableExpr(cte)) => Some(cte.ctename.clone()),
            _ => None,
        })
        .collect();
    let tables_only = |name: &str| {
        if ctes.iter().any(|c| c == name) {
            None
        } else {
            lookup(name)
        }
    };
    let mut defs = Vec::new();
    for item in &s.from_clause {
        if matches!(item.node.as_ref(), Some(N::RangeVar(_) | N::JoinExpr(_))) {
            scope(std::slice::from_ref(item), &tables_only, &mut defs);
        }
    }
    if defs.is_empty() {
        return Ok(());
    }
    let r = Rewriter {
        scope: &defs,
        changed: false,
        collate_locations: std::cell::RefCell::new(Vec::new()),
        derived: std::cell::RefCell::new(Vec::new()),
        in_qual: std::cell::Cell::new(false),
        stored_expression: false,
    };
    let exprs = s
        .sort_clause
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::SortBy(sb)) => sb.node.as_deref(),
            _ => None,
        })
        .chain(s.target_list.iter().filter_map(|n| match n.node.as_ref() {
            Some(N::ResTarget(rt)) => rt.val.as_deref(),
            _ => None,
        }));
    for e in exprs {
        let Some(N::CollateClause(cc)) = e.node.as_ref() else {
            continue;
        };
        let Some(Some(N::ColumnRef(c))) = cc.arg.as_deref().map(|a| a.node.as_ref()) else {
            continue;
        };
        let Some(col) = r.column_of(c) else {
            continue;
        };
        if takes_no_collation(&col.pg_type) {
            set_error_location(cc.location);
            return Err(Error::DatatypeMismatch(format!(
                "collations are not supported by type {}",
                crate::display_type(&col.pg_type)
            )));
        }
    }
    Ok(())
}

/// A built-in type known to take no collation (anything else -- a string
/// type, a domain, an unfamiliar spelling -- is left to the executor).
fn takes_no_collation(ty: &str) -> bool {
    let base = ty.trim_end_matches("[]");
    matches!(
        base,
        "int2"
            | "int4"
            | "int8"
            | "smallint"
            | "integer"
            | "bigint"
            | "numeric"
            | "float4"
            | "float8"
            | "real"
            | "double precision"
            | "bool"
            | "boolean"
            | "date"
            | "timestamp"
            | "timestamptz"
            | "time"
            | "timetz"
            | "interval"
            | "bytea"
            | "uuid"
            | "json"
            | "jsonb"
            | "oid"
            | "money"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain(name: &str, base: &str, collation: Option<&str>) -> domains::Domain {
        domains::Domain {
            name: name.to_string(),
            oid: 90796,
            base: base.to_string(),
            typmod: -1,
            not_null: false,
            checks: Vec::new(),
            not_valid: Vec::new(),
            default_sql: None,
            collation: collation.map(str::to_string),
        }
    }

    /// The select list's first expression, which must be a cast.
    fn cast(sql: &str) -> pg_query::protobuf::TypeCast {
        let parsed = pg_query::parse(sql).expect("parses");
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().expect("a statement");
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("{sql}: not a SELECT");
        };
        let Some(N::ResTarget(rt)) = s.target_list[0].node.as_ref() else {
            panic!("{sql}: no target");
        };
        match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
            Some(N::TypeCast(tc)) => (**tc).clone(),
            other => panic!("{sql}: not a cast: {other:?}"),
        }
    }

    /// RP-796: a cast to a domain whose COLLATE named a collation carries
    /// it, implicitly (`assign_collations_walker`'s `CoerceToDomain`), and
    /// so does a domain over it; a cast written over a `COLLATE` keeps the
    /// clause, explicitly, as `coerce_type` pushes the coercion beneath it,
    /// unless the target type takes no collation. Measured on PostgreSQL
    /// 15.19.
    #[test]
    fn a_cast_carries_its_domains_collation_or_the_collate_beneath_it() {
        domains::set_user_domains(vec![
            domain("xu796", "text", Some("und-x-icu")),
            domain("xd796", "xu796", None),
            domain("xn796", "text", None),
            domain("xdef796", "text", Some("default")),
        ]);
        let implicit = |sql: &str| domain_cast_collation(&cast(sql));
        let explicit =
            |sql: &str| cast_collate_clause(&cast(sql)).map(crate::collation::clause_name);
        assert_eq!(implicit("select 'a'::xu796"), Some("und-x-icu".to_string()));
        assert_eq!(implicit("select 'a'::xd796"), Some("und-x-icu".to_string()));
        for sql in [
            "select 'a'::xn796",
            "select 'a'::xdef796",
            "select 'a'::text",
            "select '{a}'::xu796[]",
            "select ('a' collate \"C\")::xu796",
        ] {
            assert_eq!(implicit(sql), None, "{sql}");
        }
        assert_eq!(
            explicit("select ('a' collate \"C\")::xu796"),
            Some("C".to_string())
        );
        assert_eq!(
            explicit("select (('a' collate \"C\")::xu796)::text"),
            Some("C".to_string())
        );
        assert_eq!(explicit("select ('1' collate \"C\")::int4"), None);
        assert_eq!(explicit("select 'a'::xu796"), None);
    }

    /// The collation `derived_def` gives the FROM subquery `s` of `sql`.
    fn derived_collation(sql: &str) -> Option<String> {
        let parsed = pg_query::parse(sql).expect("parses");
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().expect("a statement");
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("{sql}: not a SELECT");
        };
        let mut defs = Vec::new();
        scope(&s.from_clause, &|_| None, &mut defs);
        let (_, def) = defs.iter().find(|(n, _)| n == "s").expect("s in scope");
        def.columns[0]
            .extra
            .get_str("collation")
            .ok()
            .map(str::to_string)
    }

    /// RP-803: a VALUES or set-operation column whose rows' non-default
    /// implicit collations differ has none (`select_common_collation` with
    /// `none_ok`), which a subquery passes through and a set operation's
    /// other leg can settle; the default collation never conflicts.
    /// Measured on PostgreSQL 15.19.
    #[test]
    fn conflicting_implicit_collations_leave_a_derived_column_none() {
        domains::set_user_domains(vec![
            domain("xu803", "text", Some("und-x-icu")),
            domain("xc803", "text", Some("C")),
        ]);
        let none = Some(crate::collation::INDETERMINATE.to_string());
        let v = "(values ('a'::xu803), ('B'::xc803)) s0(v)";
        assert_eq!(
            derived_collation("select * from (values ('a'::xu803), ('B'::xc803)) s(v)"),
            none
        );
        assert_eq!(
            derived_collation("select * from (select 'a'::xu803 union all select 'B'::xc803) s(v)"),
            none
        );
        assert_eq!(
            derived_collation(&format!("select * from (select v from {v}) s")),
            none
        );
        assert_eq!(
            derived_collation(&format!(
                "select * from (select v from {v} union all select 'z'::xu803) s"
            )),
            Some("und-x-icu".to_string())
        );
        assert_eq!(
            derived_collation(&format!(
                "select * from (select v from {v} union all select 'z'::text) s"
            )),
            None
        );
        assert_eq!(
            derived_collation("select * from (values ('a'::xu803), ('B'::text)) s(v)"),
            Some("und-x-icu".to_string())
        );
        assert_eq!(
            derived_collation(
                "select * from (values ('a'::xu803 collate \"C\"), ('B'::xc803)) s(v)"
            ),
            Some("C".to_string())
        );
    }
}
