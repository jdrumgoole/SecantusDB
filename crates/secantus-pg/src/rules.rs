//! `CREATE RULE` on INSERT / UPDATE / DELETE, stored in `__sql_rules__` and
//! listed in `pg_rewrite` / `pg_rules`. The rules themselves are applied by
//! the planner (`secantus_pgplan::rule_rewrite`), which rewrites a statement
//! into the ones PostgreSQL's rewriter produces; this module is their
//! catalog.

use bson::{Bson, Document};
use pgwire::api::results::{Response, Tag};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgcatalog::{Column, TableDef};

use crate::drop_kind::RelKind;
use crate::PgHandler;

thread_local! {
    /// How deep rule rewrites are nested (a rule action whose target has
    /// rules of its own is rewritten in turn).
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) const RULE_COLLECTION: &str = "__sql_rules__";

/// One rule, as `CREATE RULE` planned it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rule {
    pub table: String,
    pub name: String,
    /// `INSERT` / `UPDATE` / `DELETE`.
    pub event: String,
    pub instead: bool,
    /// The WHERE condition, as SQL.
    pub condition: Option<String>,
    /// The action statements, as SQL; empty for `NOTHING`.
    pub actions: Vec<String>,
}

fn rule_key(table: &str, name: &str) -> String {
    format!("{table}/{name}")
}

fn rule_of(d: &Document) -> (Rule, bool, i64) {
    let s = |k: &str| d.get_str(k).unwrap_or_default().to_string();
    (
        Rule {
            table: s("table"),
            name: s("name"),
            event: s("event"),
            instead: d.get_bool("instead").unwrap_or(false),
            condition: d.get_str("where").ok().map(str::to_string),
            actions: d
                .get_array("actions")
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        },
        d.get_bool("enabled").unwrap_or(true),
        d.get_i64("oid").unwrap_or(0),
    )
}

impl PgHandler {
    pub(crate) fn rule_docs(&self) -> Vec<Document> {
        self.type_catalog_docs(RULE_COLLECTION)
            .map(|d| {
                d.iter()
                    .map(|d| Document::clone(d))
                    .collect::<Vec<Document>>()
            })
            .unwrap_or_default()
    }

    /// Does any table have a rule?
    pub(crate) fn any_rules(&self) -> bool {
        !self.rule_docs().is_empty()
    }

    /// Does `table` have any rule?
    pub(crate) fn has_rules(&self, table: &str) -> bool {
        self.rule_docs()
            .iter()
            .any(|d| d.get_str("table") == Ok(table))
    }

