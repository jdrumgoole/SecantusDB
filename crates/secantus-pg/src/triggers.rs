//! Triggers: `CREATE` / `DROP TRIGGER`, and firing them around a write.
//!
//! A trigger is stored in `__sql_triggers__` in the Python server's shape
//! (`{_id: "table::name", name, table, timing, event, level, function}`), with
//! the facts that server does not record -- every event, `UPDATE OF` columns,
//! the arguments and the `WHEN` condition -- as extra keys it ignores.
//!
//! Firing follows PostgreSQL: BEFORE ROW triggers run in NAME order over each
//! row after its defaults are applied and before its constraints are checked,
//! and may rewrite it (`RETURN NEW` with changes) or skip it (`RETURN NULL`);
//! AFTER ROW triggers run once the statement's rows are written, where their
//! return value is ignored; STATEMENT triggers run once, even for no rows.

use std::collections::HashMap;

use bson::{Bson, Document};
use pgwire::api::results::{Response, Tag};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgcatalog::TableDef;
use secantus_pgplan::TriggerDef;

use crate::plpgsql_fn::{self, Record, TriggerData};
use crate::{PgHandler, PlHost};

pub(crate) const TRIGGER_COLLECTION: &str = "__sql_triggers__";

/// A constraint trigger's row event, held for COMMIT.
pub(crate) struct DeferredTrigger {
    pub(crate) trg: Document,
    op: String,
    new: Option<Record>,
    old: Option<Record>,
}

fn user_error(code: &str, message: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        code.into(),
        message,
    )))
}

/// A trigger document's events: every one it names, or the Python server's
/// single `event`.
fn events_of(doc: &Document) -> Vec<String> {
    match doc.get_array("events") {
        Ok(a) => a
            .iter()
            .filter_map(|e| e.as_str().map(String::from))
            .collect(),
        Err(_) => doc
            .get_str("event")
            .map(|e| vec![e.to_string()])
            .unwrap_or_default(),
    }
}

