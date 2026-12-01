//! The columns a FROM item shows, each with the relation's column it is,
//! and the two rewrites of a SELECT that need them: a NATURAL join as the
//! USING join parse analysis makes it, and a `*` as the columns it lists
//! (RP-1106).

use super::*;
use pg_query::protobuf::{ColumnRef, CommonTableExpr, JoinType, Node, SelectStmt};

/// A column a FROM item shows by its bare name.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Shown {
    pub(crate) name: String,
    /// The relation and the column of it this is; `None` for a FULL join's
    /// merged column, which is `COALESCE` of both sides'.
    pub(crate) source: Option<(String, String)>,
    /// Its type; empty when it cannot be told.
    pub(crate) pg_type: String,
}

impl Shown {
    /// A reference to the column it is.
    pub(crate) fn reference(&self) -> Option<Node> {
        let (rel, col) = self.source.as_ref()?;
        Some(Node {
            node: Some(N::ColumnRef(ColumnRef {
                fields: vec![string(rel), string(col)],
                location: -1,
            })),
        })
    }
}

fn string(s: &str) -> Node {
    Node {
        node: Some(N::String(pg_query::protobuf::String { sval: s.into() })),
    }
}

/// The relation a `*` is of (`Some(None)` for a bare one); `None` when `n`
/// is no star.
pub(crate) fn star_of(n: &Node) -> Option<Option<&str>> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    match c.fields.as_slice() {
        [s] if matches!(s.node, Some(N::AStar(_))) => Some(None),
        [.., q, s] if matches!(s.node, Some(N::AStar(_))) => match q.node.as_ref() {
            Some(N::String(q)) => Some(Some(q.sval.as_str())),
            _ => None,
        },
        _ => None,
    }
}