    pub(crate) fn create_rule(&self, rule: Rule, replace: bool) -> PgWireResult<Vec<Response>> {
        let is_view = self.views()?.iter().any(|(n, _)| *n == rule.table);
        // `DefineRule` finds the relation first, by name (`RangeVarGetRelid`,
        // outside any expression): before the actions are analysed, and
        // with no position (RP-1217).
        let Some(kind) = self.rule_relation_kind(&rule.table)? else {
            return Err(self.rule_relation_missing(&rule));
        };
        let bare = rule.table.rsplit('.').next().unwrap_or(&rule.table);
        let system = self.system_relid(&rule.table)?;
        // `public.pg_class` is not the catalog, whose key is also bare.
        if system.is_some()
            && self
                .rule_relation_as_written(&rule)
                .is_some_and(|(schema, _)| schema == "public")
        {
            return Err(self.rule_relation_missing(&rule));
        }
        // `transformRuleStmt` opens it with `table_openrv`, which takes
        // neither of these.
        let not_a_table = match kind {
            RelKind::Index => Some("an index"),
            RelKind::CompositeType => Some("a composite type"),
            _ => None,
        };
        if let Some(what) = not_a_table {
            secantus_pgplan::set_error_unpositioned();
            return Err(Self::user_error("42809", format!("\"{bare}\" is {what}")));
        }
        // transformRuleStmt and DefineQueryRewrite's checks come before the
        // rule's name is looked up (RP-282).
        let relid = if is_view {
            Some(self.view_relid(&rule.table))
        } else if kind == RelKind::Sequence {
            Some(self.sequence_relid(&rule.table))
        } else {
            system.or_else(|| self.relation_oid(&rule.table))
        };
        if let Some(r) = relid {
            self.statement_rule_refusal('r', bare, &rule.name, r)?;
        }
        Self::require_rule_relkind(
            bare,
            kind,
            &[RelKind::Table, RelKind::MatView, RelKind::View],
        )?;
        self.refuse_system_catalog(&rule.table)?;
        if rule.event == "SELECT" && !is_view {
            return self.convert_table_to_view(&rule);
        }
        if rule.event == "SELECT" {
            Self::require_return_rule_name(&rule)?;
        }
        let key = rule_key(&rule.table, &rule.name);
        let exists = self
            .rule_docs()
            .iter()
            .any(|d| d.get_str("_id") == Ok(&key));
        if exists && !replace {
            return Err(Self::user_error(
                "42710",
                format!(
                    "rule \"{}\" for relation \"{}\" already exists",
                    rule.name, rule.table
                ),
            ));
        }
        let mut doc = bson::doc! {
            "_id": &key,
            "table": &rule.table,
            "name": &rule.name,
            "event": &rule.event,
            "instead": rule.instead,
            "actions": rule.actions.iter().map(|a| Bson::String(a.clone())).collect::<Vec<_>>(),
            "enabled": true,
            "oid": Self::index_oid(&format!("rule:{key}")),
        };
        if let Some(w) = &rule.condition {
            doc.insert("where", w);
        }
        // Its trees, analysed now as `DefineRule` does (RP-203).
        let trees = match relid {
            Some(r) => self.statement_rule_trees('r', bare, &rule.name, r)?,
            None => None,
        };
        if let Some((qual, action)) = trees {
            doc.insert("ev_qual", qual);
            doc.insert("ev_action", action);
        }
        self.put(RULE_COLLECTION, &key, doc)?;
        Ok(vec![Response::Execution(Tag::new("CREATE RULE"))])
    }

    /// A rule's relation is one of the `allowed` kinds (`DefineQueryRewrite`
    /// and `RangeVarCallbackForRenameRule` each list theirs), else 42809
    /// with `errdetail_relkind_not_supported`'s detail.
    pub(crate) fn require_rule_relkind(
        bare: &str,
        kind: RelKind,
        allowed: &[RelKind],
    ) -> PgWireResult<()> {
        if allowed.contains(&kind) {
            return Ok(());
        }
        let mut info = ErrorInfo::new(
            "ERROR".into(),
            "42809".into(),
            format!("relation \"{bare}\" cannot have rules"),
        );
        info.detail = Some(kind.not_supported_detail());
        Err(PgWireError::UserError(Box::new(info)))
    }

    /// The oid of PostgreSQL's own relation that catalog key `table` names;
    /// `None` for a user's relation.
    fn system_relid(&self, table: &str) -> PgWireResult<Option<i64>> {
        if !self.is_system_catalog(table)? {
            return Ok(None);
        }
        Ok(crate::catalog_meta::system_relation_oid(table))
    }

    /// The session's `allow_system_table_mods`.
    pub(crate) fn allow_system_table_mods(&self) -> bool {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("allow_system_table_mods")
            .is_some_and(|v| v == "on")
    }

    /// `IsSystemRelation` without `allow_system_table_mods`: 42501.
    pub(crate) fn refuse_system_catalog(&self, table: &str) -> PgWireResult<()> {
        let system = self
            .system_relid(table)?
            .and_then(|oid| u32::try_from(oid).ok())
            .is_some_and(secantus_pgplan::nodetostring::is_system_relation);
        if !system || self.allow_system_table_mods() {
            return Ok(());
        }
        Err(Self::user_error(
            "42501",
            format!("permission denied: \"{table}\" is a system catalog"),
        ))
    }

