//! `find_nonnullable_rels`: the relations whose rows cannot be all-NULL in
//! a row a clause accepts, which is what `reduce_outer_joins` makes an
//! outer join an inner one by (RP-1243, RP-1414).
//!
//! PostgreSQL walks the analysed and constant-folded clause; this walks the
//! parse tree, reading each node as what `transformExpr` and
//! `eval_const_expressions` make of it: a BETWEEN is its comparisons, an IN
//! list an array comparison and an OR of its columns', a NOT is pushed down
//! (`negate_clause`), a comparison with TRUE or FALSE is its other operand.
//! Below the top level a clause must be NULL, not merely false, for a NULL
//! row, so an AND there is judged as an OR is and an `IS NOT NULL` proves
//! nothing. A subquery in an expression proves nothing: as a parameter or
//! a SubPlan it does not on PostgreSQL either. One `pull_up_sublinks` makes
//! a semijoin of -- an `IN` / `= ANY (SELECT ...)` or an `EXISTS` that is a
//! top-level conjunct -- proves what the semijoin's quals do, as
//! `reduce_outer_joins_pass2` passes a SEMI join's quals down as an inner
//! join's (RP-1431).
//!
//! A wrong proof loses rows, so what cannot be told proves nothing. A
//! function is strict as PostgreSQL 15's `proisstrict` says
//! (`pg15_function_defs.tsv`) or as its CREATE FUNCTION does. A call of a
//! `LANGUAGE sql` function `inline_function` inlines is its body, the
//! arguments in place of its parameters, as `eval_const_expressions` has
//! made it before `reduce_outer_joins` runs (RP-1430). Each rule was
//! measured on PostgreSQL 15.20.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use super::*;
use pg_query::protobuf::{AExpr, AExprKind, BoolExprType, BoolTestType, Node, NullTestType};

type Rels = BTreeSet<String>;

/// The aliases `clause`, one of a qual's top-level conjuncts, proves
/// non-NULL. `owner` names the relation an unqualified column belongs to,
/// `type_of` the type of an expression in the clause's FROM, `lookup` a
/// table a subquery in it reads. `available` is what a sublink the clause
/// pulls up may read (`pull_up_sublinks_jointree_recurse`): every relation
/// for a WHERE or an inner join's ON (`None`), the nullable side's for an
/// outer join's ON.
pub(crate) fn strict_aliases(
    clause: &Node,
    owner: &dyn Fn(&str) -> Option<String>,
    type_of: &dyn Fn(&Node) -> Option<String>,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    available: Option<&[String]>,
) -> Vec<String> {
    let w = Walker {
        owner,
        type_of,
        inlining: RefCell::default(),
        scopes: &[],
    };
    let mut proven = w.walk(clause, true, false);
    proven.extend(w.pulled_up(clause, lookup, available));
    proven.into_iter().collect()
}

/// Is `operand`, a join key's expression over joined-row keys, NULL
/// whenever a key it reads is (`find_nonnullable_vars` of the clause it is
/// an operand of)? A column or a strict operator, cast or call over one
/// is; a COALESCE, a CASE, a NULLIF or a GREATEST / LEAST is not (RP-1393).
pub(crate) fn strict_operand(operand: &Node) -> bool {
    let w = Walker {
        owner: &|name| Some(name.to_string()),
        type_of: &|_| None,
        inlining: RefCell::default(),
        scopes: &[],
    };
    let proven = w.walk(operand, false, false);
    let mut reads = Vec::new();
    collect_keys(operand, &mut reads);
    !reads.is_empty() && reads.iter().all(|k| proven.contains(k))
}

/// The single-part column names under `n`.
fn collect_keys(n: &Node, out: &mut Vec<String>) {
    let mut copy = n.clone();
    let _ = walk_expr(&mut copy, &mut |x| {
        if let Some(N::ColumnRef(c)) = x.node.as_ref() {
            if let [f] = c.fields.as_slice() {
                if let Some(N::String(s)) = f.node.as_ref() {
                    out.push(s.sval.clone());
                }
            }
        }
        Ok(())
    });
}

struct Walker<'a> {
    owner: &'a dyn Fn(&str) -> Option<String>,
    type_of: &'a dyn Fn(&Node) -> Option<String>,
    /// The catalog keys of the functions whose bodies are being walked: a
    /// function is not inlined inside its own body (`active_fns_list`).
    inlining: RefCell<Vec<String>>,
    /// The subqueries around the clause, innermost last: inside an
    /// EXISTS's WHERE, a column its own FROM binds is not the outer row's.
    scopes: &'a [Scope],
}

/// The names a subquery's FROM binds for the expressions beside it
/// (`scanNameSpaceForRefname`, `colNameToVar`). More is bound than
/// PostgreSQL binds where that is simpler -- an aliased join's sides, a
/// system column -- as a name taken for the outer row's wrongly would
/// prove it non-NULL and lose its NULL-extended rows.
#[derive(Default, Clone)]
struct Scope {
    /// The qualifiers its items answer to.
    names: Vec<String>,
    /// The unqualified names its items expose.
    columns: HashSet<String>,
    /// An item whose columns cannot be told here: an unqualified name may
    /// be its.
    unknown: bool,
}

/// The columns every table has besides its own (`SystemAttributeByName`).
const SYSTEM_COLUMNS: [&str; 6] = ["ctid", "xmin", "cmin", "xmax", "cmax", "tableoid"];

impl Scope {
    fn of(s: &pg_query::protobuf::SelectStmt, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Scope {
        let mut scope = Scope::default();
        for item in &s.from_clause {
            scope.item(item, lookup);
        }
        scope
    }

    fn item(&mut self, item: &Node, lookup: &dyn Fn(&str) -> Option<TableDef>) {
        let alias = |a: &Option<pg_query::protobuf::Alias>| {
            a.as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
        };
        let colnames = |a: &Option<pg_query::protobuf::Alias>| -> Vec<String> {
            a.iter()
                .flat_map(|a| &a.colnames)
                .filter_map(|c| match c.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.clone()),
                    _ => None,
                })
                .collect()
        };
        match item.node.as_ref() {
            Some(N::RangeVar(r)) => {
                self.names
                    .push(alias(&r.alias).unwrap_or_else(|| r.relname.clone()));
                self.columns.extend(colnames(&r.alias));
                match lookup(&r.relname) {
                    Some(def) => {
                        self.columns
                            .extend(def.columns.iter().map(|c| c.name.clone()));
                        self.columns
                            .extend(SYSTEM_COLUMNS.iter().map(|c| c.to_string()));
                    }
                    None => self.unknown = true,
                }
            }
            Some(N::JoinExpr(j)) => {
                self.names.extend(alias(&j.alias));
                self.names.extend(alias(&j.join_using_alias));
                self.columns.extend(colnames(&j.alias));
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    self.item(side, lookup);
                }
            }
            Some(N::RangeSubselect(r)) => {
                self.names.extend(alias(&r.alias));
                self.columns.extend(colnames(&r.alias));
                self.unknown = true;
            }
            Some(N::RangeFunction(r)) => {
                self.names.extend(alias(&r.alias));
                for (n, _, _, _) in item.node.as_ref().map(|n| n.nodes()).unwrap_or_default() {
                    if let pg_query::NodeRef::FuncCall(f) = n {
                        self.names.extend(func_name(f));
                    }
                }
                self.unknown = true;
            }
            Some(N::RangeTableSample(t)) => match t.relation.as_deref() {
                Some(r) => self.item(r, lookup),
                None => self.unknown = true,
            },
            Some(N::RangeTableFunc(t)) => {
                self.names.extend(alias(&t.alias));
                self.unknown = true;
            }
            _ => self.unknown = true,
        }
    }
}

