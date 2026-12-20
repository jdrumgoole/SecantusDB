//! `SECANTUS_PG_PLANNER=diff`: an EXPLAIN of a statement the planner port
//! takes ([`secantus_pgplan::optimizer::routes`]) is also planned by the
//! port, and the port's plan recorded beside the statement's text, one JSON
//! line each in the file `SECANTUS_PG_PLANNER_DIFF_FILE` names. The old
//! planner still plans and runs the statement: the EXPLAIN a client reads
//! is the old planner's, so a script comparing it, the recorded line and
//! PostgreSQL's own EXPLAIN sorts each difference into a regression, a fix
//! or both wrong before anything is routed (`tasks/plan-pg-planner-port.md`).

use std::io::Write as _;
use std::sync::{Mutex, OnceLock};

use secantus_pgplan::optimizer::{self, planner, PlannerMode};
use secantus_pgplan::Statement;

use crate::planner_catalog::ServerCatalog;
use crate::PgHandler;

/// The mode the server runs in, read once.
fn mode() -> PlannerMode {
    static MODE: OnceLock<PlannerMode> = OnceLock::new();
    *MODE.get_or_init(|| match PlannerMode::from_env() {
        Ok(m) => m,
        Err(e) => {
            // A misspelt mode must not pass as the baseline unnoticed.
            eprintln!("secantusd-pg: {e}; planning the old way");
            PlannerMode::Old
        }
    })
}

/// The file the diff lines go to, opened once for appending.
fn sink() -> Option<&'static Mutex<std::fs::File>> {
    static SINK: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    SINK.get_or_init(|| {
        let path = std::env::var_os("SECANTUS_PG_PLANNER_DIFF_FILE")?;
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(f) => Some(Mutex::new(f)),
            Err(e) => {
                eprintln!(
                    "secantusd-pg: SECANTUS_PG_PLANNER_DIFF_FILE {}: {e}",
                    path.to_string_lossy()
                );
                None
            }
        }
    })
    .as_ref()
}

impl PgHandler {
    /// Under `diff`, record the port's plan of the EXPLAINed `inner`: its
    /// plan as EXPLAIN's node lines, or why the port did not plan it.
    pub(crate) fn planner_diff(
        &self,
        inner: &Statement,
        options: &secantus_pgplan::ExplainOptions,
    ) {
        let analyze = options.analyze;
        if mode() != PlannerMode::Diff {
            return;
        }
        let Statement::Select(select) = inner else {
            return;
        };
        let Some(sink) = sink() else {
            return;
        };
        let new = match optimizer::routes(select, true, analyze) {
            Err(why) => bson::doc! { "not_routed": format!("{why:?}") },
            Ok(()) => match planner::plan_select(
                select,
                &ServerCatalog::new(self),
                // The pattern behind each lowered `$regex`, from this
                // EXPLAIN's own list (`scan_estimate::explain_pattern` reads
                // the same list once the old planner has set it).
                &|field: &str, regex: &str, insensitive: bool, negated: bool| {
                    options
                        .scan_patterns
                        .iter()
                        .find(|p| {
                            p.field == field
                                && p.regex == regex
                                && p.insensitive == insensitive
                                && p.negated == negated
                        })
                        .map(|p| (p.pattern.clone(), p.insensitive, p.is_regex))
                },
            ) {
                Ok(planned) => bson::doc! { "plan": planned.summary() },
                Err(decline) => bson::doc! { "declined": format!("{decline:?}") },
            },
        };
        let sql = self
            .backend
            .activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query
            .clone();
        let line = bson::doc! { "sql": sql, "new": new };
        let text = bson::Bson::Document(line)
            .into_relaxed_extjson()
            .to_string();
        let mut f = sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = writeln!(f, "{text}") {
            eprintln!("secantusd-pg: writing the planner diff: {e}");
        }
    }
}
