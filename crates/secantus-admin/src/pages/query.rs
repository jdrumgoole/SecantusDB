//! The query page (`routers/query.py`): a `find`, an `aggregate` or any
//! command, typed as Extended JSON and run as whoever is logged in.
//!
//! Every submission is a POST and passes `Gate::allows_write` like every
//! other: a query can change things (`$out`, `$merge`, and a command can
//! be anything), so the page that sends one must be the console's own.
//!
//! Results are shown in canonical Extended JSON, which names every type:
//! a query page is where the difference between `5` and `5.0` is looked
//! for.
//!
//! **Cursors.** A `find` asks for `limit` documents, so the server closes
//! the cursor when it has given them. An `aggregate` is run as typed, with
//! nothing added to its pipeline, and may have more to give than the page
//! shows: its cursor is killed before the page is rendered
//! ([`client::run_aggregate`]). A command typed into the runCommand box is
//! the operator's own: if its reply holds an open cursor, the page says so
//! and leaves it, since `getMore` on it is the next thing they would type.
//!
//! **runCommand is a shell.** Nothing is filtered: what the logged-in user
//! may run, runs. The console only takes care not to write what was typed
//! into its log, and not to keep a credential in its history
//! ([`crate::history`]).

use super::writes::{field, write_status};
use super::*;
use crate::extjson;
use crate::history;

/// The tabs.
const KINDS: [&str; 3] = ["find", "aggregate", "runCommand"];

/// The limits of the Python console's page.
const FIND_LIMIT: (i64, i64) = (50, 200);
const AGGREGATE_LIMIT: (i64, i64) = (200, 1000);

/// How much of an entry the history list shows.
const SUMMARY_CHARS: usize = 120;

/// The form's limit: `(default, most)` when empty, clamped to `1..=most`.
fn parse_limit(raw: &str, (default, most): (i64, i64)) -> Result<i64, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(default);
    }
    text.parse::<i64>()
        .map(|n| n.clamp(1, most))
        .map_err(|_| "Limit must be a whole number.".to_string())
}

/// A field of the form that holds a document, or `{}` when empty.
fn document(raw: &str, what: &str, errors: &mut Vec<String>) -> Document {
    if raw.trim().is_empty() {
        return Document::new();
    }
    extjson::parse_document(raw, what).unwrap_or_else(|e| {
        errors.push(e);
        Document::new()
    })
}

/// The first `SUMMARY_CHARS` characters of `text`, on one line.
fn shortened(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= SUMMARY_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(SUMMARY_CHARS).collect();
    cut.push('…');
    cut
}

/// A history entry as the list shows it.
fn summary(kind: &str, payload: &str) -> String {
    let form: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
    let text = |name: &str| form.get(name).and_then(Value::as_str).unwrap_or_default();
    let line = match kind {
        "find" => format!("{}.{} {}", text("db"), text("coll"), text("filter")),
        "aggregate" => format!("{}.{} {}", text("db"), text("coll"), text("pipeline")),
        _ => format!("{} {}", text("db"), text("command")),
    };
    shortened(&line)
}

/// What a submission's page shows: its tab, the form as typed, and how it
/// went.
struct Outcome<'a> {
    kind: &'a str,
    form: &'a [(String, String)],
    status: u16,
    errors: Vec<String>,
    notice: Option<String>,
    /// The documents, each as text, and the namespace they came from.
    results: Option<(Vec<String>, String, bool)>,
    history_errors: Vec<String>,
}

impl Pages {
    fn query_rendered(&self, visit: &Visit, outcome: Outcome) -> Result<Response, PageError> {
        // Suggestions for the database box: having none is not an error.
        let mut databases: Vec<String> = match client::list_databases(visit.conn) {
            Ok(databases) => databases
                .iter()
                .filter_map(|d| d.get_str("name").ok())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect(),
            Err(e) => {
                log::debug!("admin console: no database names for the query page: {e}");
                Vec::new()
            }
        };
        databases.sort();
        let mut history_errors = outcome.history_errors;
        let owner = history::owner(visit.login);
        let entries = self
            .backend
            .history_recent(&owner, history::SHOWN)
            .unwrap_or_else(|e| {
                log::warn!("admin console: the query history could not be read: {e}");
                history_errors.push(format!("The query history could not be read: {e}"));
                Vec::new()
            });
        let entries: Vec<Value> = entries
            .iter()
            .map(|entry| {
                json!({
                    "id": entry.id,
                    "kind": entry.kind,
                    "created_at": format::utc_timestamp(entry.at_millis),
                    "summary": summary(&entry.kind, &entry.payload),
                })
            })
            .collect();
        // The form as typed, without the console's token.
        let form: serde_json::Map<String, Value> = outcome
            .form
            .iter()
            .filter(|(name, _)| name != crate::gate::FORM_FIELD)
            .map(|(name, value)| (name.clone(), json!(value)))
            .collect();
        let (results, stats) = match outcome.results {
            Some((docs, ns, limited)) => {
                let stats = json!({"count": docs.len(), "ns": ns, "limited": limited});
                (json!(docs), stats)
            }
            None => (Value::Null, Value::Null),
        };
        self.page(
            visit,
            outcome.status,
            "pages/query.html",
            "Query",
            "query",
            json!({
                "initial": {"kind": outcome.kind, "form": form},
                "databases": databases,
                "errors": outcome.errors,
                "notice": outcome.notice,
                "results": results,
                "stats": stats,
                "history": entries,
                "history_errors": history_errors,
                "login_user": visit.login.map(|login| login.user.clone()),
            }),
        )
    }

