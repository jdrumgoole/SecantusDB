//! `SS_process_sublinks` for an EXPLAINed SELECT (RP-440): an
//! uncorrelated scalar subquery compared with a column of the one relation
//! the SELECT reads is an InitPlan, run once before the scan, and the qual
//! reads its output parameter: `b = (select 'v3'::text)` is `Filter: (b =
//! $0)` over `InitPlan 1 (returns $0)`.
//!
//! Recognised here: a SELECT over one plain relation whose WHERE's AND
//! conjuncts are each a comparison of a column with such a subquery (a
//! FROM-less one-target SELECT), or of a column with a constant. Anything
//! else is left to the plan as written.

use super::*;
use pg_query::protobuf::{AExprKind, ExplainStmt, SubLink, SubLinkType};

/// One InitPlan the scan's quals read, as EXPLAIN prints and prices it.
#[derive(Debug, Clone, PartialEq)]
pub struct InitPlan {
    /// The scan's stored field the comparison reads.
    pub field: String,
    /// The comparison, the column on its left.
    pub op: colstats::Op,
    /// What the operator PostgreSQL resolves coerces.
    pub coercion: Coercion,
    /// The subquery, planned as EXPLAIN plans it on its own.
    pub plan: Box<Statement>,
}

/// Which operand of a column's comparison with an InitPlan's output is
/// coerced by a function (`make_op`'s `make_fn_arguments`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coercion {
    /// Neither, or one only relabelled (`varchar` as `text`): the clause is
    /// the column's own, with its statistics and its indexes.
    None,
    /// The column: an expression no statistics or plain index is of.
    Column,
    /// The parameter: the column's own clause, its operand cast.
    Param,
    /// Not modelled.
    Unknown,
}

/// The [`Coercion`] of a `column`-typed column compared with a
/// `param`-typed value: none within one type, or a family whose cross-type
/// operators a B-tree takes (`integer_ops`, `float_ops`, `datetime_ops`);
/// of two numeric types PostgreSQL compares in the one that is preferred
/// or that the other casts to implicitly.
pub(crate) fn coercion(column: &str, param: &str) -> Coercion {
    const FAMILIES: [&[i64]; 4] = [
        &[21, 23, 20],
        &[700, 701],
        &[1082, 1114, 1184],
        // `varchar` has no operators of its own: it is relabelled `text`.
        &[25, 1043],
    ];
    const INTEGERS: &[i64] = &[21, 23, 20];
    const NUMERIC: i64 = 1700;
    const FLOAT8: i64 = 701;
    if column == param {
        return Coercion::None;
    }
    let (Some(c), Some(p)) = (pgtypes::oid_of_name(column), pgtypes::oid_of_name(param)) else {
        return Coercion::Unknown;
    };
    if c == p || FAMILIES.iter().any(|f| f.contains(&c) && f.contains(&p)) {
        return Coercion::None;
    }
    match (c, p) {
        (c, NUMERIC | FLOAT8) if INTEGERS.contains(&c) => Coercion::Column,
        (NUMERIC, FLOAT8) => Coercion::Column,
        (NUMERIC | FLOAT8, p) if INTEGERS.contains(&p) => Coercion::Param,
        (FLOAT8, NUMERIC) => Coercion::Param,
        _ => Coercion::Unknown,
    }
}

fn conjuncts<'a>(n: &'a pg_query::protobuf::Node, out: &mut Vec<&'a pg_query::protobuf::Node>) {
    match n.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 => {
            for a in &b.args {
                conjuncts(a, out);
            }
        }
        _ => out.push(n),
    }
}

fn op_of(name: &[pg_query::protobuf::Node]) -> Option<colstats::Op> {
    let [n] = name else { return None };
    let Some(N::String(s)) = n.node.as_ref() else {
        return None;
    };
    Some(match s.sval.as_str() {
        "=" => colstats::Op::Eq,
        "<>" | "!=" => colstats::Op::Ne,
        "<" => colstats::Op::Lt,
        "<=" => colstats::Op::Le,
        ">" => colstats::Op::Gt,
        ">=" => colstats::Op::Ge,
        _ => return None,
    })
}

fn commuted(op: colstats::Op) -> colstats::Op {
    use colstats::Op::*;
    match op {
        Lt => Gt,
        Le => Ge,
        Gt => Lt,
        Ge => Le,
        o => o,
    }
}

fn column<'a>(n: &pg_query::protobuf::Node, def: &'a TableDef, rel: &str) -> Option<&'a Column> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    let parts: Vec<&str> = c
        .fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let col = match parts.as_slice() {
        [col] => *col,
        [r, col] if *r == rel => *col,
        _ => return None,
    };
    def.columns.iter().find(|c| c.name == col)
}

/// A FROM-less one-target SELECT with nothing else: what an InitPlan
/// over a `Result` plans.
fn fromless_scalar(sl: &SubLink) -> bool {
    if SubLinkType::try_from(sl.sub_link_type) != Ok(SubLinkType::ExprSublink) {
        return false;
    }
    match sl.subselect.as_deref().and_then(|n| n.node.as_ref()) {
        Some(N::SelectStmt(s)) => {
            s.from_clause.is_empty()
                && s.where_clause.is_none()
                && s.target_list.len() == 1
                && s.op == pg_query::protobuf::SetOperation::SetopNone as i32
                && s.with_clause.is_none()
                && s.group_clause.is_empty()
                && s.having_clause.is_none()
                && s.values_lists.is_empty()
                && s.limit_count.is_none()
                && s.limit_offset.is_none()
                && s.sort_clause.is_empty()
        }
        _ => false,
    }
}

fn sub(n: &pg_query::protobuf::Node) -> Option<&SubLink> {
    match n.node.as_ref() {
        Some(N::SubLink(sl)) if fromless_scalar(sl) => Some(sl.as_ref()),
        _ => None,
    }
}