/// Which level a column reference reads.
enum Ref {
    /// A relation of the subquery `scopes[i]` stands for.
    Bound(usize),
    /// The relation of the clause's own FROM with this alias.
    Outer(String),
    /// One that cannot be told.
    Unknown,
}

fn classify(
    scopes: &[Scope],
    owner: &dyn Fn(&str) -> Option<String>,
    c: &pg_query::protobuf::ColumnRef,
) -> Ref {
    let parts: Option<Vec<&str>> = c
        .fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect();
    match parts.as_deref() {
        Some([q, _]) => match scopes.iter().rposition(|s| s.names.iter().any(|n| n == q)) {
            Some(i) => Ref::Bound(i),
            None => Ref::Outer(q.to_string()),
        },
        Some([name]) => {
            for (i, s) in scopes.iter().enumerate().rev() {
                if s.columns.contains(*name) || s.names.iter().any(|n| n == name) {
                    return Ref::Bound(i);
                }
                if s.unknown {
                    return Ref::Unknown;
                }
            }
            owner(name).map_or(Ref::Unknown, Ref::Outer)
        }
        _ => Ref::Unknown,
    }
}

/// The column references under `n`, not inside a subquery of its own.
pub(crate) fn column_refs(n: &Node) -> Vec<pg_query::protobuf::ColumnRef> {
    let found = std::cell::RefCell::new(Vec::new());
    expr_any(n, &|x| {
        if let Some(N::ColumnRef(c)) = x.node.as_ref() {
            found.borrow_mut().push(c.clone());
        }
        false
    });
    found.into_inner()
}

/// The qualified column references inside `n`'s subqueries that no level
/// of them binds: `n`'s own level's, or one further out (`pull_varnos`
/// counts a level's Vars inside its sublinks too).
pub(crate) fn escaping_refs(n: &Node) -> Vec<pg_query::protobuf::ColumnRef> {
    let bodies = std::cell::RefCell::new(Vec::new());
    expr_any(n, &|x| {
        if let Some(N::SubLink(sl)) = x.node.as_ref() {
            if let Some(N::SelectStmt(body)) = sl.subselect.as_deref().and_then(|q| q.node.as_ref())
            {
                bodies.borrow_mut().push(body.as_ref().clone());
            }
        }
        false
    });
    let mut out = Vec::new();
    for mut body in bodies.into_inner() {
        let _ = correlated::walk_select_scoped(&mut body, &[], &mut |x, bound| {
            if let Some(N::ColumnRef(c)) = x.node.as_ref() {
                let q = match c.fields.as_slice() {
                    [q, _] => q.node.as_ref(),
                    _ => None,
                };
                if let Some(N::String(q)) = q {
                    if !bound.contains(&q.sval) {
                        out.push(c.clone());
                    }
                }
            }
            Ok(())
        });
    }
    out
}

/// Does a column reference anywhere in `s`, at any depth, read a level
/// outside it (`contain_vars_of_level_up`)? A qualifier is told by the
/// levels bound around it; an unqualified name is the subquery's when a
/// table, derived table, CTE or function inside it can expose that name.
fn reads_outer(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> bool {
    let body = N::SelectStmt(Box::new(s.clone()));
    let mut exposed: HashSet<String> = HashSet::new();
    let alias_columns = |a: &Option<pg_query::protobuf::Alias>, out: &mut HashSet<String>| {
        for a in a.iter() {
            out.insert(a.aliasname.clone());
            for c in &a.colnames {
                if let Some(N::String(s)) = c.node.as_ref() {
                    out.insert(s.sval.clone());
                }
            }
        }
    };
    for (n, _, _, _) in body.nodes() {
        match n {
            pg_query::NodeRef::RangeVar(r) => {
                exposed.insert(r.relname.clone());
                alias_columns(&r.alias, &mut exposed);
                if let Some(def) = lookup(&r.relname) {
                    exposed.extend(def.columns.iter().map(|c| c.name.clone()));
                    exposed.extend(SYSTEM_COLUMNS.iter().map(|c| c.to_string()));
                }
            }
            pg_query::NodeRef::RangeSubselect(r) => alias_columns(&r.alias, &mut exposed),
            pg_query::NodeRef::RangeFunction(r) => alias_columns(&r.alias, &mut exposed),
            pg_query::NodeRef::JoinExpr(j) => alias_columns(&j.alias, &mut exposed),
            pg_query::NodeRef::FuncCall(f) => exposed.extend(func_name(f)),
            pg_query::NodeRef::ColumnDef(c) => {
                exposed.insert(c.colname.clone());
            }
            pg_query::NodeRef::CommonTableExpr(c) => {
                exposed.insert(c.ctename.clone());
                for name in &c.aliascolnames {
                    if let Some(N::String(s)) = name.node.as_ref() {
                        exposed.insert(s.sval.clone());
                    }
                }
            }
            pg_query::NodeRef::ResTarget(t) => {
                exposed.insert(t.name.clone());
                if let Some(N::ColumnRef(c)) = t.val.as_deref().and_then(|v| v.node.as_ref()) {
                    if let Some(N::String(s)) = c.fields.last().and_then(|f| f.node.as_ref()) {
                        exposed.insert(s.sval.clone());
                    }
                }
            }
            _ => {}
        }
    }
    let mut copy = s.clone();
    let mut outer = false;
    let _ = correlated::walk_select_scoped(&mut copy, &[], &mut |n, bound| {
        if let Some(N::ColumnRef(c)) = n.node.as_ref() {
            let first = c.fields.first().and_then(|f| match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            });
            outer |= match (first, c.fields.len()) {
                (Some(name), 1) => !exposed.contains(name) && !bound.iter().any(|b| b == name),
                (Some(_), _) => {
                    let q = match c.fields.len() {
                        2 => first,
                        n => c.fields.get(n - 2).and_then(|f| match f.node.as_ref() {
                            Some(N::String(s)) => Some(s.sval.as_str()),
                            _ => None,
                        }),
                    };
                    q.is_none_or(|q| !bound.iter().any(|b| b == q))
                }
                (None, _) => false,
            };
        }
        Ok(())
    });
    outer
}

/// Does `simplify_EXISTS_query` let `s`'s target list go: no set
/// operation, aggregate, grouping set, window function, set-returning
/// target, HAVING, OFFSET or locking clause, and no LIMIT but a positive
/// or NULL constant?
fn exists_simplifies(s: &pg_query::protobuf::SelectStmt) -> bool {
    let limit_ok = match s.limit_count.as_deref() {
        None => true,
        Some(n) if strict_fold::is_null_constant(n) => true,
        Some(n) => matches!(n.node.as_ref(), Some(N::AConst(c))
            if matches!(c.val.as_ref(), Some(pg_query::protobuf::a_const::Val::Ival(i)) if i.ival > 0)),
    };
    let target_srf = s.target_list.iter().any(|t| {
        expr_any(
            t,
            &|n| matches!(n.node.as_ref(), Some(N::FuncCall(f)) if srf_place::is_srf(f)),
        )
    });
    s.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && s.values_lists.is_empty()
        && s.having_clause.is_none()
        && s.limit_offset.is_none()
        && s.locking_clause.is_empty()
        && limit_ok
        && !s
            .group_clause
            .iter()
            .any(|g| matches!(g.node.as_ref(), Some(N::GroupingSet(_))))
        && !has_aggregate(s)
        && !has_window(s)
        && !target_srf
}