    /// [`Self::relation_kind`], with the indexes constraints make, which
    /// are not stored by name.
    pub(crate) fn rule_relation_kind(&self, key: &str) -> PgWireResult<Option<RelKind>> {
        if let Some(kind) = self.relation_kind(key)? {
            return Ok(Some(kind));
        }
        let (schema, bare) = secantus_pgplan::schemas::split_key(key);
        let index = self.index_relations().iter().any(|ix| {
            ix.name == bare && secantus_pgplan::schemas::split_key(&ix.table.name).0 == schema
        });
        Ok(index.then_some(RelKind::Index))
    }

    /// `DefineQueryRewrite`: an ON SELECT rule is named `_RETURN`, checked
    /// after the action's shape and target list, before the table's
    /// conversion is (RP-1217).
    fn require_return_rule_name(rule: &Rule) -> PgWireResult<()> {
        if rule.name == "_RETURN" {
            return Ok(());
        }
        let bare = rule.table.rsplit('.').next().unwrap_or(&rule.table);
        Err(Self::user_error(
            "42P17",
            format!("view rule for \"{bare}\" must be named \"_RETURN\""),
        ))
    }

    /// `RangeVarGetRelid`'s error for the rule's own relation, which it
    /// raises by name with no position: 3F000 for a schema that does not
    /// exist, else 42P01 naming the relation as the statement wrote it
    /// (`public.t` keeps its schema, which the catalog key drops).
    fn rule_relation_missing(&self, rule: &Rule) -> PgWireError {
        secantus_pgplan::set_error_unpositioned();
        let (schema, relname) = self.rule_relation_as_written(rule).unwrap_or_else(|| {
            match rule.table.rsplit_once('.') {
                Some((s, r)) => (s.to_string(), r.to_string()),
                None => (String::new(), rule.table.clone()),
            }
        });
        if schema.is_empty() {
            return Self::relation_missing(&relname);
        }
        if !self.namespaces().iter().any(|(n, _)| *n == schema) {
            return Self::user_error("3F000", format!("schema \"{schema}\" does not exist"));
        }
        Self::relation_missing(&format!("{schema}.{relname}"))
    }

