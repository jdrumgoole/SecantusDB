//! The rules `initdb` creates: every view of `system_views.sql` and
//! `information_schema.sql` (PostgreSQL 15.19's own files, vendored beside
//! this module), analysed as `initdb` runs them -- each query as the
//! single-user backend reads it, under `search_path=pg_catalog` until
//! `information_schema.sql` sets its own.

use super::catalog::{Catalog, PG_CATALOG_NAMESPACE};
use super::nodes::{Oid, Query};
use super::parse::{
    analyze_create_rule, analyze_create_view, analyze_view_query, split_initdb_file,
    AnalysisContext,
};
use super::{AnalysisError, RuleTrees};
use pg_query::protobuf::node::Node as N;

const SYSTEM_VIEWS: &str = include_str!("pg15_system_views.sql");
const INFORMATION_SCHEMA: &str = include_str!("pg15_information_schema.sql");

/// One system rule's trees: (relation oid, rule name, trees or why none).
pub type SystemRule = (Oid, String, Result<RuleTrees, AnalysisError>);

/// Analyse every rule the two files create.
pub fn system_rule_trees(cat: &Catalog) -> Vec<SystemRule> {
    let mut out = Vec::new();
    for_each_rule(cat, &mut |ctx, source, index, relid, rule| {
        out.push(match rule {
            None => (
                relid,
                "_RETURN".to_string(),
                analyze_create_view(ctx, source, index, relid),
            ),
            Some(name) => (
                relid,
                name.to_string(),
                analyze_create_rule(ctx, source, index, relid),
            ),
        });
    });
    out
}

/// Every view the two files create, with the query its `_RETURN` rule
/// stores (or why there is none), for `pg_get_viewdef` (RP-798).
pub fn system_view_queries(cat: &Catalog) -> Vec<(Oid, Result<Query, AnalysisError>)> {
    let mut out = Vec::new();
    for_each_rule(cat, &mut |ctx, source, index, relid, rule| {
        if rule.is_none() {
            out.push((relid, analyze_view_query(ctx, source, index, relid)));
        }
    });
    out
}

/// What [`for_each_rule`] calls: with the context `initdb` analyses the
/// statement in, its source and place there, its relation, and a
/// `CREATE RULE`'s name (`None` for a `CREATE VIEW`).
type RuleVisitor<'v> = dyn FnMut(&AnalysisContext<'_>, &str, usize, Oid, Option<&str>) + 'v;

/// Visit every `CREATE VIEW` and `CREATE RULE` of the two files, in order.
fn for_each_rule(cat: &Catalog, visit: &mut RuleVisitor<'_>) {
    let mut path: Vec<Oid> = vec![PG_CATALOG_NAMESPACE];
    for file in [SYSTEM_VIEWS, INFORMATION_SCHEMA] {
        for chunk in split_initdb_file(file) {
            let Ok(parsed) = pg_query::parse(&chunk) else {
                continue;
            };
            for (i, raw) in parsed.protobuf.stmts.iter().enumerate() {
                let (target, rule) = match raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
                    Some(N::VariableSetStmt(v)) if v.name == "search_path" => {
                        path = v
                            .args
                            .iter()
                            .filter_map(|a| match a.node.as_ref() {
                                Some(N::AConst(c)) => match c.val.as_ref() {
                                    Some(pg_query::protobuf::a_const::Val::Sval(s)) => {
                                        cat.namespace_oid(&s.sval)
                                    }
                                    _ => None,
                                },
                                _ => None,
                            })
                            .collect();
                        continue;
                    }
                    Some(N::ViewStmt(v)) => (v.view.as_ref(), None),
                    Some(N::RuleStmt(r)) => (r.relation.as_ref(), Some(r.rulename.as_str())),
                    _ => continue,
                };
                let Some(relid) =
                    target.and_then(|rv| lookup(cat, &path, &rv.schemaname, &rv.relname))
                else {
                    continue;
                };
                let ctx = AnalysisContext {
                    catalog: cat,
                    search_path: path.clone(),
                    temp_namespace: None,
                    allow_system_table_mods: true,
                };
                visit(&ctx, &chunk, i, relid, rule);
            }
        }
    }
}

/// The relation a `CREATE` names: in its schema, or the creation
/// namespace (the path's first).
fn lookup(cat: &Catalog, path: &[Oid], schema: &str, name: &str) -> Option<Oid> {
    let nsp = if schema.is_empty() {
        *path.first()?
    } else {
        cat.namespace_oid(schema)?
    };
    cat.rels_named(name).find(|r| r.nsp == nsp).map(|r| r.oid)
}
