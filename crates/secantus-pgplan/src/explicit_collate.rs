//! Two explicit collations conflict wherever they meet (RP-1755).
//!
//! `assign_collations_walker` (`parse_collate.c`) derives every
//! expression's collation bottom-up: a `COLLATE` clause is EXPLICIT, and
//! an explicit collation rises through every node whose result type is
//! collatable (`||`, a function returning text, a cast to a string type,
//! `COALESCE`, `CASE` ...). Each node merges what its inputs carry, so two
//! different explicit collations are 42P21 at the node where they meet --
//! under a comparison or not, in a query or in a stored expression (a
//! column DEFAULT, a generated column, an index expression, a partition
//! key). This walks the raw tree once, before planning, carrying only the
//! explicit strength: an implicit collation never conflicts with an
//! explicit one, and implicit conflicts stay with the planner, which knows
//! the columns.
//!
//! The location is the second clause's (`merge_collation_state` reports
//! the incoming state's location, which for an explicit one is its
//! `COLLATE`'s). A partition key is analysed with no source text
//! (`transformPartitionSpec`), so it has no position, nor has what ALTER
//! TABLE adds or a domain's CHECK.

use crate::{set_error_location, Error, Result};
use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::{AExprKind, Node};

/// An explicit collation and where its `COLLATE` was written.
type Explicit = Option<(String, i32)>;

/// Raise 42P21 if two explicit collations meet anywhere in `top`, the
/// statement `sql` parsed.
pub(crate) fn check(sql: &str, top: &Node) -> Result<()> {
    // Most statements carry no COLLATE at all, and one cannot conflict:
    // the keyword is in the text of every clause.
    if sql.to_ascii_lowercase().matches("collate").count() < 2 {
        return Ok(());
    }
    Walker { located: true }.stmt(top)
}

struct Walker {
    /// Report a conflict's position (not in a partition key).
    located: bool,
}

/// Is `t` a type whose values carry a collation (a string type)?
fn collatable_type(t: &str) -> bool {
    let t = t.trim().to_ascii_lowercase();
    let base = t.split('(').next().unwrap_or("").trim();
    matches!(
        base,
        "text"
            | "varchar"
            | "character varying"
            | "bpchar"
            | "char"
            | "character"
            | "name"
            | "pg_catalog.text"
            | "pg_catalog.varchar"
            | "pg_catalog.bpchar"
            | "pg_catalog.name"
            | "citext"
    )
}

impl Walker {
    /// `merge_collation_state` over the explicit strength: the first
    /// explicit collation holds; a different one is the error.
    fn merge(&self, into: &mut Explicit, incoming: Explicit) -> Result<()> {
        let Some((name, loc)) = incoming else {
            return Ok(());
        };
        match into {
            None => *into = Some((name, loc)),
            Some((held, _)) if *held != name => {
                if self.located {
                    set_error_location(loc);
                }
                return Err(Error::Sqlstate(
                    "42P21",
                    format!(
                        "collation mismatch between explicit collations \"{held}\" and \"{name}\""
                    ),
                ));
            }
            Some(_) => {}
        }
        Ok(())
    }

    fn one(&self, n: &Option<Box<Node>>) -> Result<Explicit> {
        match n.as_deref() {
            Some(n) => self.expr(n),
            None => Ok(None),
        }
    }

    /// Each node separately, nothing merged (separate expressions).
    fn each(&self, v: &[Node]) -> Result<()> {
        v.iter().try_for_each(|n| self.expr(n).map(drop))
    }

    /// Every node merged into one state.
    fn merged(&self, v: &[Node]) -> Result<Explicit> {
        let mut state = None;
        for n in v {
            let e = self.expr(n)?;
            self.merge(&mut state, e)?;
        }
        Ok(state)
    }