fn constant(n: &pg_query::protobuf::Node) -> bool {
    match n.node.as_ref() {
        Some(N::AConst(_)) => true,
        Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(constant),
        _ => false,
    }
}

/// The InitPlans `query`'s WHERE makes, in their order, with the sublinks
/// they replace (for the qual printer); none when it is not that shape.
pub(crate) fn init_plans_of(
    query: &N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Result<(Vec<SubLink>, Vec<InitPlan>)> {
    let none = Ok((Vec::new(), Vec::new()));
    let N::SelectStmt(s) = query else {
        return none;
    };
    let [item] = s.from_clause.as_slice() else {
        return none;
    };
    if let Some(N::JoinExpr(_)) = item.node.as_ref() {
        return on_init_plans(item, lookup, params);
    }
    let Some(N::RangeVar(rv)) = item.node.as_ref() else {
        return none;
    };
    let (Some(w), Some(def)) = (s.where_clause.as_deref(), lookup(&rv.relname)) else {
        return none;
    };
    let rel = rv
        .alias
        .as_ref()
        .map_or(rv.relname.as_str(), |a| a.aliasname.as_str());
    let mut parts = Vec::new();
    conjuncts(w, &mut parts);
    let mut found: Vec<(&SubLink, (String, String), colstats::Op)> = Vec::new();
    for p in parts {
        let Some(N::AExpr(e)) = p.node.as_ref() else {
            return none;
        };
        if e.kind != AExprKind::AexprOp as i32 {
            return none;
        }
        let (Some(op), Some(l), Some(r)) = (op_of(&e.name), e.lexpr.as_deref(), e.rexpr.as_deref())
        else {
            return none;
        };
        if let (Some(c), Some(sl)) = (column(l, &def, rel), sub(r)) {
            found.push((sl, (c.field(), c.pg_type.clone()), op));
        } else if let (Some(sl), Some(c)) = (sub(l), column(r, &def, rel)) {
            found.push((sl, (c.field(), c.pg_type.clone()), commuted(op)));
        } else if !((column(l, &def, rel).is_some() && constant(r))
            || (constant(l) && column(r, &def, rel).is_some()))
        {
            return none;
        }
    }
    planned(found, lookup, params)
}

/// The InitPlans of a join tree's ON clauses: each conjunct comparing one
/// side's qualified column with a FROM-less scalar subquery, which
/// `distribute_qual_to_rels` then runs in that side's scan as `Filter: (b
/// = $0)`, inner and outer join alike (RP-440).
fn on_init_plans(
    item: &pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Result<(Vec<SubLink>, Vec<InitPlan>)> {
    fn leaves(n: &pg_query::protobuf::Node, out: &mut Vec<(String, String)>) {
        match n.node.as_ref() {
            Some(N::RangeVar(rv)) => out.push((
                rv.alias
                    .as_ref()
                    .map_or(rv.relname.clone(), |a| a.aliasname.clone()),
                rv.relname.clone(),
            )),
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    leaves(side, out);
                }
            }
            _ => {}
        }
    }
    fn ons<'a>(n: &'a pg_query::protobuf::Node, out: &mut Vec<&'a pg_query::protobuf::Node>) {
        if let Some(N::JoinExpr(j)) = n.node.as_ref() {
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                ons(side, out);
            }
            if let Some(q) = j.quals.as_deref() {
                conjuncts(q, out);
            }
        }
    }
    let mut rels = Vec::new();
    leaves(item, &mut rels);
    let mut parts = Vec::new();
    ons(item, &mut parts);
    // The column's stored field and its type.
    let qualified = |n: &pg_query::protobuf::Node| -> Option<(String, String)> {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return None;
        };
        let [Some(N::String(r)), Some(N::String(_))] =
            [c.fields.first(), c.fields.get(1)].map(|f| f.and_then(|f| f.node.as_ref()))
        else {
            return None;
        };
        if c.fields.len() != 2 {
            return None;
        }
        let (alias, table) = rels.iter().find(|(a, _)| *a == r.sval)?;
        let def = lookup(table)?;
        column(n, &def, alias).map(|c| (c.field(), c.pg_type.clone()))
    };
    let mut found: Vec<(&SubLink, (String, String), colstats::Op)> = Vec::new();
    for p in parts {
        let Some(N::AExpr(e)) = p.node.as_ref() else {
            continue;
        };
        if e.kind != AExprKind::AexprOp as i32 {
            continue;
        }
        let (Some(op), Some(l), Some(r)) = (op_of(&e.name), e.lexpr.as_deref(), e.rexpr.as_deref())
        else {
            continue;
        };
        if let (Some(f), Some(sl)) = (qualified(l), sub(r)) {
            found.push((sl, f, op));
        } else if let (Some(sl), Some(f)) = (sub(l), qualified(r)) {
            found.push((sl, f, commuted(op)));
        }
    }
    planned(found, lookup, params)
}