/// The name of an unqualified column reference.
pub(crate) fn bare_name(n: &Node) -> Option<&str> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    match c.fields.as_slice() {
        [f] => match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// The one column of `shown` a bare name is.
pub(crate) fn named<'a>(shown: &'a [Shown], name: &str) -> Option<&'a Shown> {
    let mut hits = shown.iter().filter(|c| c.name == name);
    match (hits.next(), hits.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// `n` with each bare column reference qualified (outside sublinks), so
/// that two spellings of one column compare equal.
pub(crate) fn qualified(n: &Node, shown: Option<&[Shown]>) -> Node {
    let mut out = n.clone();
    if let Some(shown) = shown {
        let walked = walk_expr(&mut out, &mut |x| {
            if let Some(c) = bare_name(x).and_then(|name| named(shown, name)) {
                if let Some(r) = c.reference() {
                    *x = r;
                }
            }
            Ok(())
        });
        if walked.is_err() {
            return n.clone();
        }
    }
    out
}

/// The columns `from` shows together, each NATURAL join in it rewritten as
/// a USING join where its columns are known. `None` when they cannot all
/// be listed; the joins that could be are rewritten even so.
pub(crate) fn of_from(
    from: &mut [Node],
    ctes: &[&CommonTableExpr],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<Vec<Shown>> {
    let mut out = Some(Vec::new());
    for item in from {
        let cols = of_item(item, ctes, lookup);
        out = out.zip(cols).map(|(mut all, cols)| {
            all.extend(cols);
            all
        });
    }
    out
}

/// The columns a FROM item shows, as [`of_from`].
pub(crate) fn of_item(
    n: &mut Node,
    ctes: &[&CommonTableExpr],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<Vec<Shown>> {
    if let Some(N::JoinExpr(j)) = n.node.as_mut() {
        let left = j.larg.as_deref_mut().and_then(|l| of_item(l, ctes, lookup));
        let right = j.rarg.as_deref_mut().and_then(|r| of_item(r, ctes, lookup));
        if j.alias.is_some() || j.join_using_alias.is_some() {
            return None;
        }
        return join_columns(j, left?, right?);
    }
    let (refname, renames) = match n.node.as_ref()? {
        N::RangeVar(rv) => (join_removal::shown_name(rv), rv.alias.as_ref()),
        N::RangeSubselect(rs) => (rs.alias.as_ref()?.aliasname.clone(), rs.alias.as_ref()),
        _ => return None,
    };
    let renames = renames
        .map(|a| join_removal::string_names(&a.colnames))
        .unwrap_or_default();
    // Listed under its own names, then renamed.
    let mut leaf = n.clone();
    match leaf.node.as_mut() {
        Some(N::RangeVar(rv)) => rv.alias.iter_mut().for_each(|a| a.colnames.clear()),
        Some(N::RangeSubselect(rs)) => rs.alias.iter_mut().for_each(|a| a.colnames.clear()),
        _ => {}
    }
    let columns = optype::from_item_columns(&leaf, ctes, lookup)?;
    if renames.len() > columns.len() {
        return None;
    }
    Some(
        columns
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let name = renames.get(i).cloned().unwrap_or(c.name);
                Shown {
                    source: Some((refname.clone(), name.clone())),
                    name,
                    pg_type: c.pg_type,
                }
            })
            .collect(),
    )
}

/// A join's columns from its sides' (`transformFromClauseItem`): the
/// merged USING columns, then each side's others. A NATURAL join becomes
/// the USING join of the names both sides show, in the left side's order,
/// or with none of them a join ON TRUE -- unless a pair of them has no
/// common type that can be told, which PostgreSQL may refuse (42804).
fn join_columns(
    j: &mut pg_query::protobuf::JoinExpr,
    left: Vec<Shown>,
    right: Vec<Shown>,
) -> Option<Vec<Shown>> {
    let kind = JoinType::try_from(j.jointype).ok()?;
    let using: Vec<String> = if j.is_natural {
        left.iter()
            .map(|c| c.name.clone())
            .filter(|n| right.iter().any(|c| c.name == *n))
            .collect()
    } else {
        join_removal::string_names(&j.using_clause)
    };
    let mut merged = Vec::new();
    for u in &using {
        let (l, r) = (named(&left, u)?, named(&right, u)?);
        let common = (!l.pg_type.is_empty() && !r.pg_type.is_empty())
            .then(|| optype::select_common(&l.pg_type, &r.pg_type))
            .flatten();
        if j.is_natural && common.is_none() {
            return None;
        }
        // `buildMergedJoinVar`; the side an INNER join's is read from is
        // the uncoerced one.
        let common = common.unwrap_or_default();
        let source = match kind {
            JoinType::JoinFull => None,
            JoinType::JoinRight => r.source.clone(),
            JoinType::JoinInner if l.pg_type != common && r.pg_type == common => r.source.clone(),
            _ => l.source.clone(),
        };
        merged.push(Shown {
            name: u.clone(),
            source,
            pg_type: common,
        });
    }
    if j.is_natural {
        j.is_natural = false;
        if using.is_empty() {
            j.quals = Some(Box::new(Node {
                node: Some(N::AConst(pg_query::protobuf::AConst {
                    isnull: false,
                    val: Some(pg_query::protobuf::a_const::Val::Boolval(
                        pg_query::protobuf::Boolean { boolval: true },
                    )),
                    location: -1,
                })),
            }));
        }
        j.using_clause = using.iter().map(|u| string(u)).collect();
    }
    let others = |side: Vec<Shown>| side.into_iter().filter(|c| !using.contains(&c.name));
    merged.extend(others(left));
    merged.extend(others(right));
    Some(merged)
}

/// `s` with its NATURAL joins as USING joins, and a bare `*` in its select
/// list as the columns it lists, each where the FROM's columns are known;
/// with the columns its FROM shows.
pub(crate) fn resolved(
    s: &SelectStmt,
    ctes: &[&CommonTableExpr],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> SelectStmt {
    let mut out = s.clone();
    let Some(shown) = of_from(&mut out.from_clause, ctes, lookup) else {
        return out;
    };
    let Some(columns) = shown
        .iter()
        .map(|c| c.reference())
        .collect::<Option<Vec<Node>>>()
    else {
        return out;
    };
    let is_star = |t: &Node| {
        matches!(t.node.as_ref(), Some(N::ResTarget(rt))
            if rt.val.as_deref().and_then(star_of) == Some(None))
    };
    out.target_list = std::mem::take(&mut out.target_list)
        .into_iter()
        .flat_map(|t| {
            if !is_star(&t) {
                return vec![t];
            }
            columns
                .iter()
                .map(|c| Node {
                    node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                        val: Some(Box::new(c.clone())),
                        location: -1,
                        ..Default::default()
                    }))),
                })
                .collect()
        })
        .collect();
    out
}