    /// The explicit collation `n` carries up to its parent.
    fn expr(&self, n: &Node) -> Result<Explicit> {
        let Some(inner) = n.node.as_ref() else {
            return Ok(None);
        };
        Ok(match inner {
            N::CollateClause(cc) => {
                // Conflicts inside the argument still count; its collation
                // is then replaced by this clause's.
                self.one(&cc.arg)?;
                let name = crate::collation::clause_name(cc);
                // A collation that does not exist is 42704, raised by the
                // planner.
                crate::collation::resolve(&name)
                    .is_ok()
                    .then_some((name, cc.location))
            }
            N::AExpr(e) => {
                let mut state = self.one(&e.lexpr)?;
                let right = match e.rexpr.as_deref().and_then(|r| r.node.as_ref()) {
                    // `x IN (a, b)`: compared with every element.
                    Some(N::List(l)) => self.merged(&l.items)?,
                    _ => self.one(&e.rexpr)?,
                };
                self.merge(&mut state, right)?;
                let op = e.name.last().and_then(|n| match n.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.as_str()),
                    _ => None,
                });
                let boolean = match AExprKind::try_from(e.kind) {
                    Ok(AExprKind::AexprOp) => op.is_some_and(|op| {
                        matches!(
                            op,
                            "=" | "<>"
                                | "!="
                                | "<"
                                | ">"
                                | "<="
                                | ">="
                                | "~~"
                                | "!~~"
                                | "~~*"
                                | "!~~*"
                                | "~"
                                | "!~"
                                | "~*"
                                | "!~*"
                                | "^@"
                                | "@@"
                        )
                    }),
                    Ok(AExprKind::AexprNullif) => false,
                    _ => true,
                };
                if boolean {
                    None
                } else {
                    state
                }
            }
            N::TypeCast(tc) => {
                let inner = self.one(&tc.arg)?;
                let to_string = tc.type_name.as_ref().is_some_and(|t| {
                    t.array_bounds.is_empty() && collatable_type(&crate::type_name_of(t))
                });
                if to_string {
                    inner
                } else {
                    None
                }
            }
            N::FuncCall(f) => {
                let state = self.merged(&f.args)?;
                self.each(&f.agg_order)?;
                self.one(&f.agg_filter)?;
                if let Some(w) = f.over.as_deref() {
                    self.each(&w.partition_clause)?;
                    self.each(&w.order_clause)?;
                }
                // An explicit collation means a string argument, which picks
                // a string overload where the function has one (`upper`,
                // `substr`; `length` has none).
                let returns_string = crate::func_name(f).is_some_and(|name| {
                    crate::funcsig::is_builtin_function_name(&name)
                        && !crate::funcsig::builtin_returns_all(&name, &|t| !collatable_type(t))
                });
                if returns_string {
                    state
                } else {
                    None
                }
            }
            N::NamedArgExpr(a) => self.one(&a.arg)?,
            N::CoalesceExpr(c) => self.merged(&c.args)?,
            N::MinMaxExpr(m) => self.merged(&m.args)?,
            N::AArrayExpr(a) => self.merged(&a.elements)?,
            N::CaseExpr(c) => {
                self.one(&c.arg)?;
                let mut state = None;
                for w in &c.args {
                    if let Some(N::CaseWhen(cw)) = w.node.as_ref() {
                        self.one(&cw.expr)?;
                        let r = self.one(&cw.result)?;
                        self.merge(&mut state, r)?;
                    }
                }
                let d = self.one(&c.defresult)?;
                self.merge(&mut state, d)?;
                state
            }
            N::BoolExpr(b) => {
                self.merged(&b.args)?;
                None
            }
            N::NullTest(t) => {
                self.one(&t.arg)?;
                None
            }
            N::BooleanTest(t) => {
                self.one(&t.arg)?;
                None
            }
            N::RowExpr(r) => {
                self.each(&r.args)?;
                None
            }
            N::SubLink(sl) => {
                self.one(&sl.testexpr)?;
                if let Some(q) = sl.subselect.as_deref() {
                    self.stmt(q)?;
                }
                None
            }
            N::AIndirection(a) => {
                self.one(&a.arg)?;
                for ind in &a.indirection {
                    if let Some(N::AIndices(idx)) = ind.node.as_ref() {
                        self.one(&idx.lidx)?;
                        self.one(&idx.uidx)?;
                    }
                }
                None
            }
            N::ResTarget(rt) => {
                self.one(&rt.val)?;
                None
            }
            N::SortBy(sb) => {
                self.one(&sb.node)?;
                None
            }
            N::List(l) => {
                self.each(&l.items)?;
                None
            }
            N::GroupingSet(g) => {
                self.each(&g.content)?;
                None
            }
            _ => {
                self.stmt(n)?;
                None
            }
        })
    }

    /// A statement or a clause holding expressions: each expression is a
    /// root of its own.
    fn stmt(&self, n: &Node) -> Result<()> {
        let Some(inner) = n.node.as_ref() else {
            return Ok(());
        };
        let one = |n: &Option<Box<Node>>| self.one(n).map(drop);
        match inner {
            N::SelectStmt(s) => {
                self.each(&s.target_list)?;
                self.each(&s.from_clause)?;
                one(&s.where_clause)?;
                self.each(&s.group_clause)?;
                one(&s.having_clause)?;
                self.each(&s.sort_clause)?;
                self.each(&s.values_lists)?;
                one(&s.limit_offset)?;
                one(&s.limit_count)?;
                if let Some(w) = s.with_clause.as_ref() {
                    self.each(&w.ctes)?;
                }
                if let Some(l) = s.larg.as_deref() {
                    self.stmt(&Node {
                        node: Some(N::SelectStmt(Box::new(l.clone()))),
                    })?;
                }
                if let Some(r) = s.rarg.as_deref() {
                    self.stmt(&Node {
                        node: Some(N::SelectStmt(Box::new(r.clone()))),
                    })?;
                }
            }
            N::CommonTableExpr(c) => one(&c.ctequery)?,
            N::RangeSubselect(r) => one(&r.subquery)?,
            N::RangeFunction(r) => self.each(&r.functions)?,
            N::JoinExpr(j) => {
                one(&j.larg)?;
                one(&j.rarg)?;
                one(&j.quals)?;
            }
            N::InsertStmt(i) => {
                one(&i.select_stmt)?;
                self.each(&i.returning_list)?;
                if let Some(oc) = i.on_conflict_clause.as_deref() {
                    self.each(&oc.target_list)?;
                    one(&oc.where_clause)?;
                }
                if let Some(w) = i.with_clause.as_ref() {
                    self.each(&w.ctes)?;
                }
            }
            N::UpdateStmt(u) => {
                self.each(&u.target_list)?;
                self.each(&u.from_clause)?;
                one(&u.where_clause)?;
                self.each(&u.returning_list)?;
                if let Some(w) = u.with_clause.as_ref() {
                    self.each(&w.ctes)?;
                }
            }
            N::DeleteStmt(d) => {
                self.each(&d.using_clause)?;
                one(&d.where_clause)?;
                self.each(&d.returning_list)?;
                if let Some(w) = d.with_clause.as_ref() {
                    self.each(&w.ctes)?;
                }
            }
            N::ExplainStmt(e) => one(&e.query)?,
            N::CreateStmt(c) => {
                self.each(&c.table_elts)?;
                self.each(&c.constraints)?;
                if let Some(spec) = c.partspec.as_ref() {
                    let unlocated = Walker { located: false };
                    for p in &spec.part_params {
                        if let Some(N::PartitionElem(pe)) = p.node.as_ref() {
                            unlocated.one(&pe.expr)?;
                        }
                    }
                }
            }
            N::ColumnDef(cd) => {
                one(&cd.raw_default)?;
                self.each(&cd.constraints)?;
            }
            N::Constraint(c) => one(&c.raw_expr)?,
            N::IndexStmt(i) => {
                for p in &i.index_params {
                    if let Some(N::IndexElem(e)) = p.node.as_ref() {
                        one(&e.expr)?;
                    }
                }
                one(&i.where_clause)?;
            }
            // ALTER TABLE cooks what it adds with no query text
            // (`AddRelationNewConstraints`), so its conflicts have no
            // position.
            N::AlterTableStmt(a) => Walker { located: false }.each(&a.cmds)?,
            N::AlterTableCmd(c) => one(&c.def)?,
            // A domain's CHECK is cooked with no query text either.
            N::CreateDomainStmt(d) => Walker { located: false }.each(&d.constraints)?,
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflict(sql: &str) -> bool {
        let node = Node {
            node: Some(crate::parse_one(sql).expect("parses")),
        };
        matches!(check(sql, &node), Err(Error::Sqlstate("42P21", _)))
    }

    #[test]
    fn explicit_collations_meet_through_collatable_nodes() {
        assert!(conflict(r#"select 'a' collate "C" || 'b' collate "POSIX""#));
        assert!(conflict(
            r#"select ('a' collate "C" || 'x') < ('b' collate "POSIX")"#
        ));
        assert!(conflict(
            r#"select upper('a' collate "C") || 'b' collate "POSIX""#
        ));
        assert!(conflict(
            r#"select coalesce('a' collate "C", 'b' collate "POSIX")"#
        ));
        assert!(conflict(
            r#"create index on t ((a collate "C" || a collate "POSIX"))"#
        ));
    }

    #[test]
    fn separate_or_non_collatable_results_do_not_meet() {
        assert!(!conflict(r#"select 'a' collate "C", 'b' collate "POSIX""#));
        assert!(!conflict(
            r#"select length('a' collate "C") + length('b' collate "POSIX")"#
        ));
        assert!(!conflict(
            r#"select ('a' collate "C" = 'b') = ('a' collate "POSIX" = 'b')"#
        ));
        assert!(!conflict(
            r#"select row('a' collate "C", 'b' collate "POSIX")"#
        ));
        assert!(!conflict(r#"select 'a' collate "C" || 'b' collate "C""#));
    }
}