fn planned(
    found: Vec<(&SubLink, (String, String), colstats::Op)>,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Result<(Vec<SubLink>, Vec<InitPlan>)> {
    let none = Ok((Vec::new(), Vec::new()));
    let mut sublinks = Vec::new();
    let mut plans = Vec::new();
    for (sl, (field, pg_type), op) in found {
        let e = ExplainStmt {
            query: sl.subselect.clone(),
            options: Vec::new(),
        };
        let plan = match plan_explain(&e, lookup, params)? {
            Statement::Explain { inner, .. } => inner,
            _ => return none,
        };
        let coercion = match plan.as_ref() {
            Statement::SelectConstant(sc) => match sc.columns.as_slice() {
                [(_, _, t, _)] => coercion(&pg_type, t),
                _ => Coercion::Unknown,
            },
            _ => Coercion::Unknown,
        };
        sublinks.push(sl.clone());
        plans.push(InitPlan {
            field,
            op,
            coercion,
            plan,
        });
    }
    Ok((sublinks, plans))
}

/// The `location` of the cast that stands for the output parameter `$0`
/// of a select list's InitPlan, `$n`'s being `n` below it: no position in
/// any statement's text.
const PARAM_LOCATION: i32 = -1_332_000;

/// The parameter `n` stands for, when it stands for an InitPlan's output
/// in a select list ([`target_init_plans`]): a value fixed before the scan
/// and never folded, so an operator over it is evaluated for every row.
pub fn init_plan_param(n: &pg_query::protobuf::Node) -> Option<usize> {
    match n.node.as_ref() {
        Some(N::TypeCast(t)) => param_of_location(t.location),
        _ => None,
    }
}

/// The parameter a marker's TypeCast `location` names, if it is one.
pub(crate) fn param_of_location(location: i32) -> Option<usize> {
    (location <= PARAM_LOCATION)
        .then(|| usize::try_from(PARAM_LOCATION - location).ok())
        .flatten()
}

/// A select list's uncorrelated scalar subquery, an InitPlan of the
/// statement's top node (RP-1332).
#[derive(Debug, Clone, PartialEq)]
pub struct TargetInitPlan {
    /// The subquery, planned as EXPLAIN plans it on its own.
    pub plan: Statement,
    /// Its planned EXPLAIN, when its plan is drawn and priced as a
    /// statement's is (RP-1743): it reads a relation, or holds InitPlans
    /// of its own. `None` for a FROM-less one-target SELECT, a `Result`.
    pub explain: Option<Box<Statement>>,
    /// The number of its first own InitPlan, zero-based: the subplans
    /// numbered before it ([`crate::subplan_base`] while it is drawn).
    pub base: usize,
    /// How many InitPlans of its own its plan holds, numbered before it.
    pub nested: usize,
    /// An EXISTS sublink's (RP-2131): its plan is the subquery
    /// `simplify_EXISTS_query` leaves, and it is charged for its first row
    /// alone (`cost_subplan`).
    pub exists: bool,
    /// A FROM-less WHERE's (RP-2131): its `One-Time Filter` evaluates it
    /// once, whether or not the row is returned.
    pub in_where: bool,
}

impl TargetInitPlan {
    /// Its own number, zero-based: its parameter is `$id`, and EXPLAIN
    /// labels it `InitPlan id+1`.
    pub fn id(&self) -> usize {
        self.base + self.nested
    }
}

/// How many subplan numbers `plans` take, each one's own InitPlans too.
pub(crate) fn subplans(plans: &[TargetInitPlan]) -> usize {
    plans.iter().map(|p| p.nested + 1).sum()
}

/// The subplans a planned EXPLAIN's InitPlans number: none of a CTE's or
/// a SubPlan's, which its options do not record.
fn own_subplans(options: &ExplainOptions) -> usize {
    subplans(&options.target_init_plans) + options.init_plans.len()
}

/// The InitPlans `query`'s select list makes, in their order, with the
/// sublinks they stood for (RP-1332): each uncorrelated scalar subquery in
/// a target, bare or inside an expression (`SS_process_sublinks` over the
/// target list, which `subquery_planner` preprocesses before any qual, so
/// these are numbered ahead of the WHERE's), a set operation's arms in
/// their order.
///
/// Each is replaced in `query` by a NULL of its type, marked as the Param
/// the plan reads ([`init_plan_param`]): a value of that type and width
/// that costs nothing to evaluate. One that does not plan on its own (it
/// reads the outer row), or whose plan holds a subplan its options do not
/// number (a CTE, a SubPlan), is left as written. Under ANALYZE
/// (`analyze`) only a FROM-less one is lifted: the actual counts of a plan
/// drawn as its own EXPLAIN draws it are not modelled.
pub(crate) fn target_init_plans(
    query: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    analyze: bool,
) -> Result<Vec<TargetInitPlan>> {
    let mut plans = Vec::new();
    if let N::SelectStmt(s) = query {
        lift_targets(s, lookup, params, analyze, &mut plans)?;
    }
    Ok(plans)
}

/// An uncorrelated-looking scalar subquery: an EXPR sublink over a SELECT,
/// or an EXISTS one (RP-2131).
fn scalar_sub(n: &pg_query::protobuf::Node) -> Option<&SubLink> {
    match n.node.as_ref() {
        Some(N::SubLink(sl))
            if matches!(
                SubLinkType::try_from(sl.sub_link_type),
                Ok(SubLinkType::ExprSublink | SubLinkType::ExistsSublink)
            ) && matches!(
                sl.subselect.as_deref().and_then(|n| n.node.as_ref()),
                Some(N::SelectStmt(_))
            ) =>
        {
            Some(sl.as_ref())
        }
        _ => None,
    }
}

/// The subquery of an EXISTS as `simplify_EXISTS_query` leaves it: no
/// target list, GROUP BY, WINDOW clause, ORDER BY, DISTINCT or constant
/// positive (or NULL) LIMIT, none of which changes whether a row exists.
/// `None` where it keeps the query whole (an aggregate, grouping sets,
/// HAVING, a set operation, an OFFSET, a window or set-returning target, a
/// locking clause, a LIMIT that is not a positive constant); [`lifted`]
/// then plans it as written.
fn simplified_exists(s: &pg_query::protobuf::SelectStmt) -> Option<pg_query::protobuf::SelectStmt> {
    // A plain GROUP BY, or a WINDOW clause no function uses, is dropped
    // with the target list; grouping sets keep it whole.
    let grouping_sets = s
        .group_clause
        .iter()
        .any(|g| matches!(g.node, Some(N::GroupingSet(_))));
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32
        || grouping_sets
        || s.having_clause.is_some()
        || s.limit_offset.is_some()
        || !s.locking_clause.is_empty()
        || s.with_clause.is_some()
        || !s.values_lists.is_empty()
        || s.into_clause.is_some()
    {
        return None;
    }
    let mut targets = N::SelectStmt(Box::new(s.clone()));
    if let N::SelectStmt(t) = &mut targets {
        t.from_clause.clear();
        t.where_clause = None;
    }
    // An aggregate, a window function or a set-returning function among
    // the targets keeps the query whole.
    let mut computed = false;
    for (n, _, _, _) in targets.nodes() {
        if let pg_query::NodeRef::FuncCall(f) = n {
            computed |=
                f.over.is_some() || crate::is_aggregate_call(f) || crate::srf_place::is_srf(f);
        }
    }
    if computed {
        return None;
    }
    // A constant LIMIT goes when it is positive or NULL (`LIMIT ALL`).
    if let Some(l) = s.limit_count.as_deref() {
        match l.node.as_ref() {
            Some(N::AConst(c)) if c.isnull => {}
            Some(N::AConst(c)) => match &c.val {
                Some(pg_query::protobuf::a_const::Val::Ival(i)) if i.ival > 0 => {}
                _ => return None,
            },
            _ => return None,
        }
    }
    let mut out = s.clone();
    out.target_list.clear();
    out.group_clause.clear();
    out.window_clause.clear();
    out.sort_clause.clear();
    out.distinct_clause.clear();
    out.limit_count = None;
    out.limit_option = pg_query::protobuf::LimitOption::Default as i32;
    Some(out)
}

/// The InitPlan `sl` is, its subplans numbered from `base`: its plan and
/// its output's type. `None` when it does not plan on its own, or holds a
/// sublink or a CTE its InitPlans do not account for.
fn lifted(
    sl: &SubLink,
    base: usize,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<(TargetInitPlan, String)> {
    let exists = SubLinkType::try_from(sl.sub_link_type) == Ok(SubLinkType::ExistsSublink);
    let simplified;
    let subselect = if exists {
        let Some(N::SelectStmt(s)) = sl.subselect.as_deref()?.node.as_ref() else {
            return None;
        };
        // One `simplify_EXISTS_query` keeps whole (an aggregate, GROUP
        // BY, LIMIT 0) is planned as written.
        simplified = Box::new(pg_query::protobuf::Node {
            node: Some(N::SelectStmt(Box::new(
                simplified_exists(s).unwrap_or_else(|| (**s).clone()),
            ))),
        });
        Some(simplified)
    } else {
        sl.subselect.clone()
    };
    let query = subselect.as_deref()?.node.as_ref()?;
    let mut sublinks = 0;
    for (n, _, _, _) in query.nodes() {
        match n {
            pg_query::NodeRef::SubLink(_) => sublinks += 1,
            pg_query::NodeRef::CommonTableExpr(_) | pg_query::NodeRef::WithClause(_) => {
                return None
            }
            _ => {}
        }
    }
    let e = ExplainStmt {
        query: subselect.clone(),
        options: Vec::new(),
    };
    let planned = ruleutils::with_subplan_base(base, || plan_explain(&e, lookup, params)).ok()?;
    let Statement::Explain { inner, options } = &planned else {
        return None;
    };
    let nested = own_subplans(options);
    // Each sublink of its own an InitPlan its options number: one it
    // plans otherwise (a SubPlan, a join) is not numbered here.
    if nested != sublinks {
        return None;
    }
    let ty = match inner.as_ref() {
        _ if exists => "bool".to_string(),
        Statement::SelectConstant(sc) => match sc.columns.as_slice() {
            [(_, _, ty, _)] => ty.clone(),
            _ => return None,
        },
        other => match sub_plan_def(other, lookup).ok()?.columns.as_slice() {
            [c] => c.pg_type.clone(),
            _ => return None,
        },
    };
    let constant = nested == 0 && matches!(inner.as_ref(), Statement::SelectConstant(_));
    let plan = TargetInitPlan {
        plan: (**inner).clone(),
        explain: (!constant).then(|| Box::new(planned.clone())),
        base,
        nested,
        exists,
        in_where: false,
    };
    Some((plan, ty))
}

fn lift_targets(
    s: &mut pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    analyze: bool,
    plans: &mut Vec<TargetInitPlan>,
) -> Result<()> {
    // A UNION ALL's arms are members of the statement's own append
    // relation (`flatten_simple_union_all`), their sublinks the
    // statement's. Any other set operation plans each arm as a subquery,
    // its InitPlans on that arm's plan: not modelled.
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32 {
        if s.op != pg_query::protobuf::SetOperation::SetopUnion as i32 || !s.all {
            return Ok(());
        }
        let all_union_all = |arm: Option<&pg_query::protobuf::SelectStmt>| {
            arm.is_some_and(|a| {
                a.op == pg_query::protobuf::SetOperation::SetopNone as i32
                    || (a.op == pg_query::protobuf::SetOperation::SetopUnion as i32 && a.all)
            })
        };
        if !all_union_all(s.larg.as_deref()) || !all_union_all(s.rarg.as_deref()) {
            return Ok(());
        }
    }
    for arm in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        lift_targets(arm, lookup, params, analyze, plans)?;
    }
    // Each entry as written, for the ORDER BY keys that name one.
    let written_targets: Vec<Option<pg_query::protobuf::Node>> = s
        .target_list
        .iter()
        .map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => rt.val.as_deref().cloned(),
            _ => None,
        })
        .collect();
    for t in &mut s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_mut() else {
            continue;
        };
        let Some(v) = rt.val.as_deref_mut() else {
            continue;
        };
        // The column keeps the name the subquery gave it.
        let written = rt.name.is_empty().then(|| expression_column_name(v));
        // `eval_const_expressions` runs before `SS_process_sublinks`: an
        // AND / OR arm a constant decides goes with its sublinks, never
        // planned (`(select true) and false` is `false`, `(select true)
        // and true` is `$0`; RP-2136).
        simplify_bool_constants(v, params)?;
        let before = plans.len();
        lift_sublinks(v, lookup, params, analyze, plans)?;
        if let (Some(name), true) = (written, plans.len() > before) {
            rt.name = name;
        }
    }
    // An ORDER BY key that is no select-list entry
    // (`findTargetlistEntrySQL99`) is a resjunk entry at the end of the
    // target list, so its sublinks are InitPlans numbered after the select
    // list's and ahead of the WHERE's (RP-2061): `order by (select 1)` sorts
    // by `$0`, a pseudoconstant whose pathkey is dropped. A key written as
    // an entry is that entry, and reads its InitPlan.
    if s.op == pg_query::protobuf::SetOperation::SetopNone as i32 {
        for item in &mut s.sort_clause {
            let Some(N::SortBy(sb)) = item.node.as_mut() else {
                continue;
            };
            let Some(key) = sb.node.as_deref_mut() else {
                continue;
            };
            if !has_sublink(key) {
                continue;
            }
            let entry = written_targets
                .iter()
                .position(|w| w.as_ref().is_some_and(|w| crate::same_expression(w, key)));
            if let Some(i) = entry {
                if let Some(N::ResTarget(rt)) = s.target_list[i].node.as_ref() {
                    if let Some(v) = rt.val.as_deref() {
                        *key = v.clone();
                    }
                }
                continue;
            }
            simplify_bool_constants(key, params)?;
            // The parser read the key as an expression, never as a
            // literal (an ordinal): one that folds to a constant stays a
            // typed one.
            if matches!(key.node.as_ref(), Some(N::AConst(_))) {
                *key = bool_cast(key.clone());
            }
            lift_sublinks(key, lookup, params, analyze, plans)?;
        }
    }
    // A FROM-less statement's WHERE is its Result's gating qual, its
    // sublinks InitPlans numbered after the select list's (RP-2131):
    // `select 1 where 1 = (select 1)` is `One-Time Filter: (1 = $0)`. Over
    // one function in FROM it is the Function Scan's `Filter: (g = $0)`.
    // (A table's WHERE is RP-440's [`init_plans_of`].) Under ANALYZE a
    // function's runs as written: when its InitPlan runs is not modelled.
    let over_function = matches!(
        s.from_clause.as_slice(),
        [f] if matches!(f.node, Some(N::RangeFunction(_)))
    );
    if (s.from_clause.is_empty() || (over_function && !analyze))
        && s.op == pg_query::protobuf::SetOperation::SetopNone as i32
    {
        // A WHERE with no sublink is `plan_select_constant`'s alone (a
        // lone NULL prints as `NULL::boolean`, RP-341).
        let has_sublink = s.where_clause.as_deref().is_some_and(|w| {
            w.node.as_ref().is_some_and(|n| {
                n.nodes()
                    .iter()
                    .any(|(n, _, _, _)| matches!(n, pg_query::NodeRef::SubLink(_)))
            })
        });
        if let Some(w) = s.where_clause.as_deref_mut().filter(|_| has_sublink) {
            // `eval_const_expressions` runs first: a conjunct that folds to
            // false or NULL beside it makes the qual `false`, and its
            // sublinks go with it, never planned.
            let mut args = Vec::new();
            subquery_pullup::and_args(w.clone(), &mut args);
            let gated_off = args.iter().any(|a| {
                !reads_init_plan(a)
                    && crate::folds_to_constant(a)
                    && matches!(crate::constant_where(a, params), Ok(false))
            });
            if gated_off {
                *w = pg_query::protobuf::Node {
                    node: Some(N::AConst(pg_query::protobuf::AConst {
                        isnull: false,
                        location: -1,
                        val: Some(pg_query::protobuf::a_const::Val::Boolval(
                            pg_query::protobuf::Boolean { boolval: false },
                        )),
                    })),
                };
            } else {
                simplify_bool_constants(w, params)?;
                let before = plans.len();
                lift_sublinks(w, lookup, params, analyze, plans)?;
                plans[before..].iter_mut().for_each(|p| p.in_where = true);
            }
        }
    }
    // Over one table, a WHERE conjunct that reads no column of it is a
    // pseudoconstant whose sublinks are InitPlans too (RP-2138): `where 1
    // = (select 1)` gates the scan, `One-Time Filter: (1 = $0)`. A
    // conjunct that reads the table is RP-440's.
    let over_table = matches!(
        s.from_clause.as_slice(),
        [f] if matches!(f.node, Some(N::RangeVar(_)))
    );
    if over_table && !analyze && s.op == pg_query::protobuf::SetOperation::SetopNone as i32 {
        if let Some(w) = s.where_clause.as_deref_mut() {
            let mut args = Vec::new();
            subquery_pullup::and_args(w.clone(), &mut args);
            let mut changed = false;
            for a in &mut args {
                if !has_sublink(a) {
                    continue;
                }
                // A sublink that does not plan as an InitPlan leaves the
                // conjunct as written: it is RP-440's, or a SubPlan.
                let mut lifted = a.clone();
                let mut tried = plans.clone();
                let before = tried.len();
                let lifts = lift_sublinks(&mut lifted, lookup, params, analyze, &mut tried).is_ok()
                    && tried.len() > before
                    && !has_sublink(&lifted)
                    && crate::correlated::pseudoconstant(&lifted);
                if !lifts {
                    // PostgreSQL numbers a WHERE's InitPlans in its order;
                    // RP-440's are numbered after these, so none after
                    // one it keeps is lifted (`a < (select 3) and 1 =
                    // (select 1)` is InitPlan 1 then 2 there).
                    break;
                }
                tried[before..].iter_mut().for_each(|p| p.in_where = true);
                *plans = tried;
                *a = lifted;
                changed = true;
            }
            if changed {
                *w = match args.len() {
                    1 => args.pop().expect("one"),
                    _ => pg_query::protobuf::Node {
                        node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                            xpr: None,
                            boolop: pg_query::protobuf::BoolExprType::AndExpr as i32,
                            args,
                            location: -1,
                        }))),
                    },
                };
            }
        }
    }
    Ok(())
}