fn strings(doc: &Document, key: &str) -> Vec<String> {
    doc.get_array(key)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

impl PgHandler {
    /// Every stored trigger.
    pub(crate) fn trigger_docs(&self) -> PgWireResult<Vec<Document>> {
        Ok(self
            .type_catalog_docs(TRIGGER_COLLECTION)?
            .iter()
            .map(|d| Document::clone(d))
            .collect())
    }

    /// The triggers on `table` for one timing / event / level, in name order.
    fn triggers_for(
        &self,
        table: &str,
        timing: &str,
        event: &str,
        level: &str,
    ) -> PgWireResult<Vec<Document>> {
        let mut out: Vec<Document> = self
            .trigger_docs()?
            .into_iter()
            .filter(|d| {
                d.get_str("table") == Ok(table)
                    && d.get_bool("enabled").unwrap_or(true)
                    && d.get_str("timing") == Ok(timing)
                    && d.get_str("level").unwrap_or("ROW") == level
                    && events_of(d).iter().any(|e| e == event)
            })
            .collect();
        out.sort_by(|a, b| a.get_str("name").ok().cmp(&b.get_str("name").ok()));
        Ok(out)
    }

    /// Does `table` have any trigger at all? The write paths check this
    /// first, so a table without one pays nothing.
    pub(crate) fn has_triggers(&self, table: &str) -> PgWireResult<bool> {
        Ok(self
            .trigger_docs()?
            .iter()
            .any(|d| d.get_str("table") == Ok(table)))
    }

    /// `ALTER TABLE ... ENABLE / DISABLE TRIGGER name | ALL | USER`.
    pub(crate) fn set_trigger_enabled(
        &self,
        table: &str,
        name: Option<&str>,
        enabled: bool,
    ) -> PgWireResult<()> {
        let mut found = false;
        for mut d in self.trigger_docs()? {
            if d.get_str("table") != Ok(table) || name.is_some_and(|n| d.get_str("name") != Ok(n)) {
                continue;
            }
            found = true;
            let id = d.get_str("_id").unwrap_or_default().to_string();
            d.insert("enabled", enabled);
            self.delete_type_doc(TRIGGER_COLLECTION, &id)?;
            self.insert_type_doc(TRIGGER_COLLECTION, &id, d)?;
        }
        match name {
            Some(n) if !found => Err(user_error(
                "42704",
                format!("trigger \"{n}\" for table \"{table}\" does not exist"),
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn create_trigger(&self, def: TriggerDef) -> PgWireResult<()> {
        let is_view = self.views()?.iter().any(|(n, _)| *n == def.table);
        if self.lookup(&def.table).is_none() && !is_view {
            // `CreateTriggerFiringOn`: a composite type is a relation of a
            // kind that takes no trigger.
            if self.relation_kind(&def.table)? == Some(crate::drop_kind::RelKind::CompositeType) {
                return Err(user_error(
                    "42809",
                    format!(
                        "\"{}\" is a composite type",
                        secantus_pgplan::schemas::relname_of(&def.table)
                    ),
                ));
            }
            return Err(user_error(
                "42P01",
                format!("relation \"{}\" does not exist", def.table),
            ));
        }
        // INSTEAD OF is for views only, and a view takes no row-level
        // BEFORE / AFTER trigger (measured on PostgreSQL 14).
        let wrong = |kind: &str, detail: &str| {
            let mut info = ErrorInfo::new(
                "ERROR".into(),
                "42809".into(),
                format!("\"{}\" is a {kind}", def.table),
            );
            info.detail = Some(detail.into());
            PgWireError::UserError(Box::new(info))
        };
        if def.timing == "INSTEAD OF" && !is_view {
            return Err(wrong("table", "Tables cannot have INSTEAD OF triggers."));
        }
        if is_view && def.timing != "INSTEAD OF" && def.level == "ROW" {
            return Err(wrong(
                "view",
                "Views cannot have row-level BEFORE or AFTER triggers.",
            ));
        }
        // `CreateTriggerFiringOn`: the TRIGGER privilege on the relation,
        // after its kind, before the function is looked up (RP-1655).
        let kind = if is_view { "view" } else { "table" };
        let role = self.current_role_name();
        if !self.privilege_held(&role, &def.table, "TRIGGER", kind, false) {
            return Err(user_error(
                "42501",
                format!(
                    "permission denied for {kind} {}",
                    secantus_pgplan::schemas::relname_of(&def.table)
                ),
            ));
        }
        let Some(function) = self.nullary_function(&def.function)? else {
            return Err(user_error(
                "42883",
                format!("function {}() does not exist", def.function),
            ));
        };
        // PostgreSQL checks EXECUTE on the trigger function at CREATE
        // TRIGGER (before its return type).
        if let Ok(fkey) = function.get_str("_id") {
            self.check_function_execute(fkey, &def.function)?;
        }
        if !function.get_bool("returns_trigger").unwrap_or(false) {
            return Err(user_error(
                "42P17",
                format!("function {} must return type trigger", def.function),
            ));
        }
        let key = format!("{}::{}", def.table, def.name);
        self.ensure_collection(TRIGGER_COLLECTION)?;
        let exists = self
            .trigger_docs()?
            .iter()
            .any(|d| d.get_str("_id") == Ok(key.as_str()));
        if exists {
            if !def.replace {
                return Err(user_error(
                    "42710",
                    format!(
                        "trigger \"{}\" for relation \"{}\" already exists",
                        def.name,
                        secantus_pgplan::schemas::relname_of(&def.table)
                    ),
                ));
            }
            self.delete_type_doc(TRIGGER_COLLECTION, &key)?;
        }
        let mut doc = bson::doc! {
            "_id": &key,
            "name": &def.name,
            "table": &def.table,
            "timing": &def.timing,
            "event": def.events.first().cloned().unwrap_or_default(),
            "events": def.events.clone(),
            "level": &def.level,
            "function": &def.function,
            "function_oid": self.function_oid(function.get_str("_id").unwrap_or_default()),
            "args": def.args.clone(),
            "update_columns": def.update_columns.clone(),
        };
        if let Some(n) = &def.transition_new {
            doc.insert("transition_new", n.as_str());
        }
        if let Some(o) = &def.transition_old {
            doc.insert("transition_old", o.as_str());
        }
        if def.constraint {
            doc.insert("constraint", true);
            doc.insert("deferrable", def.deferrable);
            doc.insert("initially_deferred", def.initially_deferred);
        }
        if let Some(when) = &def.when {
            doc.insert("when", when.clone());
        }
        self.insert_type_doc(TRIGGER_COLLECTION, &key, doc)
    }

    /// A trigger's oid, derived from its key so `pg_trigger` and
    /// `pg_get_triggerdef` agree on it.
    pub(crate) fn trigger_oid(doc: &Document) -> i64 {
        Self::index_oid(&format!(
            "trigger:{}",
            doc.get_str("_id").unwrap_or_default()
        )) | 0x0800_0000
    }

    /// The function taking no arguments that `written` (`f` or `schema.f`)
    /// names, as `LookupFuncName` finds it: along the search path when it is
    /// bare.
    pub(crate) fn nullary_function(&self, written: &str) -> PgWireResult<Option<Document>> {
        let path = secantus_pgplan::schemas::routine_search_path();
        let written = match written.strip_prefix("pg_temp.") {
            Some(f) => format!("{}.{f}", self.temp_schema_name()),
            None => written.to_string(),
        };
        Ok(self
            .user_function_docs()?
            .into_iter()
            .filter(|d| d.get_i32("nargs") == Ok(0))
            .filter_map(|d| {
                let rank = secantus_pgplan::schemas::routine_rank(
                    &written,
                    d.get_str("schema").unwrap_or("public"),
                    d.get_str("name").unwrap_or_default(),
                    &path,
                )?;
                Some((rank, d))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, d)| d))
    }

    /// The function a stored trigger runs, by the oid its CREATE recorded:
    /// a rename, another schema, or a function of the same name earlier on
    /// the path does not change it.
    pub(crate) fn trigger_function(&self, trg: &Document) -> PgWireResult<Option<Document>> {
        let Some(oid) = trg.get("function_oid").and_then(crate::bson_i64) else {
            return Ok(None);
        };
        Ok(self
            .user_function_docs()?
            .into_iter()
            .find(|d| self.function_oid(d.get_str("_id").unwrap_or_default()) == oid))
    }

    /// `pg_get_triggerdef(trigger [, pretty])`, NULL where no trigger has the
    /// oid. `memo` holds the statement's triggers by oid.
    pub(crate) fn triggerdef_call(
        &self,
        args: &[Bson],
        memo: &std::cell::OnceCell<HashMap<i64, Document>>,
    ) -> Bson {
        let Some(oid) = args.first().and_then(crate::oid_argument) else {
            return Bson::Null;
        };
        let pretty = match args.get(1) {
            Some(Bson::Null) => return Bson::Null,
            other => matches!(other, Some(Bson::Boolean(true))),
        };
        memo.get_or_init(|| {
            self.trigger_docs()
                .unwrap_or_default()
                .into_iter()
                .map(|t| (Self::trigger_oid(&t), t))
                .collect()
        })
        .get(&oid)
        .map_or(Bson::Null, |t| {
            let text = self.trigger_def(t, pretty);
            Bson::String(secantus_pgplan::stored_names::printed(&text))
        })
    }

    /// The CREATE TRIGGER that makes `t` (`pg_get_triggerdef_worker`).
    fn trigger_def(&self, t: &Document, pretty: bool) -> String {
        let quote = secantus_pgplan::scalar::quote_identifier;
        // ruleutils' order: the TRIGGER_TYPE_* bits, low to high.
        let events = events_of(t);
        let update_columns: Vec<String> = strings(t, "update_columns")
            .iter()
            .map(|c| quote(c))
            .collect();
        let mut parts = Vec::new();
        for e in ["INSERT", "DELETE", "UPDATE", "TRUNCATE"] {
            if events.iter().any(|x| x == e) {
                if e == "UPDATE" && !update_columns.is_empty() {
                    parts.push(format!("UPDATE OF {}", update_columns.join(", ")));
                } else {
                    parts.push(e.to_string());
                }
            }
        }
        let table = t.get_str("table").unwrap_or_default();
        let constraint = t.get_bool("constraint").unwrap_or(false);
        let mut text = format!(
            "CREATE {}TRIGGER {} {} {} ON {}",
            if constraint { "CONSTRAINT " } else { "" },
            quote(t.get_str("name").unwrap_or_default()),
            t.get_str("timing").unwrap_or("BEFORE"),
            parts.join(" OR "),
            secantus_pgplan::ruleutils::rule_table(table, pretty),
        );
        if constraint {
            text.push_str(if t.get_bool("deferrable").unwrap_or(false) {
                if t.get_bool("initially_deferred").unwrap_or(false) {
                    " DEFERRABLE INITIALLY DEFERRED"
                } else {
                    " DEFERRABLE INITIALLY IMMEDIATE"
                }
            } else {
                " NOT DEFERRABLE INITIALLY IMMEDIATE"
            });
        }
        let old_t = t.get_str("transition_old").ok();
        let new_t = t.get_str("transition_new").ok();
        if old_t.is_some() || new_t.is_some() {
            text.push_str(" REFERENCING");
            if let Some(o) = old_t {
                text.push_str(&format!(" OLD TABLE AS {}", quote(o)));
            }
            if let Some(n) = new_t {
                text.push_str(&format!(" NEW TABLE AS {}", quote(n)));
            }
        }
        text.push_str(&format!(
            " FOR EACH {}",
            t.get_str("level").unwrap_or("ROW")
        ));
        if let Ok(when) = t.get_str("when") {
            let shown = self.with_ruleutils_catalog(|cat| {
                secantus_pgplan::ruleutils::trigger_when(table, when, cat, pretty)
            });
            text.push_str(&format!(" WHEN ({})", shown.as_deref().unwrap_or(when)));
        }
        let args: Vec<String> = strings(t, "args")
            .iter()
            .map(|a| secantus_pgplan::scalar::quote_literal(a))
            .collect();
        text.push_str(&format!(
            " EXECUTE FUNCTION {}({})",
            self.trigger_function_text(t),
            args.join(", ")
        ));
        text
    }

    /// A trigger's function as `generate_function_name` prints it: bare where
    /// a bare call would find it.
    fn trigger_function_text(&self, t: &Document) -> String {
        let Ok(Some(f)) = self.trigger_function(t) else {
            return t.get_str("function").unwrap_or_default().to_string();
        };
        let name = f.get_str("name").unwrap_or_default();
        let found = self.nullary_function(name).ok().flatten();
        if found.is_some_and(|d| d.get_str("_id") == f.get_str("_id")) {
            secantus_pgplan::scalar::quote_identifier(name)
        } else {
            secantus_pgplan::schemas::dotted(f.get_str("schema").unwrap_or("public"), name)
        }
    }

    pub(crate) fn drop_trigger(
        &self,
        name: &str,
        table: &str,
        written_table: &str,
        if_exists: bool,
    ) -> PgWireResult<()> {
        if self.lookup(table).is_none() && !self.views()?.iter().any(|(n, _)| n == table) {
            if if_exists {
                self.notice(
                    "00000",
                    format!("relation \"{written_table}\" does not exist, skipping"),
                    None,
                );
                return Ok(());
            }
            return Err(user_error(
                "42P01",
                format!("relation \"{table}\" does not exist"),
            ));
        }
        let key = format!("{table}::{name}");
        let exists = self
            .trigger_docs()?
            .iter()
            .any(|d| d.get_str("_id") == Ok(key.as_str()));
        if !exists {
            let table = secantus_pgplan::schemas::relname_of(table);
            if if_exists {
                // `NameListToString`: the table as written, schema included.
                self.notice(
                    "00000",
                    format!(
                        "trigger \"{name}\" for relation \"{written_table}\" does not exist, skipping"
                    ),
                    None,
                );
                return Ok(());
            }
            return Err(user_error(
                "42704",
                format!("trigger \"{name}\" for table \"{table}\" does not exist"),
            ));
        }
        // `check_object_ownership(OBJECT_TRIGGER)`, once the trigger is
        // found (RP-1655).
        self.check_owns_relation(table, Some("relation"))?;
        self.delete_type_doc(TRIGGER_COLLECTION, &key)
    }

    /// Remove every trigger on `table` -- a dropped table takes its
    /// triggers with it.
    pub(crate) fn drop_table_triggers(&self, table: &str) -> PgWireResult<()> {
        for d in self.trigger_docs()? {
            if d.get_str("table") == Ok(table) {
                if let Ok(id) = d.get_str("_id") {
                    self.delete_type_doc(TRIGGER_COLLECTION, id)?;
                }
            }
        }
        self.drop_table_rules(table)
    }

    /// The triggers that call the function `oid`, for DROP FUNCTION's
    /// dependency check.
    pub(crate) fn triggers_calling(&self, oid: i64) -> PgWireResult<Vec<Document>> {
        Ok(self
            .trigger_docs()?
            .into_iter()
            .filter(|d| d.get("function_oid").and_then(crate::bson_i64) == Some(oid))
            .collect())
    }

    /// A column's type as a trigger's record field has it: the column's
    /// domain where it is of one (`atttypid`), so an assignment to the
    /// field coerces into the domain (RP-670) and `pg_typeof(new.a)` is
    /// the domain, as on PostgreSQL.
    fn field_type(c: &secantus_pgcatalog::Column) -> String {
        match c.extra.get_str("domain_type") {
            Ok(d) if secantus_pgplan::domains::user_domain(d).is_some() => d.to_string(),
            _ => c.pg_type.clone(),
        }
    }

    /// A stored row as the record a trigger sees.
    pub(crate) fn row_record(&self, def: &TableDef, row: &Document) -> PgWireResult<Record> {
        let tz = self.session_timezone();
        let mut columns = Vec::with_capacity(def.columns.len());
        let mut values = Vec::with_capacity(def.columns.len());
        for c in &def.columns {
            let wire = self
                .user_wire_type(&c.pg_type)
                .unwrap_or_else(|| crate::wire_type(&c.pg_type));
            let v = crate::resolve_cell(row, &c.field(), None, &wire, &tz)?;
            columns.push((c.name.clone(), Self::field_type(c)));
            values.push(v.unwrap_or(Bson::Null));
        }
        Ok(Record { columns, values })
    }

    /// A trigger's returned record as a row to store, cast to each column's
    /// type as an assignment would be.
    fn record_row(def: &TableDef, rec: Record) -> PgWireResult<Document> {
        let names: Vec<String> = def.columns.iter().map(|c| c.name.clone()).collect();
        let mut values = Vec::with_capacity(names.len());
        for n in &names {
            let i = rec.columns.iter().position(|(c, _)| c == n);
            values.push(i.map(|i| rec.values[i].clone()).unwrap_or(Bson::Null));
        }
        secantus_pgplan::insert_row(def, &names, true, values).map_err(|e| Self::err(&e))
    }

    /// Run one trigger function. `Ok(None)` is `RETURN NULL`.
    fn run_trigger(
        &self,
        trg: &Document,
        op: &str,
        new: Option<Record>,
        old: Option<Record>,
    ) -> PgWireResult<Option<Record>> {
        let function = trg.get_str("function").unwrap_or_default();
        let doc = self
            .trigger_function(trg)?
            .ok_or_else(|| user_error("42883", format!("function {function}() does not exist")))?;
        let source = crate::plpgsql_create_sql(&doc);
        let table = trg.get_str("table").unwrap_or_default();
        let row_type = if new.is_none() && old.is_none() {
            self.lookup(table)
                .map(|def| {
                    def.columns
                        .iter()
                        .map(|c| (c.name.clone(), Self::field_type(c)))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let data = TriggerData {
            new,
            old,
            op: op.to_string(),
            name: trg.get_str("name").unwrap_or_default().to_string(),
            table: trg.get_str("table").unwrap_or_default().to_string(),
            when: trg.get_str("timing").unwrap_or_default().to_string(),
            level: trg.get_str("level").unwrap_or("ROW").to_string(),
            args: strings(trg, "args"),
            row_type,
        };
        // `compute_function_hashkey` keys a trigger's compile by its oid.
        let data_key = format!("{}.{}", data.table, data.name);
        let outcome = self.with_transition_tables(trg, || {
            self.with_call_depth(|| {
                plpgsql_fn::run(
                    &source,
                    plpgsql_fn::Invocation {
                        args: &[],
                        arg_types: &[],
                        trigger: Some(data),
                        returns_set: false,
                        out_params: &[],
                        procedure: false,
                        nonatomic: false,
                        catalog_row: self.catalog_row(&doc),
                        return_type: None,
                        compile_key: crate::trigger_compile_key(&data_key),
                    },
                    &PlHost { h: self },
                )
                .map_err(crate::wire_pl_error)
            })
        })?;
        let row = match outcome {
            plpgsql_fn::Outcome::Record(r) => r,
            _ => None,
        };
        Ok(row)
    }

    /// Does a row trigger's `WHEN` condition hold? Evaluated by the same
    /// interpreter, as a function returning the row when it does.
    fn when_holds(
        &self,
        trg: &Document,
        op: &str,
        new: &Option<Record>,
        old: &Option<Record>,
    ) -> PgWireResult<bool> {
        let Ok(cond) = trg.get_str("when") else {
            return Ok(true);
        };
        let row = if op == "DELETE" { "OLD" } else { "NEW" };
        let sql = format!(
            "CREATE FUNCTION secantus_trigger_when() RETURNS trigger AS $secantus_when$ \
             BEGIN IF ({cond}) THEN RETURN {row}; END IF; RETURN NULL; END \
             $secantus_when$ LANGUAGE plpgsql"
        );
        let data = TriggerData {
            new: new.clone(),
            old: old.clone(),
            op: op.to_string(),
            name: trg.get_str("name").unwrap_or_default().to_string(),
            table: trg.get_str("table").unwrap_or_default().to_string(),
            when: trg.get_str("timing").unwrap_or_default().to_string(),
            level: "ROW".to_string(),
            args: Vec::new(),
            row_type: Vec::new(),
        };
        let outcome = plpgsql_fn::run(
            &sql,
            plpgsql_fn::Invocation {
                args: &[],
                arg_types: &[],
                trigger: Some(data),
                returns_set: false,
                out_params: &[],
                procedure: false,
                nonatomic: false,
                catalog_row: None,
                return_type: None,
                compile_key: String::new(),
            },
            &PlHost { h: self },
        )
        .map_err(crate::wire_pl_error)?;
        Ok(matches!(outcome, plpgsql_fn::Outcome::Record(Some(_))))
    }

    /// Fire the STATEMENT triggers for one timing and event.
    pub(crate) fn fire_statement_triggers(
        &self,
        table: &str,
        timing: &str,
        event: &str,
    ) -> PgWireResult<()> {
        // A MERGE fires its target's statement triggers itself, once per
        // action type, rather than once per row action it runs.
        if crate::merge::statement_triggers_suppressed(table) {
            return Ok(());
        }
        for trg in self.triggers_for(table, timing, event, "STATEMENT")? {
            // A statement trigger's WHEN reads no row, so it is a plain
            // boolean expression.
            if let Ok(cond) = trg.get_str("when") {
                let out = plpgsql_fn::Host::query(
                    &PlHost { h: self },
                    &format!("SELECT ({cond})::boolean"),
                    &[],
                    &[],
                )
                .map_err(crate::wire_pl_error)?;
                if out.rows.first().and_then(|r| r.first()) != Some(&Bson::Boolean(true)) {
                    continue;
                }
            }
            self.run_trigger(&trg, event, None, None)?;
        }
        Ok(())
    }

    /// BEFORE INSERT ROW: each row through the table's triggers in turn.
    /// A row a trigger answers NULL for is dropped.
    pub(crate) fn before_insert_rows(
        &self,
        def: &TableDef,
        rows: Vec<Document>,
    ) -> PgWireResult<Vec<Document>> {
        Ok(self
            .before_insert_rows_from(def, rows)?
            .into_iter()
            .map(|(_, row)| row)
            .collect())
    }

    /// `before_insert_rows`, each row kept with the index of the row it
    /// came from.
    pub(crate) fn before_insert_rows_from(
        &self,
        def: &TableDef,
        rows: Vec<Document>,
    ) -> PgWireResult<Vec<(usize, Document)>> {
        let triggers = self.triggers_for(&def.name, "BEFORE", "INSERT", "ROW")?;
        if triggers.is_empty() {
            return Ok(rows.into_iter().enumerate().collect());
        }
        let mut out = Vec::with_capacity(rows.len());
        'rows: for (i, row) in rows.into_iter().enumerate() {
            let mut rec = self.row_record(def, &row)?;
            let mut changed = false;
            for trg in &triggers {
                let new = Some(rec.clone());
                if !self.when_holds(trg, "INSERT", &new, &None)? {
                    continue;
                }
                match self.run_trigger(trg, "INSERT", new, None)? {
                    Some(r) => {
                        changed |= r.values != rec.values;
                        rec = r;
                    }
                    None => continue 'rows,
                }
            }
            out.push((
                i,
                if changed {
                    Self::record_row(def, rec)?
                } else {
                    row
                },
            ));
        }
        Ok(out)
    }

    /// AFTER INSERT ROW, over the rows as written.
    pub(crate) fn after_insert_rows(&self, def: &TableDef, rows: &[Document]) -> PgWireResult<()> {
        self.note_transition(&def.name, rows.to_vec(), Vec::new());
        let triggers = self.triggers_for(&def.name, "AFTER", "INSERT", "ROW")?;
        for row in rows {
            if triggers.is_empty() {
                break;
            }
            let new = Some(self.row_record(def, row)?);
            for trg in &triggers {
                if self.when_holds(trg, "INSERT", &new, &None)? {
                    self.fire_after_row(trg, "INSERT", new.clone(), None)?;
                }
            }
        }
        Ok(())
    }

    /// Does an `UPDATE OF cols` trigger apply to an UPDATE assigning
    /// `targets` (column names)?
    fn update_of_applies(trg: &Document, targets: &[String]) -> bool {
        let cols = strings(trg, "update_columns");
        cols.is_empty() || cols.iter().any(|c| targets.contains(c))
    }

    /// BEFORE UPDATE ROW for one row: `Ok(None)` skips it, otherwise the
    /// row to write (unchanged when no trigger touched it).
    pub(crate) fn before_update_row(
        &self,
        def: &TableDef,
        targets: &[String],
        old_row: &Document,
        new_row: Document,
    ) -> PgWireResult<Option<Document>> {
        let triggers = self.triggers_for(&def.name, "BEFORE", "UPDATE", "ROW")?;
        if triggers.is_empty() {
            return Ok(Some(new_row));
        }
        let old = Some(self.row_record(def, old_row)?);
        let mut rec = self.row_record(def, &new_row)?;
        let mut changed = false;
        for trg in &triggers {
            if !Self::update_of_applies(trg, targets) {
                continue;
            }
            let new = Some(rec.clone());
            if !self.when_holds(trg, "UPDATE", &new, &old)? {
                continue;
            }
            match self.run_trigger(trg, "UPDATE", new, old.clone())? {
                Some(r) => {
                    changed |= r.values != rec.values;
                    rec = r;
                }
                None => return Ok(None),
            }
        }
        if !changed {
            return Ok(Some(new_row));
        }
        // The row keeps its key: the rebuilt row carries every column.
        let mut rebuilt = Self::record_row(def, rec)?;
        for (k, v) in old_row {
            if k == "_id" || k.starts_with("_id.") {
                rebuilt.insert(k.clone(), v.clone());
            }
        }
        Ok(Some(rebuilt))
    }

    /// AFTER UPDATE ROW over `(old, new)` pairs.
    pub(crate) fn after_update_rows(
        &self,
        def: &TableDef,
        targets: &[String],
        pairs: &[(Document, Document)],
    ) -> PgWireResult<()> {
        self.note_transition(
            &def.name,
            pairs.iter().map(|(_, n)| n.clone()).collect(),
            pairs.iter().map(|(o, _)| o.clone()).collect(),
        );
        let triggers = self.triggers_for(&def.name, "AFTER", "UPDATE", "ROW")?;
        if triggers.is_empty() {
            return Ok(());
        }
        for (old_row, new_row) in pairs {
            let old = Some(self.row_record(def, old_row)?);
            let new = Some(self.row_record(def, new_row)?);
            for trg in &triggers {
                if Self::update_of_applies(trg, targets)
                    && self.when_holds(trg, "UPDATE", &new, &old)?
                {
                    self.fire_after_row(trg, "UPDATE", new.clone(), old.clone())?;
                }
            }
        }
        Ok(())
    }

    /// BEFORE DELETE ROW: does the row survive to be deleted?
    pub(crate) fn before_delete_row(&self, def: &TableDef, row: &Document) -> PgWireResult<bool> {
        let triggers = self.triggers_for(&def.name, "BEFORE", "DELETE", "ROW")?;
        if triggers.is_empty() {
            return Ok(true);
        }
        let old = Some(self.row_record(def, row)?);
        for trg in &triggers {
            if !self.when_holds(trg, "DELETE", &None, &old)? {
                continue;
            }
            if self
                .run_trigger(trg, "DELETE", None, old.clone())?
                .is_none()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// AFTER DELETE ROW over the deleted rows.
    pub(crate) fn after_delete_rows(&self, def: &TableDef, rows: &[Document]) -> PgWireResult<()> {
        self.note_transition(&def.name, Vec::new(), rows.to_vec());
        let triggers = self.triggers_for(&def.name, "AFTER", "DELETE", "ROW")?;
        if triggers.is_empty() {
            return Ok(());
        }
        for row in rows {
            let old = Some(self.row_record(def, row)?);
            for trg in &triggers {
                if self.when_holds(trg, "DELETE", &None, &old)? {
                    self.fire_after_row(trg, "DELETE", None, old.clone())?;
                }
            }
        }
        Ok(())
    }

    /// A write to a view with `INSTEAD OF` row triggers: each row the
    /// statement names goes to the triggers (in name order) instead of to
    /// any table; a row counts when every trigger returned non-NULL.
    pub(crate) fn run_instead_of(
        &self,
        io: secantus_pgplan::instead_of::InsteadOf,
    ) -> PgWireResult<Vec<Response>> {
        let q = secantus_pgplan::scalar::quote_identifier;
        let (view_cols, _) =
            self.internal_query(&format!("SELECT * FROM {} LIMIT 0", q(&io.view)))?;
        let width = view_cols.len();
        let (_, rows) = self.internal_query(&io.query_sql)?;
        let triggers = self.triggers_for(&io.view, "INSTEAD OF", &io.event, "ROW")?;
        self.fire_statement_triggers(&io.view, "BEFORE", &io.event)?;
        let record = |values: Vec<Bson>| Record {
            columns: view_cols.clone(),
            values,
        };
        let mut count = 0usize;
        for row in rows {
            let row: Vec<Bson> = row.into_iter().map(|v| v.unwrap_or(Bson::Null)).collect();
            let (new, old) = match io.event.as_str() {
                "INSERT" => {
                    let mut values = vec![Bson::Null; width];
                    for (i, v) in row.into_iter().enumerate() {
                        let slot = match io.columns.get(i) {
                            Some(name) => view_cols
                                .iter()
                                .position(|(c, _)| c == name)
                                .ok_or_else(|| {
                                    user_error(
                                        "42703",
                                        format!(
                                            "column \"{name}\" of relation \"{}\" does not exist",
                                            io.view
                                        ),
                                    )
                                })?,
                            None if io.columns.is_empty() && i < width => i,
                            None => {
                                return Err(user_error(
                                    "42601",
                                    "INSERT has more expressions than target columns".into(),
                                ))
                            }
                        };
                        values[slot] = v;
                    }
                    (Some(record(values)), None)
                }
                "UPDATE" => {
                    let old: Vec<Bson> = row[..width.min(row.len())].to_vec();
                    let mut new = old.clone();
                    for (name, v) in io.columns.iter().zip(row.iter().skip(width)) {
                        let slot =
                            view_cols
                                .iter()
                                .position(|(c, _)| c == name)
                                .ok_or_else(|| {
                                    user_error(
                                        "42703",
                                        format!(
                                            "column \"{name}\" of relation \"{}\" does not exist",
                                            io.view
                                        ),
                                    )
                                })?;
                        new[slot] = v.clone();
                    }
                    (Some(record(new)), Some(record(old)))
                }
                _ => (None, Some(record(row))),
            };
            let mut kept = true;
            for trg in &triggers {
                if self
                    .run_trigger(trg, &io.event, new.clone(), old.clone())?
                    .is_none()
                {
                    kept = false;
                    break;
                }
            }
            if kept {
                count += 1;
            }
        }
        self.fire_statement_triggers(&io.view, "AFTER", &io.event)?;
        let tag = match io.event.as_str() {
            "INSERT" => Tag::new("INSERT").with_oid(0).with_rows(count),
            other => Tag::new(other).with_rows(count),
        };
        Ok(vec![Response::Execution(tag)])
    }

    /// An AFTER ROW trigger's event: run now, or -- a constraint trigger
    /// whose constraint is deferred -- queued for COMMIT.
    fn fire_after_row(
        &self,
        trg: &Document,
        op: &str,
        new: Option<Record>,
        old: Option<Record>,
    ) -> PgWireResult<()> {
        if trg.get_bool("constraint").unwrap_or(false)
            && self.deferred_now(
                trg.get_str("name").unwrap_or_default(),
                trg.get_bool("deferrable").unwrap_or(false),
                trg.get_bool("initially_deferred").unwrap_or(false),
            )
        {
            self.deferred.triggers().push(DeferredTrigger {
                trg: trg.clone(),
                op: op.to_string(),
                new,
                old,
            });
            return Ok(());
        }
        self.run_trigger(trg, op, new, old).map(|_| ())
    }

    pub(crate) fn run_deferred_trigger(&self, event: DeferredTrigger) -> PgWireResult<()> {
        self.run_trigger(&event.trg, &event.op, event.new, event.old)
            .map(|_| ())
    }

    /// `SET CONSTRAINTS`: the named (or ALL) deferrable constraints' mode for
    /// the rest of the block. IMMEDIATE also runs what is already queued for
    /// them, as PostgreSQL does. Outside a block it only warns.
    pub(crate) fn set_constraints(&self, names: &[String], deferred: bool) -> PgWireResult<()> {
        if !self
            .in_transaction
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.warning(
                "25P01",
                "SET CONSTRAINTS can only be used in transaction blocks".into(),
            );
            return Ok(());
        }
        // Every named constraint must exist and be deferrable.
        let mut known: Vec<(String, bool)> = Vec::new();
        for def in self.shared_table_defs()?.iter() {
            for fk in &def.foreign_keys {
                known.push((fk.name.clone(), fk.deferrable));
            }
            for u in &def.unique_constraints {
                known.push((u.name.clone(), u.deferrable));
            }
        }
        for t in self.trigger_docs()? {
            if t.get_bool("constraint").unwrap_or(false) {
                known.push((
                    t.get_str("name").unwrap_or_default().to_string(),
                    t.get_bool("deferrable").unwrap_or(false),
                ));
            }
        }
        for name in names {
            match known.iter().find(|(n, _)| n == name) {
                None => {
                    return Err(user_error(
                        "42704",
                        format!("constraint \"{name}\" does not exist"),
                    ))
                }
                Some((_, false)) => {
                    return Err(user_error(
                        "42809",
                        format!("constraint \"{name}\" is not deferrable"),
                    ))
                }
                _ => {}
            }
        }
        {
            let mut modes = self.deferred.modes();
            if names.is_empty() {
                modes.0 = Some(deferred);
                modes.1.clear();
            } else {
                for n in names {
                    modes.1.insert(n.clone(), deferred);
                }
            }
        }
        // This statement already runs inside the block, so the queued checks
        // run here directly (wrapping them in the block again would wait on
        // the block's own lock).
        if !deferred {
            self.run_deferred((!names.is_empty()).then_some(names))?;
        }
        Ok(())
    }

    fn note_transition(&self, table: &str, new: Vec<Document>, old: Vec<Document>) {
        self.transition_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(table.to_string(), (new, old));
    }

    /// Run `f` with a trigger's `REFERENCING` transition tables in place:
    /// each is a temporary table shaped like the trigger's table, holding
    /// the statement's new (or old) rows, and gone when `f` returns.
    fn with_transition_tables<T>(
        &self,
        trg: &Document,
        f: impl FnOnce() -> PgWireResult<T>,
    ) -> PgWireResult<T> {
        let names: Vec<(String, bool)> = [("transition_new", true), ("transition_old", false)]
            .iter()
            .filter_map(|(k, is_new)| trg.get_str(k).ok().map(|n| (n.to_string(), *is_new)))
            .collect();
        if names.is_empty() {
            return f();
        }
        let q = secantus_pgplan::scalar::quote_identifier;
        let table = trg.get_str("table").unwrap_or_default().to_string();
        let def = self
            .lookup(&table)
            .ok_or_else(|| user_error("42P01", format!("relation \"{table}\" does not exist")))?;
        let (new, old) = self
            .transition_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&table)
            .cloned()
            .unwrap_or_default();
        let mut made = Vec::new();
        let mut setup = || -> PgWireResult<()> {
            for (name, is_new) in &names {
                self.internal_sql(&format!(
                    "CREATE TEMP TABLE {} (LIKE {})",
                    q(name),
                    secantus_pgplan::schemas::key_sql(&table)
                ))?;
                made.push(name.clone());
                // A TEMP table lives in the session's own temp schema.
                let key = secantus_pgplan::schemas::relation_key(&self.temp_schema_name(), name);
                let tdef = self.lookup(&key).ok_or_else(|| {
                    user_error("42P01", format!("relation \"{name}\" does not exist"))
                })?;
                let docs = if *is_new { &new } else { &old };
                self.insert_shaped(&key, Self::reshape_rows(&def, &tdef, docs)?)?;
            }
            Ok(())
        };
        let out = setup().and_then(|()| f());
        // The tables go whatever happened; a failure to drop one is an
        // error of its own, reported when the trigger itself succeeded.
        let mut cleanup = Ok(());
        for name in made {
            if let Err(e) = self.internal_sql(&format!("DROP TABLE {}", q(&name))) {
                cleanup = Err(e);
            }
        }
        let value = out?;
        cleanup?;
        Ok(value)
    }
}
