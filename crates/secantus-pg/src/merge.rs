//! Executing `MERGE` (see `secantus_pgplan::merge` for the plan's shape).
//!
//! Both reads run first, over the statement's starting snapshot; then each
//! chosen action runs as the UPDATE / DELETE / INSERT it is, by the target
//! row's identity, through the same internal path a PL/pgSQL body's
//! statements take -- so constraints, defaults, triggers, privileges and row
//! security all apply. The statement's own implicit transaction (an
//! autocommit MERGE is a row write) makes the whole of it atomic.

use bson::Bson;
use pgwire::api::results::{Response, Tag};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgplan::merge::{Merge, MergeAction};
use secantus_pgplan::scalar::quote_identifier as q;

use secantus_pgplan::Statement;

use crate::{PgHandler, PlHost};

type MergeRows = Vec<Vec<Bson>>;

fn merge_error(e: crate::plpgsql_fn::PlError) -> PgWireError {
    let mut info = ErrorInfo::new("ERROR".into(), e.sqlstate, e.message);
    info.detail = e.detail.map(String::from);
    crate::set_pl_fields(&mut info, e.fields);
    PgWireError::UserError(Box::new(info))
}

thread_local! {
    /// The MERGE target whose statement triggers the row actions must not
    /// fire: the MERGE fires them itself.
    static MERGING: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Is a MERGE running on this thread?
pub(crate) fn merging() -> bool {
    MERGING.with(|m| m.borrow().is_some())
}

pub(crate) fn statement_triggers_suppressed(table: &str) -> bool {
    MERGING.with(|m| m.borrow().as_deref() == Some(table))
}

impl PgHandler {
    /// MERGE's statement triggers: PostgreSQL fires BEFORE STATEMENT for
    /// every action type the command names (INSERT, then UPDATE, then
    /// DELETE) before it reads a row, and AFTER STATEMENT in the reverse
    /// order at the end -- whether or not any row took that action.
    pub(crate) fn execute_merge(&self, m: Merge) -> PgWireResult<Vec<Response>> {
        let has = |f: fn(&MergeAction) -> bool| m.clauses.iter().any(|(_, a)| f(a));
        let events: Vec<&str> = [
            ("INSERT", has(|a| matches!(a, MergeAction::Insert { .. }))),
            ("UPDATE", has(|a| matches!(a, MergeAction::Update(_)))),
            ("DELETE", has(|a| matches!(a, MergeAction::Delete))),
        ]
        .into_iter()
        .filter_map(|(e, on)| on.then_some(e))
        .collect();
        for e in &events {
            self.fire_statement_triggers(&m.target, "BEFORE", e)?;
        }
        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                MERGING.with(|m| *m.borrow_mut() = self.0.take());
            }
        }
        let target = m.target.clone();
        let out = {
            let _restore = Restore(MERGING.with(|g| g.borrow_mut().replace(target)));
            self.merge_rows(m.clone())?
        };
        for e in events.iter().rev() {
            self.fire_statement_triggers(&m.target, "AFTER", e)?;
        }
        Ok(out)
    }

    fn merge_twice() -> PgWireError {
        let mut info = ErrorInfo::new(
            "ERROR".into(),
            "21000".into(),
            "MERGE command cannot affect row a second time".into(),
        );
        info.hint =
            Some("Ensure that not more than one source row matches any one target row.".into());
        PgWireError::UserError(Box::new(info))
    }

    /// The rows of one of a MERGE's reads, and of each column whether it is
    /// an instant: the type its values are then written with, `""` for the
    /// others, which take the target column's as a literal does. Without it
    /// a `timestamptz` is read again as the session zone's wall clock.
    fn merge_read(&self, sql: &str, params: &[Bson]) -> PgWireResult<(Vec<String>, MergeRows)> {
        let tz = self.session_timezone();
        let run = |stmt: &Statement| self.subquery_rows(stmt);
        let stmt = self
            .with_executor_hooks(|| {
                secantus_pgplan::planning_to_execute(|| {
                    secantus_pgplan::plan_with_session_types_and_subqueries(
                        sql,
                        &|n| self.lookup(n),
                        params,
                        &[],
                        &tz,
                        Some(&run),
                    )
                })
            })
            .map_err(|e| Self::err(&e))?;
        let (schema, rows) = self.rows_with_schema(&stmt)?;
        let types = schema
            .iter()
            .map(|f| {
                secantus_pgplan::pgtypes::type_name_of_oid(i64::from(f.datatype().oid()))
                    .filter(|t| t.starts_with("timestamptz"))
                    .unwrap_or_default()
            })
            .collect();
        let rows = rows
            .into_iter()
            .map(|r| r.into_iter().map(|v| v.unwrap_or(Bson::Null)).collect())
            .collect();
        Ok((types, rows))
    }

    fn merge_rows(&self, m: Merge) -> PgWireResult<Vec<Response>> {
        let def = self.lookup(&m.target).ok_or_else(|| {
            Self::user_error("42P01", format!("relation \"{}\" does not exist", m.target))
        })?;
        let (matched_types, matched) = self.merge_read(&m.matched_sql, &m.params)?;
        let (not_matched_types, not_matched) = self.merge_read(&m.not_matched_sql, &m.params)?;
        let key_types = &matched_types[..m.key.len().min(matched_types.len())];
        let host = PlHost { h: self };
        let run = |sql: &str, params: &[Bson], types: &[String]| -> PgWireResult<u64> {
            // Every row a MERGE writes is of its one command (RP-1419).
            crate::command_counter::held(|| {
                crate::plpgsql_fn::Host::execute(&host, sql, params, types)
            })
            .map_err(merge_error)
        };
        // Where each clause's computed values start in its query's row.
        let key_len = m.key.len();
        let mut update_at = vec![0usize; m.clauses.len()];
        let mut insert_at = vec![0usize; m.clauses.len()];
        let (mut u, mut i) = (key_len + 1, 1usize);
        for (n, (_, action)) in m.clauses.iter().enumerate() {
            match action {
                MergeAction::Update(cols) => {
                    update_at[n] = u;
                    u += cols.len();
                }
                MergeAction::Insert { defaults, .. } => {
                    insert_at[n] = i;
                    i += defaults.iter().filter(|d| !**d).count();
                }
                _ => {}
            }
        }
        let key_match = |first_param: usize| -> String {
            m.key
                .iter()
                .enumerate()
                .map(|(n, k)| {
                    let op = if m.key_is_pk {
                        "="
                    } else {
                        "IS NOT DISTINCT FROM"
                    };
                    format!("{} {op} ${}", q(k), first_param + n)
                })
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let clause_of = |v: &Bson| -> Option<usize> {
            let n = match v {
                Bson::Int32(n) => i64::from(*n),
                Bson::Int64(n) => *n,
                _ => -1,
            };
            usize::try_from(n).ok()
        };

        let mut affected: u64 = 0;
        let mut seen: Vec<Vec<Bson>> = Vec::new();
        for row in &matched {
            let Some(clause) = row.get(key_len).and_then(clause_of) else {
                continue;
            };
            let key: Vec<Bson> = row[..key_len].to_vec();
            let action = &m.clauses[clause].1;
            if matches!(action, MergeAction::Nothing) {
                continue;
            }
            // With no primary key a target row is known only by its values,
            // so IDENTICAL rows share one: the action runs once for all of
            // them, and a row was hit twice only when the key has more
            // acting source rows than target rows.
            if !m.key_is_pk {
                if seen.contains(&key) {
                    continue;
                }
                let acting = matched
                    .iter()
                    .filter(|r| r[..key_len] == key[..])
                    .filter(|r| {
                        r.get(key_len)
                            .and_then(clause_of)
                            .is_some_and(|c| !matches!(m.clauses[c].1, MergeAction::Nothing))
                    })
                    .count();
                let targets = crate::plpgsql_fn::Host::query(
                    &host,
                    &format!(
                        "SELECT count(*) FROM {} WHERE {}",
                        m.target_sql,
                        key_match(1)
                    ),
                    &key,
                    key_types,
                )
                .map_err(merge_error)?
                .rows;
                let n = match targets.first().and_then(|r| r.first()) {
                    Some(Bson::Int64(n)) => *n as usize,
                    Some(Bson::Int32(n)) => *n as usize,
                    _ => 1,
                };
                if acting > n {
                    return Err(Self::merge_twice());
                }
            }
            // One target row joined by two source rows would be changed
            // twice: PostgreSQL refuses rather than pick one.
            if seen.contains(&key) {
                return Err(Self::merge_twice());
            }
            seen.push(key.clone());
            match action {
                MergeAction::Update(cols) => {
                    let values = &row[update_at[clause]..update_at[clause] + cols.len()];
                    let sets: Vec<String> = cols
                        .iter()
                        .enumerate()
                        .map(|(n, c)| format!("{} = ${}", q(c), n + 1))
                        .collect();
                    let sql = format!(
                        "UPDATE {} SET {} WHERE {}",
                        m.target_sql,
                        sets.join(", "),
                        key_match(cols.len() + 1)
                    );
                    let params: Vec<Bson> = values.iter().chain(&key).cloned().collect();
                    let types: Vec<String> = matched_types
                        [update_at[clause]..update_at[clause] + cols.len()]
                        .iter()
                        .chain(key_types)
                        .cloned()
                        .collect();
                    let n = run(&sql, &params, &types)?;
                    affected += if m.key_is_pk { n.min(1) } else { n };
                }
                MergeAction::Delete => {
                    let sql = format!("DELETE FROM {} WHERE {}", m.target_sql, key_match(1));
                    let n = run(&sql, &key, key_types)?;
                    affected += if m.key_is_pk { n.min(1) } else { n };
                }
                _ => {}
            }
        }
        for row in &not_matched {
            let Some(clause) = row.first().and_then(clause_of) else {
                continue;
            };
            let MergeAction::Insert { columns, defaults } = &m.clauses[clause].1 else {
                continue;
            };
            let names: Vec<String> = if columns.is_empty() {
                def.columns.iter().map(|c| c.name.clone()).collect()
            } else {
                columns.clone()
            };
            // A DEFAULT is an omitted column, which takes its default.
            let mut cols = Vec::new();
            let mut params = Vec::new();
            let mut types = Vec::new();
            let mut next = insert_at[clause];
            for (n, is_default) in defaults.iter().enumerate() {
                if *is_default {
                    continue;
                }
                cols.push(q(&names[n]));
                params.push(row.get(next).cloned().unwrap_or(Bson::Null));
                types.push(not_matched_types.get(next).cloned().unwrap_or_default());
                next += 1;
            }
            let sql = if cols.is_empty() {
                format!("INSERT INTO {} DEFAULT VALUES", m.target_sql)
            } else {
                let slots: Vec<String> = (1..=cols.len()).map(|n| format!("${n}")).collect();
                format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    m.target_sql,
                    cols.join(", "),
                    slots.join(", ")
                )
            };
            affected += run(&sql, &params, &types)?;
        }
        Ok(vec![Response::Execution(
            Tag::new("MERGE").with_rows(affected as usize),
        )])
    }
}