/// Whether `n` holds a sublink anywhere.
/// A statement's clauses as `eval_const_expressions` leaves them before
/// its sublinks are planned (`preprocess_expression`, RP-2136): an AND /
/// OR arm a constant decides takes its sublinks with it, so they never
/// run (`select (select 1/0) > 0 and false` is `false`, no error). Only a
/// clause that holds a sublink is touched; a target keeps the name it was
/// written with.
pub(crate) fn simplify_statement_bools(
    node: &mut pg_query::protobuf::Node,
    params: &[Bson],
) -> Result<()> {
    if let Some(N::SelectStmt(s)) = node.node.as_mut() {
        simplify_select_bools(s, params)?;
    }
    Ok(())
}

fn simplify_select_bools(s: &mut pg_query::protobuf::SelectStmt, params: &[Bson]) -> Result<()> {
    for arm in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        simplify_select_bools(arm, params)?;
    }
    if let Some(w) = s.with_clause.as_mut() {
        for c in &mut w.ctes {
            if let Some(N::CommonTableExpr(c)) = c.node.as_mut() {
                if let Some(q) = c.ctequery.as_deref_mut() {
                    simplify_statement_bools(q, params)?;
                }
            }
        }
    }
    for f in &mut s.from_clause {
        simplify_from_bools(f, params)?;
    }
    for t in &mut s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_mut() else {
            continue;
        };
        let Some(v) = rt.val.as_deref_mut() else {
            continue;
        };
        if has_sublink(v) {
            let written = rt.name.is_empty().then(|| expression_column_name(v));
            let before = v.clone();
            simplify_clause_bools(v, params)?;
            if let (Some(name), true) = (written, *v != before) {
                rt.name = name;
            }
        }
    }
    for c in [
        s.where_clause.as_deref_mut(),
        s.having_clause.as_deref_mut(),
    ]
    .into_iter()
    .flatten()
    {
        simplify_clause_bools(c, params)?;
    }
    Ok(())
}

