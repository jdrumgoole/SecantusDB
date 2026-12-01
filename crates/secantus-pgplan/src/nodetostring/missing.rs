//! A name that names nothing: how the analysis finds a relation
//! (`namespace.c`), and what `parse_relation.c` / `parse_func.c` raise for a
//! relation, FROM entry or column that is not there (RP-1361).
//!
//! Each is raised as PostgreSQL's error, which refuses the statement. The
//! analysis can tell "missing" from "not known here" because the catalog
//! it reads holds every relation, and a relation whose columns are not all
//! in it is refused when it is opened (`add_rte_for_relation_oid`).

use super::catalog::RECORDOID;
use super::nodefuncs::expr_type;
use super::nodes::*;
use super::parse::{Analyzer, NsItem};
use super::{AnalysisError, R};
use pg_query::protobuf as pb;
use pg_query::protobuf::node::Node as N;

/// `NameListToString` over a column reference's fields.
pub(crate) fn name_list_to_string(fields: &[pb::Node]) -> String {
    fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => s.sval.as_str(),
            _ => "*",
        })
        .collect::<Vec<_>>()
        .join(".")
}

impl Analyzer<'_> {
    /// `LookupNamespaceNoError`: `pg_temp` is the session's temporary
    /// namespace, once it has one.
    pub fn namespace_oid(&self, name: &str) -> Option<Oid> {
        match self.temp_namespace {
            Some(t) if name == "pg_temp" => Some(t),
            _ => self.cat.namespace_oid(name),
        }
    }

    /// The search path for functions, operators, operator classes and
    /// collations, which are never looked for in the temporary namespace.
    pub fn object_path(&self) -> impl Iterator<Item = Oid> + '_ {
        self.path
            .iter()
            .copied()
            .filter(|n| Some(*n) != self.temp_namespace)
    }

    /// `RangeVarGetRelid` with `missing_ok`: `None` for a relation, or a
    /// schema, that does not exist.
    pub fn range_var_get_relid(&self, rv: &pb::RangeVar) -> R<Option<Oid>> {
        if !rv.catalogname.is_empty() && rv.catalogname != self.cat.data.database {
            return Err(AnalysisError::pg(
                "0A000",
                format!(
                    "cross-database references are not implemented: \"{}.{}.{}\"",
                    rv.catalogname, rv.schemaname, rv.relname
                ),
            ));
        }
        let in_namespace = |nsp: Oid| {
            self.cat
                .rels_named(&rv.relname)
                .find(|r| r.nsp == nsp)
                .map(|r| r.oid)
        };
        if !rv.schemaname.is_empty() {
            return Ok(self.namespace_oid(&rv.schemaname).and_then(in_namespace));
        }
        Ok(self.path.iter().copied().find_map(in_namespace))
    }

    /// `parserOpenTable`, as far as finding the relation and refusing a
    /// kind `table_open` does not open.
    pub fn parser_open_table(&self, rv: &pb::RangeVar) -> R<Oid> {
        if let Some(relid) = self
            .range_var_get_relid(rv)
            .map_err(|e| e.at(rv.location))?
        {
            let what = match self.cat.rel(relid).map(|r| r.kind) {
                Some('i' | 'I') => "an index",
                Some('c') => "a composite type",
                _ => return Ok(relid),
            };
            return Err(
                AnalysisError::pg("42809", format!("\"{}\" is {what}", rv.relname)).at(rv.location),
            );
        }
        if !rv.schemaname.is_empty() {
            return Err(AnalysisError::pg(
                "42P01",
                format!(
                    "relation \"{}.{}\" does not exist",
                    rv.schemaname, rv.relname
                ),
            )
            .at(rv.location));
        }
        let e = AnalysisError::pg(
            "42P01",
            format!("relation \"{}\" does not exist", rv.relname),
        )
        .at(rv.location);
        // `isFutureCTE`.
        let future =
            (0..self.depth()).any(|up| self.level_ref(up).future_ctes.contains(&rv.relname));
        Err(if future {
            e.with_detail(format!(
                "There is a WITH item named \"{}\", but it cannot be referenced from this part of the query.",
                rv.relname
            ))
            .with_hint(
                "Use WITH RECURSIVE, or re-order the WITH items to remove forward references.",
            )
        } else {
            e
        })
    }

    /// `regclassin` on a name: unlike a table reference, a missing schema
    /// is its own error. The caller adds the literal's position.
    pub fn regclass_in(&self, names: &[String]) -> R<Oid> {
        let part = |i: usize| {
            names
                .len()
                .checked_sub(i)
                .and_then(|at| names.get(at))
                .cloned()
                .unwrap_or_default()
        };
        if names.len() > 3 {
            return Err(AnalysisError::pg(
                "42601",
                format!(
                    "improper relation name (too many dotted names): {}",
                    names.join(".")
                ),
            ));
        }
        let rv = pb::RangeVar {
            catalogname: part(3),
            schemaname: part(2),
            relname: part(1),
            inh: true,
            ..Default::default()
        };
        if let Some(relid) = self.range_var_get_relid(&rv)? {
            return Ok(relid);
        }
        Err(if rv.schemaname.is_empty() {
            AnalysisError::pg(
                "42P01",
                format!("relation \"{}\" does not exist", rv.relname),
            )
        } else if self.namespace_oid(&rv.schemaname).is_none() {
            AnalysisError::pg(
                "3F000",
                format!("schema \"{}\" does not exist", rv.schemaname),
            )
        } else {
            AnalysisError::pg(
                "42P01",
                format!(
                    "relation \"{}.{}\" does not exist",
                    rv.schemaname, rv.relname
                ),
            )
        })
    }

    /// `searchRangeTableForRel`: the first range table entry, of this level
    /// and then those around it, that the name could have meant: (levels
    /// up, its index from 1).
    fn search_range_table_for_rel(
        &self,
        schemaname: Option<&str>,
        refname: &str,
    ) -> R<Option<(usize, i32)>> {
        let cte = match schemaname {
            None => self.cte_lookup(refname),
            Some(_) => None,
        };
        let relid = match cte {
            Some(_) => None,
            None => self.range_var_get_relid(&pb::RangeVar {
                schemaname: schemaname.unwrap_or_default().to_string(),
                relname: refname.to_string(),
                ..Default::default()
            })?,
        };
        for up in 0..self.depth() {
            for (i, rte) in self.level_ref(up).rtable.iter().enumerate() {
                let named = match &rte.kind {
                    RteKind::Relation { relid: r, .. } => relid == Some(*r),
                    RteKind::Cte {
                        ctename,
                        ctelevelsup,
                        ..
                    } => cte.is_some_and(|(cte_up, _)| {
                        *ctelevelsup as usize + up == cte_up && ctename == refname
                    }),
                    _ => false,
                };
                if named || rte.eref.aliasname == refname {
                    return Ok(Some((up, i as i32 + 1)));
                }
            }
        }
        Ok(None)
    }

    /// `errorMissingRTE`.
    pub fn error_missing_rte(
        &self,
        schemaname: Option<&str>,
        refname: &str,
        location: i32,
    ) -> AnalysisError {
        match self.missing_rte(schemaname, refname, location) {
            Ok(e) | Err(e) => e,
        }
    }

    fn missing_rte(
        &self,
        schemaname: Option<&str>,
        refname: &str,
        location: i32,
    ) -> R<AnalysisError> {
        let Some((up, rtindex)) = self.search_range_table_for_rel(schemaname, refname)? else {
            return Ok(AnalysisError::pg(
                "42P01",
                format!("missing FROM-clause entry for table \"{refname}\""),
            )
            .at(location));
        };
        let rte = &self.level_ref(up).rtable[(rtindex - 1) as usize];
        let aliasname = &rte.eref.aliasname;
        // The relation's own name written where its alias is visible.
        let bad_alias = rte.alias.is_some()
            && aliasname != refname
            && self
                .refname_namespace_item(None, aliasname, location)?
                .is_some_and(|(found_up, idx)| {
                    found_up == up && self.level_ref(up).namespace[idx].rtindex == rtindex
                });
        let e = AnalysisError::pg(
            "42P01",
            format!("invalid reference to FROM-clause entry for table \"{refname}\""),
        )
        .at(location);
        Ok(if bad_alias {
            e.with_hint(format!(
                "Perhaps you meant to reference the table alias \"{aliasname}\"."
            ))
        } else {
            e.with_hint(format!(
                "There is an entry for table \"{aliasname}\", but it cannot be referenced from this part of the query."
            ))
        })
    }

    /// `errorMissingColumn`, its hint from `searchRangeTableForCol` over
    /// this level's range table and those around it (a join's entry only
    /// repeats its sides', and is passed over).
    pub fn error_missing_column(
        &self,
        relname: Option<&str>,
        colname: &str,
        location: i32,
    ) -> AnalysisError {
        let message = match relname {
            Some(r) => format!("column {r}.{colname} does not exist"),
            None => format!("column \"{colname}\" does not exist"),
        };
        let e = AnalysisError::pg("42703", message).at(location);
        let levels = (0..self.depth())
            .rev()
            .map(|up| {
                self.level_ref(up)
                    .rtable
                    .iter()
                    .filter(|rte| !matches!(rte.kind, RteKind::Join { .. }))
                    .map(|rte| (rte.eref.aliasname.clone(), rte.eref.colnames.clone()))
                    .collect()
            })
            .collect();
        match crate::colhint::range_table_hint(levels, relname, colname) {
            Some(h) => e.with_hint(h),
            None => e,
        }
    }

    /// `unknown_attribute`: a field `relref` does not have.
    pub fn unknown_attribute(&self, relref: &Node, attname: &str, location: i32) -> AnalysisError {
        if let Node::Var(v) = relref {
            let up = v.varlevelsup as usize;
            if v.varattno == 0 && up < self.depth() {
                let rte = &self.level_ref(up).rtable[(v.varno - 1) as usize];
                return AnalysisError::pg(
                    "42703",
                    format!("column {}.{attname} does not exist", rte.eref.aliasname),
                )
                .at(location);
            }
        }
        let t = expr_type(self.cat, relref);
        if self.cat.is_complex(t) {
            AnalysisError::pg(
                "42703",
                format!(
                    "column \"{attname}\" not found in data type {}",
                    self.cat.format_type_be(t)
                ),
            )
        } else if t == RECORDOID {
            AnalysisError::pg(
                "42703",
                format!("could not identify column \"{attname}\" in record data type"),
            )
        } else {
            AnalysisError::pg(
                "42809",
                format!(
                    "column notation .{attname} applied to type {}, which is not a composite type",
                    self.cat.format_type_be(t)
                ),
            )
        }
        .at(location)
    }

    /// `check_lateral_ref_ok`, for an item of the level `up`.
    pub fn check_lateral_ref_ok(&self, up: usize, ns: &NsItem, location: i32) -> R<()> {
        if !ns.lateral_only || ns.lateral_ok {
            return Ok(());
        }
        let refname = &ns.names.aliasname;
        let e = AnalysisError::pg(
            "42P10",
            format!("invalid reference to FROM-clause entry for table \"{refname}\""),
        )
        .at(location);
        Err(if self.level_ref(up).target_rtindex == Some(ns.rtindex) {
            e.with_hint(format!(
                    "There is an entry for table \"{refname}\", but it cannot be referenced from this part of the query."
                ))
        } else {
            e.with_detail("The combining JOIN type must be INNER or LEFT for a LATERAL reference.")
        })
    }
}