    /// The rule's `RangeVar` in the running statement's text: `(schema,
    /// relation)`, the schema empty when the name is bare. `None` when the
    /// statement is not in its query string (a PL/pgSQL statement).
    fn rule_relation_as_written(&self, rule: &Rule) -> Option<(String, String)> {
        use pg_query::protobuf::node::Node as N;
        let (source, _) = self
            .statement_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let parsed = pg_query::parse(&source).ok()?;
        let bare = rule.table.rsplit('.').next().unwrap_or(&rule.table);
        parsed.protobuf.stmts.iter().find_map(|raw| {
            match raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
                Some(N::RuleStmt(r)) if r.rulename == rule.name => r
                    .relation
                    .as_ref()
                    .filter(|rv| rv.relname == bare)
                    .map(|rv| (rv.schemaname.clone(), rv.relname.clone())),
                _ => None,
            }
        })
    }

    /// `CREATE RULE "_RETURN" AS ON SELECT TO t DO INSTEAD SELECT ...`:
    /// PostgreSQL 15 turns an EMPTY table with no triggers, indexes or
    /// children into a view, when the SELECT's target list matches its
    /// columns by name and type (`DefineQueryRewrite` / `checkRuleResultList`).
    fn convert_table_to_view(&self, rule: &Rule) -> PgWireResult<Vec<Response>> {
        let table = &rule.table;
        let Some(def) = self.lookup(table) else {
            return Err(Self::relation_missing(table));
        };
        let select = match rule.actions.as_slice() {
            [a] if rule.instead && a.trim_start().to_ascii_uppercase().starts_with("SELECT") => a,
            _ => {
                return Err(Self::user_error(
                    "0A000",
                    "rules on SELECT must have action INSTEAD SELECT".into(),
                ))
            }
        };
        if rule.condition.is_some() {
            return Err(Self::user_error(
                "0A000",
                "event qualifications are not implemented for rules on SELECT".into(),
            ));
        }
        Self::require_return_rule_name(rule)?;
        let quoted = secantus_pgplan::scalar::quote_identifier(table);
        let not_convertible = |why: &str, hint: Option<&str>| {
            let mut info = ErrorInfo::new(
                "ERROR".into(),
                "55000".into(),
                format!("could not convert table \"{table}\" to a view because {why}"),
            );
            info.hint = hint.map(str::to_string);
            PgWireError::UserError(Box::new(info))
        };
        let (_, rows) = self.internal_query(&format!("SELECT 1 FROM {quoted} LIMIT 1"))?;
        if !rows.is_empty() {
            return Err(not_convertible("it is not empty", None));
        }
        if self.has_triggers(table).unwrap_or(false) || !def.foreign_keys.is_empty() {
            return Err(not_convertible(
                "it has triggers",
                Some(
                    "In particular, the table cannot be involved in any foreign key relationships.",
                ),
            ));
        }
        if self
            .index_relations()
            .iter()
            .any(|ix| ix.table.name == *table)
        {
            return Err(not_convertible("it has indexes", None));
        }
        if self
            .all_table_defs()?
            .iter()
            .any(|t| Self::inherited_parents(t).contains(table))
        {
            return Err(not_convertible("it has child tables", None));
        }
        // `checkRuleResultList`: entry by entry against the columns.
        let (fields, _) =
            self.internal_query(&format!("SELECT * FROM ({select}) AS __rule_view LIMIT 0"))?;
        let invalid = |message: String, detail: Option<String>| {
            let mut info = ErrorInfo::new("ERROR".into(), "42P17".into(), message);
            info.detail = detail;
            PgWireError::UserError(Box::new(info))
        };
        for (i, (name, ty)) in fields.iter().enumerate() {
            let Some(col) = def.columns.get(i) else {
                return Err(invalid(
                    "SELECT rule's target list has too many entries".into(),
                    None,
                ));
            };
            if *name != col.name {
                return Err(invalid(
                    format!(
                        "SELECT rule's target entry {} has different column name from column \"{}\"",
                        i + 1,
                        col.name
                    ),
                    Some(format!("SELECT target entry is named \"{name}\".")),
                ));
            }
            let base = |t: &str| t.split('(').next().unwrap_or(t).trim().to_string();
            if base(ty) != base(&col.pg_type) {
                return Err(invalid(
                    format!(
                        "SELECT rule's target entry {} has different type from column \"{}\"",
                        i + 1,
                        col.name
                    ),
                    Some(format!(
                        "SELECT target entry has type {}, but column has type {}.",
                        secantus_pgplan::display_type(ty),
                        secantus_pgplan::display_type(&col.pg_type)
                    )),
                ));
            }
        }
        if fields.len() < def.columns.len() {
            return Err(invalid(
                "SELECT rule's target list has too few entries".into(),
                None,
            ));
        }
        // The relation keeps its oid and row type (DefineQueryRewrite
        // changes its relkind in place), and its rule's trees are the ON
        // SELECT rule's, analysed against the table (RP-203).
        let relid = self.relation_oid(table);
        let reltype = relid.and_then(|r| {
            let (_, rows) = self
                .internal_query(&format!(
                    "select reltype::int8 from pg_class where oid = {r}"
                ))
                .ok()?;
            rows.first()
                .and_then(|row| row.first().cloned().flatten())
                .and_then(|v| crate::bson_i64(&v))
        });
        let bare = table.rsplit('.').next().unwrap_or(table).to_string();
        let trees = match relid {
            Some(r) => self.statement_rule_trees('r', &bare, &rule.name, r)?,
            None => None,
        };
        // The view keeps the table's row type (`DefineQueryRewrite` turns
        // the relation into a view in place), so what names that type stays.
        crate::row_type_depends::keeping_row_type(|| {
            self.execute(self.plan_internal(&format!("DROP TABLE {quoted}"))?, 0)
        })?;
        // The internal CREATE VIEW is its own source while it runs.
        let create = format!("CREATE VIEW {quoted} AS {select}");
        let outer = self.enter_statement_source(&create);
        let made = self
            .plan_internal(&create)
            .and_then(|stmt| self.execute(stmt, 0));
        self.restore_statement_source(outer);
        made?;
        if let (Some(relid), Some(reltype)) = (relid, reltype) {
            self.keep_converted_view(table, relid, reltype, trees)?;
        }
        Ok(vec![Response::Execution(Tag::new("CREATE RULE"))])
    }

    pub(crate) fn drop_rule(
        &self,
        table: &str,
        name: &str,
        written_table: &str,
        if_exists: bool,
    ) -> PgWireResult<Vec<Response>> {
        let key = rule_key(table, name);
        if !self
            .rule_docs()
            .iter()
            .any(|d| d.get_str("_id") == Ok(&key))
        {
            // `get_object_address_relobject` opens the relation first.
            if self.rule_relation_kind(table)?.is_none() {
                if if_exists {
                    let message = format!("relation \"{written_table}\" does not exist, skipping");
                    self.notice("00000", message, None);
                    return Ok(vec![Response::Execution(Tag::new("DROP RULE"))]);
                }
                return Err(Self::relation_missing(table));
            }
            if if_exists {
                // `NameListToString`: the table as written, schema included;
                // the error names the relation it opened.
                let message = format!(
                    "rule \"{name}\" for relation \"{written_table}\" does not exist, skipping"
                );
                self.notice("00000", message, None);
                return Ok(vec![Response::Execution(Tag::new("DROP RULE"))]);
            }
            let message = format!(
                "rule \"{name}\" for relation \"{}\" does not exist",
                secantus_pgplan::schemas::relname_of(table)
            );
            return Err(Self::user_error("42704", message));
        }
        // `check_object_ownership(OBJECT_RULE)`, once the rule is found
        // (RP-1655).
        self.check_owns_relation(table, Some("relation"))?;
        self.delete_type_doc(RULE_COLLECTION, &key)?;
        Ok(vec![Response::Execution(Tag::new("DROP RULE"))])
    }

    /// `ALTER TABLE ... ENABLE / DISABLE RULE name`.
    pub(crate) fn set_rule_enabled(
        &self,
        table: &str,
        name: &str,
        enabled: bool,
    ) -> PgWireResult<()> {
        let key = rule_key(table, name);
        let Some(mut doc) = self
            .rule_docs()
            .into_iter()
            .find(|d| d.get_str("_id") == Ok(&key))
        else {
            return Err(Self::user_error(
                "42704",
                format!("rule \"{name}\" for table \"{table}\" does not exist"),
            ));
        };
        doc.insert("enabled", enabled);
        self.put(RULE_COLLECTION, &key, doc)
    }

    /// A dropped table's rules go with it.
    pub(crate) fn drop_table_rules(&self, table: &str) -> PgWireResult<()> {
        for d in self.rule_docs() {
            if d.get_str("table") == Ok(table) {
                self.delete_type_doc(RULE_COLLECTION, d.get_str("_id").unwrap_or_default())?;
            }
        }
        Ok(())
    }

    /// Run a rewritten statement: each step planned (with the original's
    /// parameters) and executed in order, the original's own step with its
    /// relation's rules not applied again.
    pub(crate) fn run_rule_plan(
        &self,
        p: secantus_pgplan::rule_rewrite::RulePlan,
        max_rows: usize,
    ) -> PgWireResult<Vec<Response>> {
        if DEPTH.with(|d| d.get()) >= 16 {
            return Err(Self::user_error(
                "42P17",
                format!(
                    "infinite recursion detected in rules for relation \"{}\"",
                    p.table
                ),
            ));
        }
        DEPTH.with(|d| d.set(d.get() + 1));
        let out = self.run_rule_steps(&p, max_rows);
        DEPTH.with(|d| d.set(d.get() - 1));
        out
    }

    fn run_rule_steps(
        &self,
        p: &secantus_pgplan::rule_rewrite::RulePlan,
        max_rows: usize,
    ) -> PgWireResult<Vec<Response>> {
        let tz = self.session_timezone();
        let mut tagged: Option<Vec<Response>> = None;
        for (i, (sql, is_original)) in p.steps.iter().enumerate() {
            let plan = || {
                let run = |stmt: &secantus_pgplan::Statement| self.subquery_rows(stmt);
                secantus_pgplan::planning_to_execute(|| {
                    secantus_pgplan::plan_with_session_types_and_subqueries(
                        sql,
                        &|n| self.lookup(n),
                        &p.params,
                        &p.param_types,
                        &tz,
                        Some(&run),
                    )
                })
            };
            let stmt = if *is_original {
                secantus_pgplan::rule_rewrite::with_rules_suppressed(&p.table, plan)
            } else {
                plan()
            }
            .map_err(|e| Self::err(&e))?;
            let responses = if *is_original {
                secantus_pgplan::rule_rewrite::with_rules_suppressed(&p.table, || {
                    self.execute(stmt, max_rows)
                })?
            } else {
                self.execute(stmt, max_rows)?
            };
            if p.tag_step == Some(i) {
                tagged = Some(responses);
            }
        }
        Ok(tagged.unwrap_or_else(|| {
            let tag = match p.kind.as_str() {
                "INSERT" => Tag::new("INSERT").with_oid(0).with_rows(0),
                other => Tag::new(other).with_rows(0),
            };
            vec![Response::Execution(tag)]
        }))
    }

    /// The enabled rules, for the planner.
    pub(crate) fn enabled_rules(&self) -> Vec<secantus_pgplan::rule_rewrite::RuleDef> {
        self.rule_docs()
            .iter()
            .map(rule_of)
            .filter(|(_, enabled, _)| *enabled)
            .map(|(r, _, _)| secantus_pgplan::rule_rewrite::RuleDef {
                table: r.table,
                name: r.name,
                event: r.event,
                instead: r.instead,
                condition: r.condition,
                actions: r.actions,
            })
            .collect()
    }

    /// `pg_rewrite`'s rows for the user rules.
    pub(crate) fn pg_rewrite_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        // The system views' rules as `initdb` leaves them (RP-203), then the
        // database's.
        let mut rows = self.static_rows("pg_rewrite", def);
        let trees = self.system_rule_trees();
        for d in rows.iter_mut() {
            let relid = d.get(f("ev_class")).and_then(crate::bson_i64).unwrap_or(0);
            let name = d.get_str(f("rulename")).unwrap_or_default().to_string();
            if let Some((qual, action)) = trees.get(&(relid, name)) {
                d.insert(f("ev_qual"), qual.as_str());
                d.insert(f("ev_action"), action.as_str());
            }
        }
        let tree = |doc: &Document, d: &mut Document| {
            for k in ["ev_qual", "ev_action"] {
                if let Ok(t) = doc.get_str(k) {
                    d.insert(f(k), t);
                }
            }
        };
        let rule_docs = self.rule_docs();
        let view_docs = self
            .type_catalog_docs(Self::VIEW_COLLECTION)
            .map(|d| {
                d.iter()
                    .map(|d| Document::clone(d))
                    .collect::<Vec<Document>>()
            })
            .unwrap_or_default();
        let user: Vec<Document> =
            rule_docs
                .iter()
                .map(|doc| (doc, rule_of(doc)))
                .map(|(doc, (r, enabled, oid))| {
                    let mut d = Document::new();
                    tree(doc, &mut d);
                    d.insert(f("oid"), Bson::Int64(oid));
                    d.insert(f("rulename"), r.name.as_str());
                    d.insert(
                        f("ev_class"),
                        Bson::Int64(self.relation_oid(&r.table).unwrap_or(0)),
                    );
                    d.insert(
                        f("ev_type"),
                        match r.event.as_str() {
                            "UPDATE" => "2",
                            "INSERT" => "3",
                            "DELETE" => "4",
                            _ => "1",
                        },
                    );
                    d.insert(f("ev_enabled"), if enabled { "O" } else { "D" });
                    d.insert(f("is_instead"), r.instead);
                    d
                })
                // A view IS its `_RETURN` rule, as PostgreSQL records it.
                .chain(
                    self.views()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(view, _)| {
                            let mut d = Document::new();
                            if let Some(doc) = view_docs.iter().find(|v| {
                                v.get_str("view").or_else(|_| v.get_str("_id")) == Ok(view.as_str())
                            }) {
                                tree(doc, &mut d);
                            }
                            d.insert(f("oid"), Bson::Int64(self.view_rule_relid(&view)));
                            d.insert(f("rulename"), "_RETURN");
                            d.insert(f("ev_class"), Bson::Int64(self.view_relid(&view)));
                            d.insert(f("ev_type"), "1");
                            d.insert(f("ev_enabled"), "O");
                            d.insert(f("is_instead"), true);
                            d
                        }),
                )
                // So is a materialized view.
                .chain(self.matviews().unwrap_or_default().into_iter().filter_map(
                    |(name, _, _)| {
                        let mut d = Document::new();
                        if let Some((qual, action)) = self.matview_trees(&name) {
                            d.insert(f("ev_qual"), qual);
                            d.insert(f("ev_action"), action);
                        }
                        d.insert(f("oid"), Bson::Int64(self.view_rule_relid(&name)));
                        d.insert(f("rulename"), "_RETURN");
                        d.insert(f("ev_class"), Bson::Int64(self.relation_oid(&name)?));
                        d.insert(f("ev_type"), "1");
                        d.insert(f("ev_enabled"), "O");
                        d.insert(f("is_instead"), true);
                        Some(d)
                    },
                ))
                .collect();
        rows.extend(user);
        rows
    }

    /// `pg_rules`: each rule's definition as ruleutils prints it.
    pub(crate) fn pg_rules_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        let views = self.views().unwrap_or_default();
        let lookup = |n: &str| self.lookup(n);
        let view_sql = |n: &str| views.iter().find(|(v, _)| v == n).map(|(_, d)| d.clone());
        let cat = secantus_pgplan::ruleutils::Catalog {
            lookup: &lookup,
            view_sql: &view_sql,
        };
        self.rule_docs()
            .iter()
            .map(rule_of)
            .map(|(r, _, _)| {
                if let Some(text) = secantus_pgplan::ruleutils::rule_def(
                    &r.name,
                    &r.table,
                    &r.event,
                    r.instead,
                    r.condition.as_deref(),
                    &r.actions,
                    &cat,
                ) {
                    let mut d = Document::new();
                    d.insert(f("schemaname"), "public");
                    d.insert(f("tablename"), r.table.as_str());
                    d.insert(f("rulename"), r.name.as_str());
                    d.insert(f("definition"), text);
                    return d;
                }
                let condition = r
                    .condition
                    .as_ref()
                    .map(|c| format!("\n   WHERE ({c})"))
                    .unwrap_or_default();
                let kind = if r.instead { "INSTEAD" } else { "" };
                let body = match r.actions.as_slice() {
                    [] => " NOTHING".to_string(),
                    [one] => format!(" {one}"),
                    many => format!(" ({})", many.join("; ")),
                };
                let definition = format!(
                    "CREATE RULE {} AS\n    ON {} TO public.{}{condition} DO {kind}{body};",
                    r.name, r.event, r.table
                );
                let mut d = Document::new();
                d.insert(f("schemaname"), "public");
                d.insert(f("tablename"), r.table.as_str());
                d.insert(f("rulename"), r.name.as_str());
                d.insert(f("definition"), definition);
                d
            })
            .collect()
    }
}

/// `pg_rewrite`.
pub(crate) fn pg_rewrite_def() -> TableDef {
    TableDef::new(
        "pg_rewrite",
        vec![
            Column::new("oid", "oid", false),
            Column::new("rulename", "name", false),
            Column::new("ev_class", "oid", false),
            Column::new("ev_type", secantus_pgplan::QUOTED_CHAR, false),
            Column::new("ev_enabled", secantus_pgplan::QUOTED_CHAR, false),
            Column::new("is_instead", "bool", false),
            Column::new("ev_qual", "pg_node_tree", false),
            Column::new("ev_action", "pg_node_tree", false),
        ],
    )
}

/// `pg_rules`.
pub(crate) fn pg_rules_def() -> TableDef {
    TableDef::new(
        "pg_rules",
        vec![
            Column::new("schemaname", "name", false),
            Column::new("tablename", "name", false),
            Column::new("rulename", "name", false),
            Column::new("definition", "text", false),
        ],
    )
}