fn simplify_from_bools(f: &mut pg_query::protobuf::Node, params: &[Bson]) -> Result<()> {
    match f.node.as_mut() {
        Some(N::RangeSubselect(r)) => {
            if let Some(q) = r.subquery.as_deref_mut() {
                simplify_statement_bools(q, params)?;
            }
        }
        Some(N::JoinExpr(j)) => {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                simplify_from_bools(side, params)?;
            }
            if let Some(q) = j.quals.as_deref_mut() {
                simplify_clause_bools(q, params)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// One clause: its AND / OR simplified when it holds a sublink, and each
/// sublink's own query in turn.
fn simplify_clause_bools(c: &mut pg_query::protobuf::Node, params: &[Bson]) -> Result<()> {
    if !has_sublink(c) {
        return Ok(());
    }
    simplify_bool_constants(c, params)?;
    crate::walk_expr(c, &mut |n| {
        if let Some(N::SubLink(sl)) = n.node.as_mut() {
            if let Some(q) = sl.subselect.as_deref_mut() {
                simplify_statement_bools(q, params)?;
            }
        }
        Ok(())
    })
}

/// `simplify_and_arguments` / `simplify_or_arguments` over every AND and
/// OR in `n`: an arm that folds to the constant that decides the clause
/// is the clause, one that cannot decide it is dropped, and a NULL is
/// kept once, last; a clause left one arm is that arm, and one left none
/// is the constant no arm decided.
fn simplify_bool_constants(n: &mut pg_query::protobuf::Node, params: &[Bson]) -> Result<()> {
    crate::walk_expr(n, &mut |x| {
        simplify_bool(x, params);
        Ok(())
    })
}

fn simplify_bool(n: &mut pg_query::protobuf::Node, params: &[Bson]) {
    let Some(N::BoolExpr(b)) = n.node.as_mut() else {
        return;
    };
    let decides = match pg_query::protobuf::BoolExprType::try_from(b.boolop) {
        Ok(pg_query::protobuf::BoolExprType::AndExpr) => false,
        Ok(pg_query::protobuf::BoolExprType::OrExpr) => true,
        _ => return,
    };
    for a in &mut b.args {
        simplify_bool(a, params);
    }
    let mut kept = Vec::with_capacity(b.args.len());
    let mut null = false;
    for a in std::mem::take(&mut b.args) {
        match constant_bool(&a, params) {
            Some(Some(v)) if v == decides => {
                *n = bool_constant(Some(v));
                return;
            }
            Some(Some(_)) => {}
            Some(None) => null = true,
            None => kept.push(a),
        }
    }
    if null {
        kept.push(bool_constant(None));
    }
    match kept.len() {
        0 => *n = bool_constant(Some(!decides)),
        1 => *n = kept.pop().expect("one"),
        _ => {
            if let Some(N::BoolExpr(b)) = n.node.as_mut() {
                b.args = kept;
            }
        }
    }
}

/// The boolean an arm folds to (`Some(None)` for NULL), or `None` for one
/// that reads anything but constants.
fn constant_bool(a: &pg_query::protobuf::Node, params: &[Bson]) -> Option<Option<bool>> {
    if has_sublink(a) || reads_init_plan(a) || !crate::folds_to_constant(a) {
        return None;
    }
    match crate::const_value(a, params) {
        Ok(Bson::Boolean(v)) => Some(Some(v)),
        Ok(Bson::Null) => Some(None),
        _ => None,
    }
}

/// `true`, `false`, or `NULL::boolean`.
fn bool_constant(v: Option<bool>) -> pg_query::protobuf::Node {
    let c = pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: v.is_none(),
            location: -1,
            val: v.map(|b| {
                pg_query::protobuf::a_const::Val::Boolval(pg_query::protobuf::Boolean {
                    boolval: b,
                })
            }),
        })),
    };
    if v.is_some() {
        return c;
    }
    bool_cast(c)
}