/// `testexpr op ANY (...)` as the join qual `convert_testexpr` makes of
/// it: the operator over the test expression and the subquery's output
/// columns, a row's column by column. Nothing is known of an output
/// column, so it proves nothing itself.
fn any_comparison(sl: &pg_query::protobuf::SubLink, test: &Node) -> Node {
    let output = || Node {
        node: Some(N::SetToDefault(Box::default())),
    };
    let rexpr = match test.node.as_ref() {
        Some(N::RowExpr(r)) => Node {
            node: Some(N::RowExpr(Box::new(pg_query::protobuf::RowExpr {
                args: r.args.iter().map(|_| output()).collect(),
                ..Default::default()
            }))),
        },
        _ => output(),
    };
    let name = if sl.oper_name.is_empty() {
        vec![Node {
            node: Some(N::String(pg_query::protobuf::String { sval: "=".into() })),
        }]
    } else {
        sl.oper_name.clone()
    };
    Node {
        node: Some(N::AExpr(Box::new(AExpr {
            kind: AExprKind::AexprOp as i32,
            name,
            lexpr: Some(Box::new(test.clone())),
            rexpr: Some(Box::new(rexpr)),
            location: -1,
        }))),
    }
}

/// An AND's (`all`) or OR's arms: either arm of an AND rejects the row at
/// the top level, so what any proves is proven; otherwise only what every
/// arm does.
fn combine(all: bool, top: bool, arms: Vec<Rels>) -> Rels {
    let mut arms = arms.into_iter();
    let first = arms.next().unwrap_or_default();
    arms.fold(first, |acc, arm| {
        if all && top {
            acc.union(&arm).cloned().collect()
        } else {
            acc.intersection(&arm).cloned().collect()
        }
    })
}