    /// `GET /query`: the page, on the tab `?kind=` names.
    pub(super) fn query_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        let kind = request
            .query("kind")
            .and_then(|asked| KINDS.iter().find(|kind| **kind == asked))
            .copied()
            .unwrap_or("find");
        self.query_rendered(
            visit,
            Outcome {
                kind,
                form: &[],
                status: 200,
                errors: Vec::new(),
                notice: None,
                results: None,
                history_errors: Vec::new(),
            },
        )
    }

    /// `GET /query/history/{id}`: the form of one of this user's entries,
    /// as JSON, for the page to put back.
    pub(super) fn query_history_entry(&self, visit: &Visit, id: &str) -> Response {
        let owner = history::owner(visit.login);
        match self.backend.history_recent(&owner, history::KEPT) {
            Ok(entries) => {
                let form = entries
                    .iter()
                    .find(|entry| entry.id == id)
                    .and_then(|entry| serde_json::from_str::<Value>(&entry.payload).ok());
                match form {
                    Some(form) => Response::json(200, &form),
                    None => Response::json(404, &json!({"detail": "history entry not found"})),
                }
            }
            Err(e) => {
                log::warn!("admin console: the query history could not be read: {e}");
                Response::json(
                    500,
                    &json!({"detail": format!("The query history could not be read: {e}")}),
                )
            }
        }
    }

    /// Keep a submission that the server accepted. One that cannot be kept
    /// is said on the page and in the log; the query itself was run.
    fn remember(
        &self,
        visit: &Visit,
        kind: &str,
        fields: &[(&str, &str)],
        documents: &[&str],
    ) -> Vec<String> {
        let payload = history::payload(fields, documents, &self.token);
        if payload.len() > history::MOST_BYTES {
            // Fifty of anything a request may carry (32 MiB) would be the
            // console filling the store; it is said, not silently dropped.
            return vec![format!(
                "This query was not added to the history: it is longer than {} KiB.",
                history::MOST_BYTES / 1024
            )];
        }
        match self
            .backend
            .history_record(&history::owner(visit.login), kind, &payload)
        {
            Ok(()) => Vec::new(),
            Err(e) => {
                log::warn!("admin console: a query could not be added to the history: {e}");
                vec![format!("This query was not added to the history: {e}")]
            }
        }
    }

    /// The database and collection boxes, which a query needs.
    fn target<'a>(
        form: &'a [(String, String)],
        collection: bool,
        errors: &mut Vec<String>,
    ) -> (&'a str, &'a str) {
        let (db, coll) = (field(form, "db"), field(form, "coll"));
        if db.is_empty() {
            errors.push("Database is required.".to_string());
        }
        if collection && coll.is_empty() {
            errors.push("Collection is required.".to_string());
        }
        (db, coll)
    }

    /// The page for a query that was run, or refused.
    fn queried(
        &self,
        visit: &Visit,
        kind: &'static str,
        form: &[(String, String)],
        ran: Result<(Vec<Document>, bool), ClientError>,
        remembered: (&[(&str, &str)], &[&str]),
    ) -> Result<Response, PageError> {
        let (db, coll) = (field(form, "db"), field(form, "coll"));
        let mut outcome = Outcome {
            kind,
            form,
            status: 200,
            errors: Vec::new(),
            notice: None,
            results: None,
            history_errors: Vec::new(),
        };
        match ran {
            Ok((docs, limited)) => {
                let docs = docs
                    .iter()
                    .map(extjson::canonical_pretty)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(PageError::internal)?;
                log::info!(
                    "admin console: {kind} on {db:?}.{coll:?} returned {} document(s)",
                    docs.len()
                );
                outcome.results = Some((docs, format!("{db}.{coll}"), limited));
                outcome.history_errors = self.remember(visit, kind, remembered.0, remembered.1);
            }
            Err(ClientError::Command { code, message, .. }) => {
                log::warn!("admin console: {kind} on {db:?}.{coll:?} was refused: {message:?}");
                outcome.status = write_status(code);
                outcome.errors.push(message);
            }
            Err(other) => return Err(PageError::from_client(other)),
        }
        self.query_rendered(visit, outcome)
    }

    fn mistyped(
        &self,
        visit: &Visit,
        kind: &'static str,
        form: &[(String, String)],
        errors: Vec<String>,
    ) -> Result<Response, PageError> {
        self.query_rendered(
            visit,
            Outcome {
                kind,
                form,
                status: 400,
                errors,
                notice: None,
                results: None,
                history_errors: Vec::new(),
            },
        )
    }

    /// `POST /query/find`.
    pub(super) fn query_find(
        &self,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let mut errors = Vec::new();
        let (db, coll) = Pages::target(form, true, &mut errors);
        let raw = |name: &str| field(form, name);
        let filter = document(raw("filter"), "Filter", &mut errors);
        let sort = document(raw("sort"), "Sort", &mut errors);
        let projection = document(raw("projection"), "Projection", &mut errors);
        let limit = parse_limit(raw("limit"), FIND_LIMIT).unwrap_or_else(|e| {
            errors.push(e);
            FIND_LIMIT.0
        });
        if !errors.is_empty() {
            return self.mistyped(visit, "find", form, errors);
        }
        let ran = client::run_find(
            visit.conn,
            db,
            coll,
            &filter,
            Some(&sort),
            Some(&projection),
            limit,
        )
        .map(|docs| {
            let limited = docs.len() as i64 >= limit;
            (docs, limited)
        });
        let limit = limit.to_string();
        self.queried(
            visit,
            "find",
            form,
            ran,
            (
                &[
                    ("db", db),
                    ("coll", coll),
                    ("filter", raw("filter")),
                    ("sort", raw("sort")),
                    ("projection", raw("projection")),
                    ("limit", &limit),
                ],
                &["filter", "sort", "projection"],
            ),
        )
    }

    /// `POST /query/aggregate`.
    pub(super) fn query_aggregate(
        &self,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let mut errors = Vec::new();
        let (db, coll) = Pages::target(form, true, &mut errors);
        let raw = field(form, "pipeline");
        let pipeline = if raw.trim().is_empty() {
            errors.push("Pipeline is required.".to_string());
            Vec::new()
        } else {
            extjson::parse_documents(raw, "Pipeline", "Pipeline stage").unwrap_or_else(|e| {
                errors.push(e);
                Vec::new()
            })
        };
        let limit = parse_limit(field(form, "limit"), AGGREGATE_LIMIT).unwrap_or_else(|e| {
            errors.push(e);
            AGGREGATE_LIMIT.0
        });
        if !errors.is_empty() {
            return self.mistyped(visit, "aggregate", form, errors);
        }
        let ran =
            client::run_aggregate(visit.conn, db, coll, &pipeline, limit as usize).map(|docs| {
                let limited = docs.len() as i64 >= limit;
                (docs, limited)
            });
        let limit = limit.to_string();
        self.queried(
            visit,
            "aggregate",
            form,
            ran,
            (
                &[
                    ("db", db),
                    ("coll", coll),
                    ("pipeline", raw),
                    ("limit", &limit),
                ],
                &["pipeline"],
            ),
        )
    }

    /// `POST /query/runCommand`: the command as typed, on `db`, and the
    /// server's reply whatever it is.
    pub(super) fn query_run_command(
        &self,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let mut errors = Vec::new();
        let (db, _) = Pages::target(form, false, &mut errors);
        let raw = field(form, "command");
        let command = if raw.trim().is_empty() {
            errors.push("Command is required.".to_string());
            Document::new()
        } else {
            let command = document(raw, "Command", &mut errors);
            if errors.is_empty() && command.is_empty() {
                errors.push("Command must name a command.".to_string());
            }
            command
        };
        if !errors.is_empty() {
            return self.mistyped(visit, "runCommand", form, errors);
        }
        // A command is named by its first field. The name is all the log
        // gets: what follows it may be a password.
        let name = command.keys().next().cloned().unwrap_or_default();
        let ran = client::run_shell(visit.conn, db, &command);
        let mut outcome = Outcome {
            kind: "runCommand",
            form,
            status: 200,
            errors: Vec::new(),
            notice: None,
            results: None,
            history_errors: Vec::new(),
        };
        let (reply, ok) = match ran {
            Ok(answered) => answered,
            // A server that accepts a shutdown closes the connection in
            // place of replying, as mongod does: that is the command
            // working, and there is no reply to show.
            Err(ClientError::Backend(e)) if name == "shutdown" && e.unanswered() => {
                log::info!("admin console: runCommand {name:?} on {db:?}");
                outcome.notice = Some(
                    "The server closed the connection without a reply, as it does when it \
                     accepts a shutdown: it is stopping. This console goes on running, and \
                     its pages answer again once a server is back at that address."
                        .to_string(),
                );
                outcome.history_errors = self.remember(
                    visit,
                    "runCommand",
                    &[("db", db), ("command", raw)],
                    &["command"],
                );
                return self.query_rendered(visit, outcome);
            }
            Err(e) => return Err(PageError::from_client(e)),
        };
        if ok {
            log::info!("admin console: runCommand {name:?} on {db:?}");
            let mut notices = Vec::new();
            if name == "shutdown" {
                notices.push(
                    "The server accepted the shutdown: it is stopping. This console goes on \
                     running, and its pages answer again once a server is back at that address."
                        .to_string(),
                );
            }
            let cursor = reply
                .get_document("cursor")
                .ok()
                .map_or(0, |cursor| client::as_i64(cursor.get("id")));
            if cursor != 0 {
                notices.push(format!(
                    "This reply left cursor {cursor} open on the server. It stays open until it \
                     is read to its end (getMore), killed (killCursors) or times out."
                ));
            }
            if !notices.is_empty() {
                outcome.notice = Some(notices.join(" "));
            }
            outcome.history_errors = self.remember(
                visit,
                "runCommand",
                &[("db", db), ("command", raw)],
                &["command"],
            );
        } else {
            let code = reply.get("code").map(|c| client::as_i64(Some(c)) as i32);
            let message = reply
                .get_str("errmsg")
                .map(str::to_string)
                .unwrap_or_else(|_| "The server refused the command.".to_string());
            log::warn!("admin console: runCommand {name:?} on {db:?} was refused: {message:?}");
            outcome.status = write_status(code);
            outcome.errors.push(message);
        }
        // The reply is shown either way: a refusal's code and name are in it.
        let text = extjson::canonical_pretty(&reply).map_err(PageError::internal)?;
        outcome.results = Some((vec![text], db.to_string(), false));
        self.query_rendered(visit, outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_clamped_and_defaults() {
        assert_eq!(parse_limit("", FIND_LIMIT), Ok(50));
        assert_eq!(parse_limit(" 7 ", FIND_LIMIT), Ok(7));
        assert_eq!(parse_limit("0", FIND_LIMIT), Ok(1));
        assert_eq!(parse_limit("-3", FIND_LIMIT), Ok(1));
        assert_eq!(parse_limit("5000", FIND_LIMIT), Ok(200));
        assert_eq!(parse_limit("", AGGREGATE_LIMIT), Ok(200));
        assert_eq!(parse_limit("5000", AGGREGATE_LIMIT), Ok(1000));
        assert_eq!(
            parse_limit("ten", FIND_LIMIT),
            Err("Limit must be a whole number.".to_string())
        );
    }

    #[test]
    fn an_entry_is_listed_by_what_it_ran_on() {
        assert_eq!(
            summary(
                "find",
                r#"{"db":"shop","coll":"orders","filter":"{\n  \"qty\": 3\n}","sort":""}"#
            ),
            "shop.orders { \"qty\": 3 }"
        );
        assert_eq!(
            summary(
                "aggregate",
                r#"{"db":"shop","coll":"orders","pipeline":"[{\"$count\": \"n\"}]"}"#
            ),
            "shop.orders [{\"$count\": \"n\"}]"
        );
        assert_eq!(
            summary("runCommand", r#"{"db":"admin","command":"{\"ping\": 1}"}"#),
            "admin {\"ping\": 1}"
        );
        // Long text is cut, on a character.
        let long = format!(r#"{{"db":"d","command":"{}"}}"#, "é".repeat(400));
        let cut = summary("runCommand", &long);
        assert_eq!(cut.chars().count(), SUMMARY_CHARS + 1);
        assert!(cut.ends_with('…'));
        // A payload that is not JSON lists as nothing, and does not panic.
        assert_eq!(summary("find", "not json"), ".");
    }
}