/// `c::pg_catalog.bool`.
fn bool_cast(c: pg_query::protobuf::Node) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(c)),
            type_name: Some(pg_query::protobuf::TypeName {
                names: ["pg_catalog", "bool"]
                    .iter()
                    .map(|s| pg_query::protobuf::Node {
                        node: Some(N::String(pg_query::protobuf::String {
                            sval: (*s).to_string(),
                        })),
                    })
                    .collect(),
                typemod: -1,
                location: -1,
                ..Default::default()
            }),
            location: -1,
        }))),
    }
}

pub(crate) fn has_sublink(n: &pg_query::protobuf::Node) -> bool {
    n.node.as_ref().is_some_and(|n| {
        n.nodes()
            .iter()
            .any(|(n, _, _, _)| matches!(n, pg_query::NodeRef::SubLink(_)))
    })
}

/// Whether `n` reads an InitPlan's output parameter anywhere: not a
/// constant, however it folds (RP-2131).
pub(crate) fn reads_init_plan(n: &pg_query::protobuf::Node) -> bool {
    let mut n = n.clone();
    let mut found = false;
    let _ = walk_expr(&mut n, &mut |x| {
        found |= init_plan_param(x).is_some();
        Ok(())
    });
    found
}

/// Replace each uncorrelated scalar or EXISTS sublink in `v` that plans on
/// its own with a NULL of its type marked as its InitPlan's parameter
/// ([`init_plan_param`]), pushing the InitPlan to `plans`.
fn lift_sublinks(
    v: &mut pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    analyze: bool,
    plans: &mut Vec<TargetInitPlan>,
) -> Result<()> {
    walk_expr(v, &mut |node| {
        let Some(sl) = scalar_sub(node) else {
            return Ok(());
        };
        let base = ruleutils::subplan_base() + subplans(plans);
        let Some((plan, ty)) = lifted(sl, base, lookup, params) else {
            return Ok(());
        };
        // Under ANALYZE only a constant's actual counts are modelled: its
        // Result returns its row, or none (RP-1742), which an EXISTS reads
        // too.
        if analyze && plan.explain.is_some() {
            return Ok(());
        }
        let Ok(n) = i32::try_from(plan.id()) else {
            return Ok(());
        };
        *node = pg_query::protobuf::Node {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(pg_query::protobuf::Node {
                    node: Some(N::AConst(pg_query::protobuf::AConst {
                        isnull: true,
                        location: -1,
                        val: None,
                    })),
                })),
                type_name: Some(type_name_node(&ty)),
                location: PARAM_LOCATION - n,
            }))),
        };
        plans.push(plan);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn where_of(sql: &str) -> N {
        let parsed = pg_query::parse(sql).unwrap();
        parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .unwrap()
            .node
            .clone()
            .unwrap()
    }

    fn e(name: &str) -> Option<TableDef> {
        (name == "e").then(|| {
            TableDef::new(
                "e",
                vec![
                    Column::new("a", "int4", false),
                    Column::new("b", "text", false),
                ],
            )
        })
    }

    /// Each scalar sublink a column is compared with is an InitPlan, in
    /// order, a commuted one read with the column on the left, and the
    /// quals print its parameter (RP-440).
    #[test]
    fn sublinks_are_numbered_initplans() {
        let q = where_of("select * from e where a > (select 5) and (select 'v3'::text) < b");
        let (sublinks, plans) = init_plans_of(&q, &e, &[]).unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(
            (plans[0].field.as_str(), plans[0].op),
            ("a", colstats::Op::Gt)
        );
        assert_eq!(
            (plans[1].field.as_str(), plans[1].op),
            ("b", colstats::Op::Gt)
        );
        let N::SelectStmt(s) = &q else { unreachable!() };
        let quals = ruleutils::with_init_plans(&sublinks, || {
            ruleutils::explain_conjuncts(s.where_clause.as_deref().unwrap(), &e("e").unwrap())
        })
        .unwrap();
        let texts: Vec<&str> = quals.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(texts, ["(a > $0)", "($1 < b)"]);
        // Each a clause an index on its column takes.
        let columns: Vec<Option<&str>> = quals.iter().map(|(_, c)| c.as_deref()).collect();
        assert_eq!(columns, [Some("a"), Some("b")]);
    }

    /// Each uncorrelated scalar subquery of the select list is an InitPlan
    /// in the list's order, replaced by its numbered parameter; one that
    /// reads the outer row and one in a UNION's arm are left as written
    /// (RP-1332).
    #[test]
    fn select_list_sublinks_are_lifted_in_order() {
        let mut q = where_of("select a + (select 1), (select 'x'::text), (select a) from e");
        let plans = target_init_plans(&mut q, &e, &[], false).unwrap();
        assert_eq!(plans.len(), 2);
        let N::SelectStmt(s) = &q else { unreachable!() };
        let vals: Vec<&pg_query::protobuf::Node> = s
            .target_list
            .iter()
            .map(|t| match t.node.as_ref() {
                Some(N::ResTarget(rt)) => rt.val.as_deref().unwrap(),
                _ => unreachable!(),
            })
            .collect();
        let Some(N::AExpr(sum)) = vals[0].node.as_ref() else {
            unreachable!()
        };
        assert_eq!(init_plan_param(sum.rexpr.as_deref().unwrap()), Some(0));
        assert_eq!(init_plan_param(vals[1]), Some(1));
        assert!(matches!(vals[2].node.as_ref(), Some(N::SubLink(_))));
        // A cast the statement wrote is no parameter.
        let written = where_of("select null::int4");
        let N::SelectStmt(w) = &written else {
            unreachable!()
        };
        let Some(N::ResTarget(rt)) = w.target_list[0].node.as_ref() else {
            unreachable!()
        };
        assert_eq!(init_plan_param(rt.val.as_deref().unwrap()), None);

        let mut q = where_of("select (select 1) union select 2");
        assert!(target_init_plans(&mut q, &e, &[], false)
            .unwrap()
            .is_empty());
        let mut q = where_of("select (select 1) union all select (select 2)");
        assert_eq!(target_init_plans(&mut q, &e, &[], false).unwrap().len(), 2);
    }

    /// An ORDER BY key that is no select-list entry is a resjunk entry, its
    /// sublinks InitPlans after the select list's; a key written as an entry
    /// reads that entry's parameter (RP-2061).
    #[test]
    fn an_order_by_keys_sublinks_follow_the_select_lists() {
        let key = |q: &N, i: usize| {
            let N::SelectStmt(s) = q else { unreachable!() };
            let Some(N::SortBy(sb)) = s.sort_clause[i].node.as_ref() else {
                unreachable!()
            };
            sb.node.as_deref().unwrap().clone()
        };
        let mut q = where_of("select a, (select 2) from e order by (select 1), a");
        assert_eq!(target_init_plans(&mut q, &e, &[], false).unwrap().len(), 2);
        assert_eq!(init_plan_param(&key(&q, 0)), Some(1));
        let mut q = where_of("select a, (select 1) from e order by (select 1)");
        assert_eq!(target_init_plans(&mut q, &e, &[], false).unwrap().len(), 1);
        assert_eq!(init_plan_param(&key(&q, 0)), Some(0));
        // A key a constant decides is a typed constant, not an ordinal.
        let mut q = where_of("select b from e order by (select true) and false, b");
        assert!(target_init_plans(&mut q, &e, &[], false)
            .unwrap()
            .is_empty());
        assert!(matches!(key(&q, 0).node.as_ref(), Some(N::TypeCast(_))));
        // A UNION's ORDER BY is the set operation's: not lifted.
        let mut q = where_of("select 1 union select 2 order by (select 1)");
        assert!(target_init_plans(&mut q, &e, &[], false)
            .unwrap()
            .is_empty());
    }

    /// A subquery that reads a table, or holds one of its own, is an
    /// InitPlan too; its own are numbered first, and the ones after it
    /// after them (RP-1743).
    #[test]
    fn a_subquery_with_initplans_of_its_own_is_numbered_after_them() {
        let mut q = where_of("select (select (select 1)), (select max(a) from e), (select 2)");
        let plans = target_init_plans(&mut q, &e, &[], false).unwrap();
        let ids: Vec<(usize, usize, bool)> = plans
            .iter()
            .map(|p| (p.base, p.id(), p.explain.is_some()))
            .collect();
        assert_eq!(ids, [(0, 1, true), (2, 2, true), (3, 3, false)]);
        assert_eq!(subplans(&plans), 4);
        // The parameters each stands for.
        let N::SelectStmt(s) = &q else { unreachable!() };
        let params: Vec<Option<usize>> = s
            .target_list
            .iter()
            .map(|t| match t.node.as_ref() {
                Some(N::ResTarget(rt)) => init_plan_param(rt.val.as_deref().unwrap()),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(params, [Some(1), Some(2), Some(3)]);
        // One reading the outer row, or more than one column, is left.
        for sql in ["select (select a) from e", "select (select a, b from e)"] {
            let mut q = where_of(sql);
            assert!(
                target_init_plans(&mut q, &e, &[], false)
                    .unwrap()
                    .is_empty(),
                "{sql}"
            );
        }
    }

    /// A column PostgreSQL coerces to compare is no index key (RP-440).
    #[test]
    fn a_coerced_column_is_no_index_key() {
        let q = where_of("select * from e where a = (select 5.0)");
        let (sublinks, plans) = init_plans_of(&q, &e, &[]).unwrap();
        assert_eq!(plans[0].coercion, Coercion::Column);
        let N::SelectStmt(s) = &q else { unreachable!() };
        let quals = ruleutils::with_init_plans(&sublinks, || {
            ruleutils::explain_conjuncts(s.where_clause.as_deref().unwrap(), &e("e").unwrap())
        })
        .unwrap();
        assert_eq!(quals, [("((a)::numeric = $0)".to_string(), None)]);
    }

    /// Which operand each pair of types coerces, as `pg_operator` and
    /// `pg_cast` resolve it (RP-440).
    #[test]
    fn coercions_follow_the_operator() {
        for (column, param, expected) in [
            ("int4", "int4", Coercion::None),
            ("int4", "int8", Coercion::None),
            ("integer", "int4", Coercion::None),
            ("varchar", "text", Coercion::None),
            ("date", "timestamptz", Coercion::None),
            ("int4", "numeric", Coercion::Column),
            ("int4", "float8", Coercion::Column),
            ("numeric", "int4", Coercion::Param),
            ("numeric", "float8", Coercion::Column),
            ("float8", "numeric", Coercion::Param),
            ("int4", "float4", Coercion::Unknown),
            ("bpchar", "text", Coercion::Unknown),
        ] {
            assert_eq!(coercion(column, param), expected, "{column} {param}");
        }
    }

    /// A sublink beside a qual that is neither is left as written.
    #[test]
    fn another_qual_declines() {
        let q = where_of("select * from e where b = (select 'v3'::text) and a + 1 > 2");
        assert!(init_plans_of(&q, &e, &[]).unwrap().1.is_empty());
    }

    /// A join's ON conjunct comparing one side's column with a scalar
    /// subquery is an InitPlan, whichever way round it is written
    /// (RP-440).
    #[test]
    fn an_on_sublink_is_an_initplan() {
        let both = |n: &str| e(n).or_else(|| e("e").filter(|_| n == "k"));
        let q = where_of(
            "select * from e left join k on e.a = k.a and (select 'v3'::text) = k.b and e.b = 'x'",
        );
        let (sublinks, plans) = init_plans_of(&q, &both, &[]).unwrap();
        assert_eq!(sublinks.len(), 1);
        assert_eq!(
            (plans[0].field.as_str(), plans[0].op),
            ("b", colstats::Op::Eq)
        );
    }
}