impl Walker<'_> {
    /// `find_nonnullable_rels_walker` over `n`, or over NOT `n`.
    fn walk(&self, n: &Node, top: bool, negated: bool) -> Rels {
        match n.node.as_ref() {
            Some(N::ColumnRef(c)) => self.column(c),
            // A domain's coercion (`CoerceToDomain`) is not looked through,
            // nor a user's cast, whose function need not be strict. Every
            // built-in cast's is.
            Some(N::TypeCast(t)) => {
                let coerced = t.type_name.as_ref().map(type_name_of).is_none_or(|ty| {
                    let element = ty.trim_end_matches("[]");
                    domains::domain_base(element).is_some() || user_casts::casts_to(&ty)
                });
                match t.arg.as_deref() {
                    Some(arg) if !coerced => self.walk(arg, false, false),
                    _ => Rels::new(),
                }
            }
            Some(N::CollateClause(c)) => c
                .arg
                .as_deref()
                .map(|a| self.walk(a, top && !negated, false))
                .unwrap_or_default(),
            Some(N::NamedArgExpr(a)) => self.operand(a.arg.as_deref()),
            Some(N::FuncCall(f)) => self.call(f, top, negated),
            Some(N::BoolExpr(b)) => self.boolean(b, top, negated),
            Some(N::NullTest(t)) => {
                let not_null = t.nulltesttype == NullTestType::IsNotNull as i32;
                self.null_test(t.arg.as_deref(), not_null, top, negated)
            }
            Some(N::BooleanTest(t)) => {
                let rejects_null = match BoolTestType::try_from(t.booltesttype) {
                    Ok(BoolTestType::IsTrue | BoolTestType::IsFalse) => !negated,
                    Ok(BoolTestType::IsNotTrue | BoolTestType::IsNotFalse) => negated,
                    Ok(BoolTestType::IsNotUnknown) => !negated,
                    Ok(BoolTestType::IsUnknown) => negated,
                    _ => false,
                };
                if top && rejects_null {
                    self.operand(t.arg.as_deref())
                } else {
                    Rels::new()
                }
            }
            Some(N::AExpr(e)) => self.operator(e, top, negated),
            _ => Rels::new(),
        }
    }

    /// An argument of a strict function: what it is NULL for.
    fn operand(&self, n: Option<&Node>) -> Rels {
        n.map(|n| self.walk(n, false, false)).unwrap_or_default()
    }

    /// The arguments of a strict function: any one's NULL makes it NULL.
    fn operands(&self, l: Option<&Node>, r: Option<&Node>) -> Rels {
        let mut out = self.operand(l);
        out.extend(self.operand(r));
        out
    }

    fn column(&self, c: &pg_query::protobuf::ColumnRef) -> Rels {
        match classify(self.scopes, self.owner, c) {
            Ref::Outer(alias) => Rels::from([alias]),
            Ref::Bound(_) | Ref::Unknown => Rels::new(),
        }
    }

    /// `pull_up_sublinks_qual_recurse`: what the quals of the semijoins
    /// `n`'s top-level ANDs pull up prove. A NOT EXISTS is an anti join,
    /// whose quals prove nothing above it; any other sublink is left a
    /// SubPlan.
    fn pulled_up(
        &self,
        n: &Node,
        lookup: &dyn Fn(&str) -> Option<TableDef>,
        available: Option<&[String]>,
    ) -> Rels {
        match n.node.as_ref() {
            Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => b
                .args
                .iter()
                .flat_map(|a| self.pulled_up(a, lookup, available))
                .collect(),
            Some(N::SubLink(sl)) => self.semijoin(sl, lookup, available).unwrap_or_default(),
            _ => Rels::new(),
        }
    }

    /// The semijoin `convert_ANY_sublink_to_join` or
    /// `convert_EXISTS_sublink_to_join` makes of `sl`, and what its quals
    /// prove; `None` when it makes none.
    fn semijoin(
        &self,
        sl: &pg_query::protobuf::SubLink,
        lookup: &dyn Fn(&str) -> Option<TableDef>,
        available: Option<&[String]>,
    ) -> Option<Rels> {
        use pg_query::protobuf::SubLinkType;
        let Some(N::SelectStmt(sub)) = sl.subselect.as_deref()?.node.as_ref() else {
            return None;
        };
        match SubLinkType::try_from(sl.sub_link_type).ok()? {
            // An uncorrelated subquery, joined on its test expression,
            // which reads the clause's relations and calls nothing
            // volatile.
            SubLinkType::AnySublink => {
                let test = sl.testexpr.as_deref()?;
                if reads_outer(sub, lookup) || correlated::has_volatile_call(test) {
                    return None;
                }
                self.joins_here(test, self.scopes.len(), available)?;
                Some(self.walk(&any_comparison(sl, test), true, false))
            }
            // The subquery's WHERE is the join's quals: it must read the
            // clause's relations, and nothing else of the subquery may,
            // nor may it call anything volatile. A subquery with a WITH
            // is not flattened.
            SubLinkType::ExistsSublink => {
                if sub.with_clause.is_some() || !exists_simplifies(sub) {
                    return None;
                }
                let quals = sub.where_clause.as_deref()?;
                let from_only = pg_query::protobuf::SelectStmt {
                    from_clause: sub.from_clause.clone(),
                    op: sub.op,
                    ..Default::default()
                };
                if reads_outer(&from_only, lookup) || correlated::has_volatile_call(quals) {
                    return None;
                }
                let mut scopes = self.scopes.to_vec();
                scopes.push(Scope::of(sub, lookup));
                // An expression over the clause's relations alone is typed
                // as the clause's, one over the subquery's own alone over
                // its FROM; one over both is not typed.
                let own = scopes.len() - 1;
                let type_of = |n: &Node| {
                    let refs: Vec<Ref> = column_refs(n)
                        .iter()
                        .map(|c| classify(&scopes, self.owner, c))
                        .collect();
                    if refs.iter().all(|r| matches!(r, Ref::Outer(_))) {
                        (self.type_of)(n)
                    } else if refs.iter().all(|r| matches!(r, Ref::Bound(i) if *i == own)) {
                        optype::type_in_from(&sub.from_clause, n, lookup)
                    } else {
                        None
                    }
                };
                let inner = Walker {
                    owner: self.owner,
                    type_of: &type_of,
                    inlining: RefCell::new(self.inlining.borrow().clone()),
                    scopes: &scopes,
                };
                inner.joins_here(quals, scopes.len() - 1, available)?;
                let mut proven = inner.walk(quals, true, false);
                proven.extend(inner.pulled_up(quals, lookup, available));
                Some(proven)
            }
            _ => None,
        }
    }

    /// Do the references of `quals` let a semijoin be pulled up here: at
    /// least one of the clause's own relations, all of them `available`,
    /// and none of a subquery around the clause, which can be joined to
    /// one level or the other but not both? References at `own` or deeper
    /// are the sublink's own.
    fn joins_here(&self, quals: &Node, own: usize, available: Option<&[String]>) -> Option<()> {
        let mut outer = false;
        let mut refs = column_refs(quals);
        refs.extend(escaping_refs(quals));
        for c in refs {
            match classify(self.scopes, self.owner, &c) {
                Ref::Bound(i) if i >= own => {}
                Ref::Bound(_) => return None,
                Ref::Outer(alias) => {
                    if available.is_some_and(|a| !a.contains(&alias)) {
                        return None;
                    }
                    outer = true;
                }
                Ref::Unknown if available.is_some() => return None,
                Ref::Unknown => {}
            }
        }
        outer.then_some(())
    }

    /// A strict function's arguments. Those a VARIADIC function packs are
    /// elements of an array (`ArrayExpr`), which is not NULL when they are;
    /// an array passed as `VARIADIC array` is an argument as any other.
    /// A call `inline_function` inlines is its body, walked where the call
    /// stands.
    fn call(&self, f: &pg_query::protobuf::FuncCall, top: bool, negated: bool) -> Rels {
        let plain = f.over.is_none()
            && f.agg_filter.is_none()
            && f.agg_order.is_empty()
            && !f.agg_star
            && !f.agg_distinct;
        let Some(name) = func_name(f).filter(|_| plain) else {
            return Rels::new();
        };
        if let Some((key, body)) = self.inlined(&name, f) {
            self.inlining.borrow_mut().push(key);
            let proven = self.walk(&body, top, negated);
            self.inlining.borrow_mut().pop();
            return proven;
        }
        let (strict, packed_from) = correlated::user_strictness(&name).unwrap_or_else(|| {
            (
                builtin_strict(&name, f.args.len()),
                funcsig::variadic_from(&name),
            )
        });
        if !strict {
            return Rels::new();
        }
        let own = match packed_from {
            Some(at) if !f.func_variadic => at,
            _ => f.args.len(),
        };
        f.args
            .iter()
            .take(own)
            .flat_map(|a| self.walk(a, false, false))
            .collect()
    }

    /// The function `name` a call reaches and the expression
    /// `inline_function` replaces the call by: its SQL body with each
    /// parameter the call's argument -- the trailing ones a VARIADIC
    /// function packs an array of them, a left-out one its DEFAULT. `None`
    /// when it is not inlined: not a `LANGUAGE sql` function whose body is
    /// one expression ([`UserFn::inline_body`]), one being inlined already,
    /// an IMMUTABLE or STABLE one whose body calls a VOLATILE function (one
    /// calling only STABLE ones from an IMMUTABLE body is not told apart),
    /// or one whose parameter used more than once is handed an argument
    /// dearer than ten operators, holding a subquery or a VOLATILE call. A
    /// call with named arguments is not served for a user function at all.
    fn inlined(&self, name: &str, f: &pg_query::protobuf::FuncCall) -> Option<(String, Node)> {
        inline_call(name, f, &self.inlining.borrow())
    }

    fn boolean(&self, b: &pg_query::protobuf::BoolExpr, top: bool, negated: bool) -> Rels {
        let all = match BoolExprType::try_from(b.boolop) {
            Ok(BoolExprType::AndExpr) => !negated,
            Ok(BoolExprType::OrExpr) => negated,
            Ok(BoolExprType::NotExpr) => {
                return b
                    .args
                    .first()
                    .map(|a| self.walk(a, top, !negated))
                    .unwrap_or_default();
            }
            _ => return Rels::new(),
        };
        // A constant arm that decides nothing is folded away: TRUE in an
        // AND, FALSE in an OR, and NULL in a top-level OR, where it is as
        // good as FALSE (`find_duplicate_ors`).
        let folded = |a: &Node| {
            constant_bool(a).is_some_and(|v| (v != negated) == all)
                || (top && !all && strict_fold::is_null_constant(a))
        };
        let arms = b
            .args
            .iter()
            .filter(|a| !folded(a))
            .map(|a| self.walk(a, top, negated))
            .collect();
        combine(all, top, arms)
    }

    /// `IS [NOT] NULL`; one over `ROW(...)` is the AND of its fields' tests.
    fn null_test(&self, arg: Option<&Node>, not_null: bool, top: bool, negated: bool) -> Rels {
        if let Some(N::RowExpr(row)) = arg.and_then(|a| a.node.as_ref()) {
            let arms = row
                .args
                .iter()
                .map(|field| {
                    if top && not_null != negated {
                        self.walk(field, false, false)
                    } else {
                        Rels::new()
                    }
                })
                .collect();
            return combine(!negated, top, arms);
        }
        if top && not_null != negated {
            self.operand(arg)
        } else {
            Rels::new()
        }
    }

    fn operator(&self, e: &AExpr, top: bool, negated: bool) -> Rels {
        let (l, r) = (e.lexpr.as_deref(), e.rexpr.as_deref());
        let Ok(kind) = AExprKind::try_from(e.kind) else {
            return Rels::new();
        };
        match kind {
            AExprKind::AexprOp => self.comparison(e, l, r, top, negated),
            // `LIKE`, `ILIKE` and `SIMILAR TO` are the operators `~~`,
            // `~~*` and `~`, their pattern's ESCAPE a function call.
            AExprKind::AexprLike | AExprKind::AexprIlike | AExprKind::AexprSimilar => {
                self.operands(l, r)
            }
            // `ScalarArrayOpExpr` (`is_strict_saop`): an ANY over an empty
            // array is false whatever its operand, which rejects the row
            // only at the top level; an ALL over one is true.
            AExprKind::AexprOpAny | AExprKind::AexprOpAll => {
                let any = (kind == AExprKind::AexprOpAny) != negated;
                let rejects = (any && top) || r.is_some_and(|r| self.non_empty_array(r));
                if rejects && self.strict_operator(e, l, r) {
                    self.operands(l, r)
                } else {
                    Rels::new()
                }
            }
            AExprKind::AexprIn => self.in_list(e, top, negated),
            AExprKind::AexprBetween
            | AExprKind::AexprNotBetween
            | AExprKind::AexprBetweenSym
            | AExprKind::AexprNotBetweenSym => {
                let Some([lo, hi]) = r.and_then(list_items) else {
                    return Rels::new();
                };
                let inside = matches!(kind, AExprKind::AexprBetween | AExprKind::AexprBetweenSym);
                let arms = vec![self.operands(l, Some(lo)), self.operands(l, Some(hi))];
                combine(inside != negated, top, arms)
            }
            // `IS [NOT] DISTINCT FROM NULL` is a null test
            // (`make_nulltest_from_distinct`); any other is not strict.
            AExprKind::AexprDistinct | AExprKind::AexprNotDistinct => {
                let null = |n: Option<&Node>| n.is_some_and(strict_fold::is_null_constant);
                let distinct = kind == AExprKind::AexprDistinct;
                if null(r) {
                    self.null_test(l, distinct, top, negated)
                } else if null(l) {
                    self.null_test(r, distinct, top, negated)
                } else {
                    Rels::new()
                }
            }
            _ => Rels::new(),
        }
    }

    /// An operator's operands. `(a, b) = (c, d)` is the AND of its columns'
    /// comparisons and `<>` their OR (`make_row_comparison_op`), any other
    /// row comparison a `RowCompareExpr`, which proves nothing. One with
    /// TRUE or FALSE is its other operand, or that negated
    /// (`simplify_boolean_equality`).
    fn comparison(
        &self,
        e: &AExpr,
        l: Option<&Node>,
        r: Option<&Node>,
        top: bool,
        negated: bool,
    ) -> Rels {
        let equals = match operator_name(e) {
            Ok("=") => Some(true),
            Ok("<>" | "!=") => Some(false),
            _ => None,
        };
        match (row_fields(l), row_fields(r)) {
            (None, None) => {}
            (Some(ls), Some(rs)) if ls.len() == rs.len() => {
                let Some(equals) = equals else {
                    return Rels::new();
                };
                let arms = ls
                    .iter()
                    .zip(rs)
                    .map(|(l, r)| self.comparison(e, Some(l), Some(r), top, negated))
                    .collect();
                return combine(equals != negated, top, arms);
            }
            _ => return Rels::new(),
        }
        if let Some(equals) = equals {
            let constant = |n: Option<&Node>| n.and_then(constant_bool);
            for (value, other) in [(constant(r), l), (constant(l), r)] {
                if let (Some(value), Some(other)) = (value, other) {
                    return self.walk(other, top, negated != (value != equals));
                }
            }
        }
        if self.strict_operator(e, l, r) {
            self.operands(l, r)
        } else {
            Rels::new()
        }
    }

    /// `x IN (...)` (`transformAExprIn`): two or more members with no
    /// column are one array comparison, each other member a comparison of
    /// its own, the whole their OR -- for NOT IN, their AND. The array is
    /// never empty, so its comparison is strict at any level.
    fn in_list(&self, e: &AExpr, top: bool, negated: bool) -> Rels {
        let (Some(l), Some(items)) = (e.lexpr.as_deref(), e.rexpr.as_deref().and_then(list_items))
        else {
            return Rels::new();
        };
        let arms = items
            .iter()
            .map(|item| self.comparison(e, Some(l), Some(item), top, negated))
            .collect();
        combine(in_is_negated(e) != negated, top, arms)
    }

    /// Is the operator strict (`func_strict` of its function)? Every
    /// built-in one is but an array's `||` (`array_append`,
    /// `array_prepend`, `array_cat`), and a use of a user's is its function
    /// call by now (`user_ops::replacement`).
    fn strict_operator(&self, e: &AExpr, l: Option<&Node>, r: Option<&Node>) -> bool {
        let builtin = match e.name.as_slice() {
            [_] => true,
            [schema, _] => {
                matches!(schema.node.as_ref(), Some(N::String(s)) if s.sval == "pg_catalog")
            }
            _ => false,
        };
        let Ok(op) = operator_name(e) else {
            return false;
        };
        if !builtin || !user_ops::is_builtin(op) {
            return false;
        }
        if op != "||" {
            return true;
        }
        // An untyped literal takes its type from the other operand.
        let scalar = |n: Option<&Node>| {
            n.and_then(|n| (self.type_of)(n))
                .map(|t| funcsig::is_scalar_type(&t))
        };
        let literal = |n: Option<&Node>| n.is_some_and(is_string_literal);
        match (scalar(l), scalar(r)) {
            (Some(l), Some(r)) => l && r,
            (Some(l), None) => l && literal(r),
            (None, Some(r)) => r && literal(l),
            (None, None) => literal(l) && literal(r),
        }
    }

    /// Is an array operand provably not empty (`is_strict_saop`): a literal
    /// with an element, or an `ARRAY[...]` of elements, not of arrays, which
    /// may all be empty?
    fn non_empty_array(&self, n: &Node) -> bool {
        match n.node.as_ref() {
            Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(|a| self.non_empty_array(a)),
            Some(N::AConst(_)) => string_literal(n).is_some_and(|s| {
                s.split_once('{').is_some_and(|(_, body)| {
                    body.contains(|c: char| !matches!(c, '{' | '}') && !c.is_whitespace())
                })
            }),
            Some(N::AArrayExpr(a)) => {
                !a.elements.is_empty()
                    && (a.elements.iter().all(|e| match e.node.as_ref() {
                        Some(N::AConst(_)) => true,
                        Some(N::AArrayExpr(_)) => self.non_empty_array(e),
                        _ => false,
                    }) || a
                        .elements
                        .iter()
                        .any(|e| (self.type_of)(e).is_some_and(|t| funcsig::is_scalar_type(&t))))
            }
            _ => false,
        }
    }
}

/// `inline_function` of a call of the user function `name`: the function's
/// key and the expression the call is replaced by -- its SQL body with each
/// parameter the call's argument, the trailing ones a VARIADIC function
/// packs an array of them, a left-out one its DEFAULT. `None` when it is
/// not inlined: not a `LANGUAGE sql` function whose body is one expression
/// ([`UserFn::inline_body`]), one of `active` (being inlined already), an
/// IMMUTABLE or STABLE one whose body calls a VOLATILE function (one
/// calling only STABLE ones from an IMMUTABLE body is not told apart), a
/// STRICT one whose body holds a construct that is not strict
/// (`contain_nonstrict_functions`) or leaves a parameter unused, or one
/// whose parameter used more than once is handed an argument dearer than
/// ten operators, holding a subquery or a VOLATILE call. A call with named
/// arguments is not served for a user function at all.
pub(crate) fn inline_call(
    name: &str,
    f: &pg_query::protobuf::FuncCall,
    active: &[String],
) -> Option<(String, Node)> {
    if f.args
        .iter()
        .any(|a| matches!(a.node.as_ref(), Some(N::NamedArgExpr(_))))
    {
        return None;
    }
    let u = correlated::user_function_for(name, &f.args)?;
    let sql = u.inline_body.as_deref()?;
    if active.contains(&u.key) {
        return None;
    }
    let parsed = pg_query::parse(sql).ok()?;
    // A name the body's binding left is no parameter, and there is no
    // FROM for it to be a column of.
    if parsed
        .protobuf
        .nodes()
        .iter()
        .any(|(n, ..)| matches!(n, pg_query::NodeRef::ColumnRef(_)))
    {
        return None;
    }
    let body = select_target(&parsed.protobuf)?;
    if !u.volatile && correlated::has_volatile_call(&body) {
        return None;
    }
    let nparams = u.arg_types.len();
    let mut args: Vec<Node> = if u.variadic && !f.func_variadic {
        let fixed = nparams.checked_sub(1)?;
        let packed = f.args.get(fixed..)?.to_vec();
        let mut args = f.args[..fixed].to_vec();
        args.push(Node {
            node: Some(N::AArrayExpr(pg_query::protobuf::AArrayExpr {
                elements: packed,
                location: -1,
            })),
        });
        args
    } else {
        f.args.clone()
    };
    for i in args.len()..nparams {
        let default = u.defaults.get(i)?.as_deref()?;
        let parsed = pg_query::parse(&format!("select {default}")).ok()?;
        args.push(select_target(&parsed.protobuf)?);
    }
    if args.len() != nparams {
        return None;
    }
    let mut uses = vec![0usize; nparams];
    let mut copy = body.clone();
    let _ = walk_expr(&mut copy, &mut |n| {
        if let Some(N::ParamRef(p)) = n.node.as_ref() {
            if let Some(u) = usize::try_from(p.number - 1)
                .ok()
                .and_then(|i| uses.get_mut(i))
            {
                *u += 1;
            }
        }
        Ok(())
    });
    // A STRICT function's body must be strict too, and use every
    // parameter (`inline_function`: "overkill, but an exact analysis is
    // hard").
    if u.strict && (uses.contains(&0) || contain_nonstrict_functions(&body)) {
        return None;
    }
    if uses
        .iter()
        .zip(&args)
        .any(|(&n, arg)| n > 1 && dear_argument(arg))
    {
        return None;
    }
    Some((u.key.clone(), substitute(body, &args)))
}

/// `contain_nonstrict_functions`: does `body` hold a construct that can
/// return non-NULL from a NULL input -- an AND or OR, a CASE, COALESCE,
/// NULLIF, GREATEST / LEAST, IS [NOT] DISTINCT FROM, a null or boolean
/// test, an ARRAY[] or ROW(), a subquery, an aggregate or window call, or
/// a call of a function that is not STRICT?
fn contain_nonstrict_functions(body: &Node) -> bool {
    let mut found = false;
    let mut copy = body.clone();
    let _ = walk_expr(&mut copy, &mut |n| {
        found |= match n.node.as_ref() {
            Some(N::BoolExpr(b)) => b.boolop != BoolExprType::NotExpr as i32,
            Some(
                N::CaseExpr(_)
                | N::CoalesceExpr(_)
                | N::MinMaxExpr(_)
                | N::NullTest(_)
                | N::BooleanTest(_)
                | N::AArrayExpr(_)
                | N::RowExpr(_)
                | N::SubLink(_),
            ) => true,
            Some(N::AExpr(e)) => matches!(
                AExprKind::try_from(e.kind),
                Ok(AExprKind::AexprDistinct | AExprKind::AexprNotDistinct | AExprKind::AexprNullif)
            ),
            Some(N::FuncCall(f)) => {
                let aggregate_or_window = f.over.is_some()
                    || f.agg_star
                    || f.agg_distinct
                    || f.agg_filter.is_some()
                    || !f.agg_order.is_empty();
                aggregate_or_window
                    || func_name(f).is_none_or(|name| {
                        !correlated::user_strictness(&name)
                            .map_or_else(|| builtin_strict(&name, f.args.len()), |(s, _)| s)
                    })
            }
            _ => false,
        };
        Ok(())
    });
    found
}

/// The one target of a parsed `SELECT <expression>`.
fn select_target(parsed: &pg_query::protobuf::ParseResult) -> Option<Node> {
    let Some(N::SelectStmt(sel)) = parsed.stmts.first()?.stmt.as_ref()?.node.as_ref() else {
        return None;
    };
    match sel.target_list.as_slice() {
        [t] => match t.node.as_ref()? {
            N::ResTarget(r) => r.val.as_deref().cloned(),
            _ => None,
        },
        _ => None,
    }
}

/// Is `arg` too dear to evaluate once a use of its parameter
/// (`inline_function`: a subquery, a VOLATILE call, or a cost above ten
/// `cpu_operator_cost`s)? An operator or a built-in function costs one, a
/// user function its `COST`.
fn dear_argument(arg: &Node) -> bool {
    if correlated::has_volatile_call(arg) {
        return true;
    }
    let mut cost = 0.0;
    let mut copy = arg.clone();
    let _ = walk_expr(&mut copy, &mut |n| {
        match n.node.as_ref() {
            Some(N::SubLink(_)) => cost = f64::INFINITY,
            Some(N::AExpr(_)) => cost += 1.0,
            Some(N::FuncCall(f)) => {
                cost += func_name(f)
                    .and_then(|name| correlated::user_function_for(&name, &f.args))
                    .map_or(1.0, |u| u.cost);
            }
            _ => {}
        }
        Ok(())
    });
    cost > 10.0
}

/// `body` with each `$n` the argument `args[n - 1]`. A parameter is first
/// marked by a name no column can have, so a `$n` of the statement's own
/// inside an argument is left alone.
fn substitute(mut body: Node, args: &[Node]) -> Node {
    const MARK: &str = "\0param";
    let _ = walk_expr(&mut body, &mut |n| {
        if let Some(N::ParamRef(p)) = n.node.as_ref() {
            let field = Node {
                node: Some(N::String(pg_query::protobuf::String {
                    sval: format!("{MARK}{}", p.number),
                })),
            };
            *n = Node {
                node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                    fields: vec![field],
                    location: -1,
                })),
            };
        }
        Ok(())
    });
    let _ = walk_expr(&mut body, &mut |n| {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return Ok(());
        };
        let number = match c.fields.as_slice() {
            [f] => match f.node.as_ref() {
                Some(N::String(s)) => s.sval.strip_prefix(MARK).and_then(|d| d.parse().ok()),
                _ => None,
            },
            _ => None,
        };
        if let Some(arg) = number.and_then(|k: usize| args.get(k.checked_sub(1)?)) {
            *n = arg.clone();
        }
        Ok(())
    });
    body
}

fn list_items(n: &Node) -> Option<&[Node]> {
    match n.node.as_ref() {
        Some(N::List(l)) => Some(&l.items),
        _ => None,
    }
}

fn row_fields(n: Option<&Node>) -> Option<&[Node]> {
    match n.and_then(|n| n.node.as_ref()) {
        Some(N::RowExpr(r)) => Some(&r.args),
        _ => None,
    }
}

fn constant_bool(n: &Node) -> Option<bool> {
    match n.node.as_ref() {
        Some(N::AConst(c)) => match c.val.as_ref() {
            Some(pg_query::protobuf::a_const::Val::Boolval(b)) if !c.isnull => Some(b.boolval),
            _ => None,
        },
        _ => None,
    }
}

fn string_literal(n: &Node) -> Option<&str> {
    match n.node.as_ref() {
        Some(N::AConst(c)) => match c.val.as_ref() {
            Some(pg_query::protobuf::a_const::Val::Sval(s)) => Some(s.sval.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn is_string_literal(n: &Node) -> bool {
    string_literal(n).is_some()
}

/// Whether the built-in a call of `name` reaches is STRICT. Its overloads
/// agree for every name but `array_to_string`, whose third argument says
/// what a NULL element reads as.
fn builtin_strict(name: &str, nargs: usize) -> bool {
    if name == "array_to_string" {
        return nargs == 2;
    }
    static STRICT: OnceLock<HashSet<&'static str>> = OnceLock::new();
    STRICT
        .get_or_init(|| {
            let (mut strict, mut loose) = (HashSet::new(), HashSet::new());
            for (name, is_strict) in builtin_strictness() {
                if is_strict { &mut strict } else { &mut loose }.insert(name);
            }
            strict.difference(&loose).copied().collect()
        })
        .contains(name)
}

/// Every built-in function's name and `proisstrict`, an overload a row
/// (aggregates, which a qual cannot call, left out).
fn builtin_strictness() -> impl Iterator<Item = (&'static str, bool)> {
    include_str!("pg15_function_defs.tsv")
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once("FUNCTION pg_catalog.")?;
            let (name, rest) = rest.split_once('(')?;
            // ` LANGUAGE internal\n IMMUTABLE PARALLEL SAFE STRICT\nAS ...`,
            // the attributes' line absent when every one is the default.
            let (_, rest) = rest.split_once("\\n LANGUAGE ")?;
            let attributes = rest.split("\\n").nth(1)?;
            let strict =
                attributes.starts_with(' ') && attributes.split(' ').any(|a| a == "STRICT");
            Some((name.trim_matches('"'), strict))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A join key's operand is strict in its column through operators,
    /// casts and strict calls, and not through COALESCE, CASE, NULLIF or
    /// GREATEST (RP-1393).
    #[test]
    fn strict_join_key_operands() {
        let operand = |sql: &str| -> Node {
            let parsed = pg_query::parse(&format!("select {sql}")).unwrap();
            let Some(N::SelectStmt(sel)) = parsed.protobuf.stmts[0]
                .stmt
                .as_ref()
                .and_then(|n| n.node.as_ref())
            else {
                panic!("{sql}");
            };
            match sel.target_list[0].node.as_ref() {
                Some(N::ResTarget(r)) => r.val.as_deref().unwrap().clone(),
                _ => panic!("{sql}"),
            }
        };
        for strict in ["a", "a + 1", "a::bigint", "length(b)", "abs(a) * 2"] {
            assert!(strict_operand(&operand(strict)), "{strict}");
        }
        for lax in [
            "coalesce(a, 0)",
            "nullif(a, 0)",
            "greatest(a, 1)",
            "case when a > 0 then a else 0 end",
            "coalesce(a, 0) + 1",
            "1",
        ] {
            assert!(!strict_operand(&operand(lax)), "{lax}");
        }
    }

    /// The aliases the WHERE `cond` proves non-NULL over `e` and `s`, where
    /// `s.b` and `e.b` are text and every column named `ar` a text array.
    fn proven(cond: &str) -> Vec<String> {
        let parsed = pg_query::parse(&format!("select 1 from e, s where {cond}")).unwrap();
        let Some(N::SelectStmt(sel)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("{cond}");
        };
        let type_of = |n: &Node| match n.node.as_ref() {
            Some(N::ColumnRef(c)) => match c.fields.last().and_then(|f| f.node.as_ref()) {
                Some(N::String(s)) if s.sval == "ar" => Some("text[]".to_string()),
                Some(N::String(s)) if s.sval == "b" => Some("text".to_string()),
                _ => None,
            },
            _ => None,
        };
        strict_aliases(
            sel.where_clause.as_deref().unwrap(),
            &|_| None,
            &type_of,
            &|_| None,
            None,
        )
    }

    /// A sublink `pull_up_sublinks` makes a semijoin of proves what the
    /// semijoin's quals do; one it leaves a SubPlan, or an anti join,
    /// proves nothing (RP-1431).
    #[test]
    fn a_pulled_up_sublink_proves_what_its_quals_do() {
        assert_eq!(proven("s.b in (select e9.b from e e9)"), ["s"]);
        assert_eq!(proven("s.b < any (select e9.b from e e9)"), ["s"]);
        assert_eq!(
            proven("(s.a, e.b) in (select e9.a, e9.b from e e9)"),
            ["e", "s"]
        );
        assert_eq!(
            proven("exists (select 1 from e e9 where e9.a = s.a)"),
            ["s"]
        );
        assert_eq!(
            proven("e.a > 0 and exists (select 1 where s.a > 0)"),
            ["e", "s"]
        );
        // The subquery's own `s` is not the outer one.
        assert_eq!(proven("exists (select 1 from s where s.a = e.a)"), ["e"]);
        // Pulled up from inside the semijoin's quals, over the outer row.
        assert_eq!(
            proven(
                "exists (select 1 from e e9 where exists (select 1 from e e8 where e8.a = s.a))"
            ),
            ["s"]
        );
        for nothing in [
            "not exists (select 1 from e e9 where e9.a = s.a)",
            "exists (select 1 from e e9 where e9.a = s.a) is true",
            "exists (select 1 from e e9 where e9.a = s.a) or e.a > 0",
            "exists (select 1 from e e9 where e9.a = coalesce(s.a, 0))",
            "exists (select 1 from e e9 where e9.a = s.a limit 0)",
            "exists (select 1 from e e9 where e9.a = s.a offset 1)",
            "exists (select count(*) from e e9 where e9.a = s.a)",
            "exists (select 1 from e e9 where e9.a = s.a union select 1)",
            "exists (with q as (select 1) select 1 from e e9 where e9.a = s.a)",
            "exists (select 1 from e e9 join e e8 on e8.a = s.a where e9.a = s.a)",
            "exists (select 1 from e e9 where e9.a = s.a and random() > 0)",
            // A nested sublink over both levels is not pulled up.
            "exists (select 1 from e e9 where exists \
             (select 1 from e e8 where e8.a = s.a and e8.a = e9.a))",
            "s.b in (select e9.b from e e9 where e9.a = e.a)",
            "coalesce(s.b, '') in (select e9.b from e e9)",
            "s.a <> all (select e9.a from e e9)",
        ] {
            assert!(
                proven(nothing).is_empty(),
                "{nothing}: {:?}",
                proven(nothing)
            );
        }
    }

    /// An outer join's ON pulls a sublink up only over its nullable side.
    #[test]
    fn an_on_sublink_is_pulled_up_over_what_it_may_read() {
        let parsed = pg_query::parse(
            "select 1 from e where exists (select 1 from e e9 where e9.a = e2.a and e9.b = e.b)",
        )
        .unwrap();
        let Some(N::SelectStmt(sel)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!();
        };
        let clause = sel.where_clause.as_deref().unwrap();
        let reach = |available: Option<&[String]>| {
            strict_aliases(clause, &|_| None, &|_| None, &|_| None, available)
        };
        assert_eq!(reach(None), ["e", "e2"]);
        assert_eq!(reach(Some(&["e".into(), "e2".into()])), ["e", "e2"]);
        assert!(reach(Some(&["s".into(), "e2".into()])).is_empty());
        assert!(reach(Some(&[])).is_empty());
    }

    #[test]
    fn array_to_string_is_the_one_name_whose_overloads_disagree() {
        // `select proname from pg_proc group by 1 having bool_or(proisstrict)
        // and not bool_and(proisstrict)` on PostgreSQL 15.20.
        let rows: Vec<(&str, bool)> = builtin_strictness().collect();
        assert!(rows.len() > 2900, "{}", rows.len());
        let strict: HashSet<&str> = rows.iter().filter(|r| r.1).map(|r| r.0).collect();
        let mixed: HashSet<&str> = rows
            .iter()
            .filter(|r| !r.1 && strict.contains(r.0))
            .map(|r| r.0)
            .collect();
        assert_eq!(mixed, HashSet::from(["array_to_string"]));
        for name in ["length", "lpad", "btrim", "make_interval", "like_escape"] {
            assert!(builtin_strict(name, 1), "{name}");
        }
        for name in ["concat", "array_append", "overlaps", "pg_typeof", "nosuch"] {
            assert!(!builtin_strict(name, 1), "{name}");
        }
    }

    #[test]
    fn an_or_proves_what_every_arm_does() {
        assert_eq!(proven("s.b = 'x' or s.a = 1"), ["s"]);
        assert_eq!(proven("(s.b = 'x' and e.a = 1) or s.a = 1"), ["s"]);
        assert_eq!(proven("s.b = 'x' or false"), ["s"]);
        assert!(proven("s.b = 'x' or e.b = 'x'").is_empty());
        assert!(proven("s.b = 'x' or s.b is null").is_empty());
        // NOT turns an AND into an OR, and an OR into an AND.
        assert!(proven("not (s.b = 'x' and e.b = 'x')").is_empty());
        assert_eq!(proven("not (s.b = 'x' or e.b = 'x')"), ["e", "s"]);
    }

    #[test]
    fn below_the_top_level_false_is_not_null() {
        assert_eq!(proven("s.b is not null"), ["s"]);
        assert!(proven("(s.b is not null) = (e.b is not null)").is_empty());
        assert_eq!(proven("s.b = any(e.ar)"), ["e", "s"]);
        assert!(proven("(s.b = any(e.ar)) = (1 > 2)").is_empty());
        assert!(proven("not (s.b = any(e.ar))").is_empty());
        assert!(proven("(s.b = 'x' and e.b = 'x') is true").is_empty());
    }

    #[test]
    fn an_all_is_strict_over_an_array_with_an_element() {
        assert_eq!(proven("s.b <> all('{x}')"), ["s"]);
        assert_eq!(proven("s.b <> all(array['x', 'y'])"), ["s"]);
        assert_eq!(proven("s.b <> all(array[e.b])"), ["s"]);
        assert!(proven("s.b <> all('{}')").is_empty());
        assert!(proven("s.b <> all('[1:0]={}')").is_empty());
        // Arrays of arrays may all be empty.
        assert!(proven("s.b <> all(array[e.ar])").is_empty());
        assert!(proven("s.b <> all(array['{}', e.ar])").is_empty());
    }

    #[test]
    fn concatenation_is_strict_over_scalars() {
        assert_eq!(proven("s.b || 'x' = 'y'"), ["s"]);
        assert_eq!(proven("s.b || e.b = 'y'"), ["e", "s"]);
        assert!(proven("s.ar || 'x' = '{y}'").is_empty());
        assert!(proven("s.b || e.ar = '{y}'").is_empty());
        // A column of an unknown type may be an array.
        assert!(proven("s.c || 'x' = 'y'").is_empty());
        assert!(proven("s.b || e.c = 'y'").is_empty());
    }

    /// A `LANGUAGE sql` function's call is its body where PostgreSQL 15.20
    /// inlines it, and proves what its strictness does where it does not
    /// (RP-1430).
    #[test]
    fn an_inlined_sql_functions_body_is_walked() {
        let sql = |name: &str, args: usize, body: &str, volatile: bool| UserFn {
            name: name.into(),
            volatile,
            immutable: !volatile,
            schema: "public".into(),
            arg_types: vec!["int4".into(); args],
            arg_names: Vec::new(),
            return_type: "int4".into(),
            returns_set: false,
            columns: Vec::new(),
            variadic: false,
            key: name.into(),
            strict: false,
            defaults: vec![None; args],
            cost: 100.0,
            inline_body: Some(body.into()),
        };
        correlated::set_user_functions(vec![
            sql("usql", 1, "select $1 * 2", false),
            sql("ubool", 1, "select $1 > 5", true),
            sql("uisnn", 1, "select $1 is not null", true),
            sql("ucoal", 1, "select coalesce($1, 0)", true),
            sql("uvolbody", 1, "select $1 + (random() * 0)::int", false),
            sql("utwice", 1, "select $1 + $1", true),
            sql("utwo", 2, "select $2 * 2", true),
            sql("uouter", 1, "select usql($1) + 1", true),
            sql(
                "urec",
                1,
                "select case when $1 > 0 then urec($1 - 1) else 0 end",
                true,
            ),
            UserFn {
                inline_body: None,
                ..sql("uplpgsql", 1, "", true)
            },
        ]);
        assert_eq!(proven("usql(s.a) > 5"), ["s"]);
        assert_eq!(proven("ubool(s.a)"), ["s"]);
        assert_eq!(proven("not ubool(s.a)"), ["s"]);
        assert!(proven("ubool(s.a) is not true").is_empty());
        assert_eq!(proven("uisnn(s.a)"), ["s"]);
        assert!(proven("ucoal(s.a) > 5").is_empty());
        assert!(proven("uvolbody(s.a) > 5").is_empty());
        assert_eq!(proven("utwice(s.a) > 5"), ["s"]);
        assert_eq!(proven("utwice(length(s.b)) > 1"), ["s"]);
        assert!(proven("utwice(uplpgsql(s.a)) > 1").is_empty());
        assert_eq!(proven("utwo(e.a, s.a) > 5"), ["s"]);
        assert_eq!(proven("utwo(s.a, e.a) > 5"), ["e"]);
        assert_eq!(proven("uouter(s.a) > 5"), ["s"]);
        assert!(proven("urec(s.a) >= 0").is_empty());
        assert!(proven("usql(s.a) is null").is_empty());
        // A `$n` of the statement's own inside an argument stays itself.
        assert_eq!(proven("usql($1 + s.a) > 5"), ["s"]);
        correlated::set_user_functions(Vec::new());
    }

    #[test]
    fn a_variadic_functions_packed_arguments_prove_nothing() {
        assert_eq!(proven("jsonb_extract_path_text(s.j, e.b) = 'x'"), ["s"]);
        assert_eq!(
            proven("jsonb_extract_path_text(s.j, variadic e.ar) = 'x'"),
            ["e", "s"]
        );
    }
}
