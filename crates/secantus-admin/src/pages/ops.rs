//! The operations pages: what is running and the cursors that are open
//! (`routers/connections.py`), the log (`routers/extras.py`), the profiler
//! (`routers/profiler.py`) and the oplog (`routers/oplog.py`).
//!
//! Each page shows what one of the server's own commands answers to the
//! user who asked: `currentOp`, `$currentOp`, `getLog`, `profile`, and a
//! `find` on `system.profile` or `local.oplog.rs`. A user who may not run
//! it is shown the server's refusal, and a kill is that user's own
//! `killOp` or `killCursors`.
//!
//! Nothing here is the console's own idea of the server. A field the
//! server's reply does not have is not shown: a row has no "connected at",
//! because `currentOp` says when it was asked, not when a client
//! connected.
//!
//! The console's own commands are operations like any other and are
//! listed like any other, marked: its connections name themselves in
//! their client metadata ([`crate::APP_NAME`]), and a change stream feed
//! names itself in its `aggregate`'s `comment`
//! ([`crate::feeds::FEED_COMMENT`]). Both marks are what a client says of
//! itself, so they are advice to the reader and nothing is decided by
//! them: a marked row can be killed like any other. Killing one ends that
//! page or feed, which says so; the console goes on.

use super::writes::{field, see_other, write_refusal};
use super::*;
use crate::extjson;

/// The log this page shows: mongod's (and this server's) main one.
const LOG: &str = "global";

/// The oplog page's windows, and the most entries it will ask for.
const OPLOG_WINDOWS: [i64; 3] = [50, 500, 5000];
const OPLOG_MOST: i64 = 5000;
const OPLOG_OPS: [(&str, &str); 5] = [
    ("i", "insert"),
    ("u", "update"),
    ("d", "delete"),
    ("c", "command"),
    ("n", "noop"),
];

/// The status of a fragment that fetches itself again, when the server
/// refused what it shows: htmx swaps it in like any reply that is not an
/// error and stops the polling ("286" is htmx's own, for that). The
/// fragment says the refusal, in the server's words, and asks no more:
/// with an error's status htmx would leave the old rows on the page and
/// ask again every few seconds, to be refused each time.
const STOP_POLLING: u16 = 286;

/// How many of a database's profile entries the page shows.
const PROFILE_ENTRIES: i64 = 50;

/// A date of a reply as text, or what the reply had there.
fn date_text(value: Option<&Bson>) -> Option<String> {
    match value? {
        Bson::DateTime(when) => Some(
            when.try_to_rfc3339_string()
                .unwrap_or_else(|_| when.to_string()),
        ),
        Bson::String(text) => Some(text.clone()),
        _ => None,
    }
}

fn integer(value: Option<&Bson>) -> Option<i64> {
    match value? {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        Bson::Double(n) if n.fract() == 0.0 => Some(*n as i64),
        _ => None,
    }
}

/// The name of the command an operation is running: its first field.
fn command_name(row: &Document, field: &str) -> Option<String> {
    row.get_document(field)
        .ok()
        .and_then(|command| command.keys().next().cloned())
}

/// The rows of `currentOp` that are operations and connections, as the
/// table shows them: by connection, then by operation. `own` says whether
/// a connection, by the server's id for it, is one of the console's
/// ([`crate::Backend::is_own_connection`]).
fn operation_rows(inprog: &[Document], own: &dyn Fn(i64) -> bool) -> Vec<Value> {
    let mut rows: Vec<(i64, i64, Value)> = inprog
        .iter()
        .filter(|row| row.get_str("type") == Ok("op"))
        .map(|row| {
            let users: Vec<String> = row
                .get_array("effectiveUsers")
                .map(|users| {
                    users
                        .iter()
                        .filter_map(Bson::as_document)
                        .map(|user| {
                            format!(
                                "{}@{}",
                                user.get_str("user").unwrap_or_default(),
                                user.get_str("db").unwrap_or_default()
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let conn = integer(row.get("connectionId"));
            let opid = integer(row.get("opid"));
            let shown = json!({
                "desc": row.get_str("desc").unwrap_or_default(),
                "client": row.get_str("client").ok(),
                "app": row.get_str("appName").ok(),
                "users": users,
                "op": row.get_str("op").ok(),
                "command": command_name(row, "command"),
                "ns": row.get_str("ns").ok().filter(|ns| !ns.is_empty()),
                "active": matches!(row.get("active"), Some(Bson::Boolean(true))),
                "secs": integer(row.get("secs_running")),
                "kill_pending": matches!(row.get("killPending"), Some(Bson::Boolean(true))),
                "opid": opid,
                "own": integer(row.get("connectionId")).is_some_and(own),
            });
            (conn.unwrap_or(i64::MAX), opid.unwrap_or(i64::MAX), shown)
        })
        .collect();
    rows.sort_by_key(|(conn, opid, _)| (*conn, *opid));
    rows.into_iter().map(|(_, _, row)| row).collect()
}

/// The rows of `$currentOp` that have a cursor, as the table shows them:
/// by cursor id.
fn cursor_rows(rows: &[Document]) -> Vec<Value> {
    let mut shown: Vec<(i64, Value)> = rows
        .iter()
        .filter_map(|row| {
            let cursor = row.get_document("cursor").ok()?;
            let id = integer(cursor.get("cursorId"))?;
            let flag = |name: &str| matches!(cursor.get(name), Some(Bson::Boolean(true)));
            let origin = cursor.get_document("originatingCommand").ok();
            let own = origin.and_then(|command| command.get_str("comment").ok())
                == Some(crate::feeds::FEED_COMMENT);
            let ns = row.get_str("ns").unwrap_or_default();
            Some((
                id,
                json!({
                    // As text: a cursor id is 64 bits, and a page's script
                    // would round it.
                    "id": id.to_string(),
                    "ns": ns,
                    "tailable": flag("tailable"),
                    "await_data": flag("awaitData"),
                    "no_timeout": flag("noCursorTimeout"),
                    "returned": integer(cursor.get("nDocsReturned")),
                    "batches": integer(cursor.get("nBatchesReturned")),
                    "created": date_text(cursor.get("createdDate")),
                    "last_used": date_text(cursor.get("lastAccessDate")),
                    "opened_by": origin.and_then(|command| command.keys().next().cloned()),
                    // Being read by a `getMore` as the page was made.
                    "in_use": row.get_str("type") == Ok("op"),
                    "own": own,
                    "killable": ns.split_once('.').is_some_and(|(db, coll)| {
                        !db.is_empty() && !coll.is_empty()
                    }),
                }),
            ))
        })
        .collect();
    shown.sort_by_key(|(id, _)| *id);
    shown.into_iter().map(|(_, row)| row).collect()
}

/// A log line as the page shows it: no line end, and each control
/// character written out (`\u{1b}`), so that what a client put in the log
/// (an escape sequence, a carriage return) is read and not obeyed by
/// whatever the text is pasted into. The page escapes the rest, as it
/// escapes every value.
fn shown_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.trim_end_matches(['\n', '\r']).chars() {
        if c.is_control() && c != '\t' {
            out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// `text` with every character a regular expression reads as its own
/// escaped: the oplog's namespace filter finds the text typed, not a
/// pattern. Those characters and no others: a backslash before a
/// character that needs none is not always that character (`\<` is the
/// start of a word to some engines).
fn regex_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// What the oplog page was asked for: its window, the kinds of entry, and
/// the text a namespace must contain.
struct OplogQuery {
    limit: i64,
    ops: Vec<String>,
    ns: String,
}

impl OplogQuery {
    fn of(request: &Request) -> OplogQuery {
        let limit = request
            .query("limit")
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .map_or(OPLOG_WINDOWS[0], |n| n.clamp(1, OPLOG_MOST));
        let mut ops: Vec<String> = Vec::new();
        for op in request.query_all("op") {
            if OPLOG_OPS.iter().any(|(known, _)| *known == op) && !ops.iter().any(|o| o == op) {
                ops.push(op.to_string());
            }
        }
        OplogQuery {
            limit,
            ops,
            ns: request.query("ns").unwrap_or_default().trim().to_string(),
        }
    }

    fn filter(&self) -> Document {
        let mut filter = Document::new();
        if !self.ops.is_empty() {
            filter.insert("op", doc_in(&self.ops));
        }
        if !self.ns.is_empty() {
            filter.insert("ns", bson::doc! {"$regex": regex_literal(&self.ns)});
        }
        filter
    }

    /// The query string that asks for the same again.
    fn query_string(&self) -> String {
        let mut parts = vec![format!("limit={}", self.limit)];
        parts.extend(self.ops.iter().map(|op| format!("op={op}")));
        if !self.ns.is_empty() {
            parts.push(format!("ns={}", crate::render::encode_segment(&self.ns)));
        }
        parts.join("&")
    }
}

fn doc_in(values: &[String]) -> Document {
    bson::doc! {"$in": values.iter().map(|v| Bson::String(v.clone())).collect::<Vec<_>>()}
}

fn oplog_rows(entries: &[Document]) -> Result<Vec<Value>, PageError> {
    entries
        .iter()
        .map(|entry| {
            let op = entry.get_str("op").unwrap_or_default();
            let label = OPLOG_OPS
                .iter()
                .find(|(known, _)| *known == op)
                .map_or(op, |(_, label)| label);
            let ts = match entry.get("ts") {
                Some(Bson::Timestamp(ts)) => format!("Timestamp({}, {})", ts.time, ts.increment),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            Ok(json!({
                "ts": ts,
                "wall": date_text(entry.get("wall")),
                "op": op,
                "op_label": label,
                "ns": entry.get_str("ns").ok().filter(|ns| !ns.is_empty()),
                "json": extjson::canonical_pretty(entry).map_err(PageError::internal)?,
            }))
        })
        .collect()
}

fn profile_rows(entries: &[Document]) -> Result<Vec<Value>, PageError> {
    entries
        .iter()
        .map(|entry| {
            // An entry says `ok` only of an operation that failed.
            let failed = entry.contains_key("errMsg")
                || matches!(entry.get("ok"), Some(ok) if client::as_i64(Some(ok)) == 0);
            Ok(json!({
                "ts": date_text(entry.get("ts")),
                "op": entry.get_str("op").ok(),
                "ns": entry.get_str("ns").ok(),
                "millis": integer(entry.get("millis")),
                "user": entry.get_str("user").ok().filter(|user| !user.is_empty()),
                "failed": failed,
                "error": entry.get_str("errMsg").ok(),
                "json": extjson::canonical_pretty(entry).map_err(PageError::internal)?,
            }))
        })
        .collect()
}

/// The profiler form's fields as the command takes them, or what is wrong
/// with them, all of it.
fn profile_settings(
    form: &[(String, String)],
) -> Result<(i32, Option<i64>, Option<f64>), Vec<String>> {
    let mut errors = Vec::new();
    // The server takes any number here and does nothing with one that is
    // not a level, as mongod does: the page asks for a level.
    let level = match field(form, "level").trim() {
        "0" => 0,
        "1" => 1,
        "2" => 2,
        _ => {
            errors.push("Level must be 0, 1 or 2.".to_string());
            0
        }
    };
    let slowms = match field(form, "slowms").trim() {
        "" => None,
        raw => match raw.parse::<i64>() {
            Ok(n) => Some(n),
            Err(_) => {
                errors.push("slowms must be a whole number of milliseconds.".to_string());
                None
            }
        },
    };
    let sample_rate = match field(form, "sample_rate").trim() {
        "" => None,
        raw => match raw.parse::<f64>() {
            Ok(rate) if rate.is_finite() => Some(rate),
            _ => {
                errors.push("sampleRate must be a number.".to_string());
                None
            }
        },
    };
    if errors.is_empty() {
        Ok((level, slowms, sample_rate))
    } else {
        Err(errors)
    }
}

impl Pages {
    /// A fragment: `template` with `fields`.
    pub(super) fn fragment(
        &self,
        status: u16,
        template: &str,
        fields: &Value,
    ) -> Result<Response, PageError> {
        self.templates
            .render(template, fields)
            .map(|html| Response::html(status, html))
            .map_err(PageError::internal)
    }

    // ---- what is running --------------------------------------------------

    /// `GET /connections`: the connections and what each is running.
    pub(super) fn connections_page(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, rows, error) = match client::current_ops(visit.conn) {
            Ok(inprog) => (
                200,
                operation_rows(&inprog, &|id| self.backend.is_own_connection(id)),
                None,
            ),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: currentOp was refused: {message:?}");
                (status, Vec::new(), Some(message))
            }
        };
        self.page(
            visit,
            status,
            "pages/connections.html",
            "Connections",
            "connections",
            json!({"rows": rows, "error": error, "refresh": error.is_none(), "poll_error": null}),
        )
    }

    /// `GET /connections/_rows`: the table's body, which fetches itself
    /// every few seconds and when an operation was killed.
    pub(super) fn connections_rows(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, fields) = match client::current_ops(visit.conn) {
            Ok(inprog) => (
                200,
                json!({"rows": operation_rows(&inprog, &|id| self.backend.is_own_connection(id)), "refresh": true, "poll_error": null}),
            ),
            Err(e) => (STOP_POLLING, refused_rows("currentOp", e)?),
        };
        self.fragment(status, "partials/connections_rows.html", &fields)
    }

    /// `GET /connections/{opid}/kill-confirm`: the modal that asks for the
    /// operation's id before it is killed, and says what it is.
    pub(super) fn kill_op_confirm(&self, visit: &Visit, opid: &str) -> Result<Response, PageError> {
        let opid = operation_id(opid)?;
        let inprog = client::current_ops(visit.conn).map_err(PageError::from_client)?;
        let row = operation_rows(&inprog, &|id| self.backend.is_own_connection(id))
            .into_iter()
            .find(|row| row["opid"] == json!(opid));
        self.fragment(
            200,
            "partials/connection_kill_modal.html",
            &json!({"opid": opid.to_string(), "row": row}),
        )
    }

    /// `DELETE /connections/{opid}`: `killOp`. The server answers that it
    /// will try, whether or not that operation is still running, and so
    /// does this: empty, announcing `connections-changed`.
    pub(super) fn kill_op(&self, visit: &Visit, opid: &str) -> Result<Response, PageError> {
        let opid = operation_id(opid)?;
        match client::kill_op(visit.conn, opid) {
            Ok(()) => {
                log::info!("admin console: killOp sent for operation {opid}");
                Ok(Response::html(200, String::new())
                    .with_header("HX-Trigger", "connections-changed"))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!("admin console: killOp of operation {opid} was refused: {message:?}");
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }

    /// `GET /cursors`: the cursors that are open.
    pub(super) fn cursors_page(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, rows, error) = match client::open_cursors(visit.conn) {
            Ok(rows) => (200, cursor_rows(&rows), None),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: $currentOp was refused: {message:?}");
                (status, Vec::new(), Some(message))
            }
        };
        self.page(
            visit,
            status,
            "pages/cursors.html",
            "Cursors",
            "cursors",
            json!({"rows": rows, "error": error, "refresh": error.is_none(), "poll_error": null}),
        )
    }

    /// `GET /cursors/_rows`.
    pub(super) fn cursors_rows(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, fields) = match client::open_cursors(visit.conn) {
            Ok(rows) => (
                200,
                json!({"rows": cursor_rows(&rows), "refresh": true, "poll_error": null}),
            ),
            Err(e) => (STOP_POLLING, refused_rows("$currentOp", e)?),
        };
        self.fragment(status, "partials/cursors_rows.html", &fields)
    }

    /// `GET /cursors/{id}/kill-confirm?ns=`: the modal that asks for the
    /// cursor's namespace before it is killed.
    pub(super) fn kill_cursor_confirm(
        &self,
        visit: &Visit,
        request: &Request,
        id: &str,
    ) -> Result<Response, PageError> {
        let id = cursor_id(id)?;
        let ns = namespace_of(request)?;
        let rows = client::open_cursors(visit.conn).map_err(PageError::from_client)?;
        let row = cursor_rows(&rows)
            .into_iter()
            .find(|row| row["id"] == json!(id.to_string()) && row["ns"] == json!(ns));
        self.fragment(
            200,
            "partials/cursor_kill_modal.html",
            &json!({"cursor_id": id.to_string(), "ns": ns, "row": row}),
        )
    }

    /// `DELETE /cursors/{id}?ns=`: `killCursors`. Empty, announcing
    /// `cursors-changed`; a cursor the server did not find (it was read to
    /// its end, or killed already) is said, since nothing was killed.
    pub(super) fn kill_cursor(
        &self,
        visit: &Visit,
        request: &Request,
        id: &str,
    ) -> Result<Response, PageError> {
        let id = cursor_id(id)?;
        let ns = namespace_of(request)?;
        let refused = |status: u16, message: String| {
            Ok(self
                .error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                })
                // The table is out of date either way.
                .with_header("HX-Trigger", "cursors-changed"))
        };
        match client::kill_cursor(visit.conn, ns, id) {
            Ok(true) => {
                log::info!("admin console: the cursor {id} of {ns:?} killed");
                Ok(Response::html(200, String::new()).with_header("HX-Trigger", "cursors-changed"))
            }
            Ok(false) => refused(
                404,
                format!("The server has no cursor {id} on {ns}: it was closed already."),
            ),
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!(
                    "admin console: killing the cursor {id} of {ns:?} was refused: {message:?}"
                );
                refused(status, message)
            }
        }
    }

    // ---- the log ----------------------------------------------------------

    fn log_fields(&self, visit: &Visit) -> Result<(u16, Value), PageError> {
        Ok(match client::get_log(visit.conn, LOG) {
            Ok((total, lines)) => {
                // Newest first.
                let lines: Vec<String> = lines.iter().rev().map(|line| shown_line(line)).collect();
                (
                    200,
                    json!({"lines": lines, "total": total, "error": null, "refresh": true}),
                )
            }
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: getLog was refused: {message:?}");
                (
                    status,
                    json!({"lines": [], "total": 0, "error": message, "refresh": false}),
                )
            }
        })
    }

    /// `GET /logs`: the lines the server keeps of its log, newest first.
    pub(super) fn logs_page(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, fields) = self.log_fields(visit)?;
        self.page(visit, status, "pages/logs.html", "Logs", "logs", fields)
    }

    /// `GET /logs/_lines`: the lines, which fetch themselves again every
    /// two seconds.
    pub(super) fn logs_lines(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, fields) = self.log_fields(visit)?;
        let status = if status == 200 { 200 } else { STOP_POLLING };
        self.fragment(status, "partials/logs_lines.html", &fields)
    }

    // ---- the oplog --------------------------------------------------------

    fn oplog_fields(&self, visit: &Visit, request: &Request) -> Result<(u16, Value), PageError> {
        let query = OplogQuery::of(request);
        let (status, rows, error) =
            match client::oplog_entries(visit.conn, &query.filter(), query.limit) {
                Ok(entries) => (200, oplog_rows(&entries)?, None),
                Err(e) => {
                    let (status, message) = refusal(e)?;
                    log::warn!("admin console: reading the oplog was refused: {message:?}");
                    (status, Vec::new(), Some(message))
                }
            };
        let ops: Vec<Value> = OPLOG_OPS
            .iter()
            .map(|(op, label)| {
                json!({"op": op, "label": label,
                "checked": query.ops.iter().any(|picked| picked == op)})
            })
            .collect();
        Ok((
            status,
            json!({
                "rows": rows,
                "error": error,
                "poll_error": null,
                "refresh": error.is_none(),
                "limit": query.limit,
                "windows": OPLOG_WINDOWS,
                "ops": ops,
                "ns_query": query.ns,
                "query_string": query.query_string(),
            }),
        ))
    }

    /// `GET /oplog?limit=&op=&ns=`: the newest entries of `local.oplog.rs`.
    pub(super) fn oplog_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        let (status, fields) = self.oplog_fields(visit, request)?;
        self.page(visit, status, "pages/oplog.html", "Oplog", "oplog", fields)
    }

    /// `GET /oplog/_rows`: the table's body, which fetches itself again
    /// every few seconds with the page's filter.
    pub(super) fn oplog_rows(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        let (status, mut fields) = self.oplog_fields(visit, request)?;
        if status == 200 {
            return self.fragment(200, "partials/oplog_rows.html", &fields);
        }
        // The page says a refusal above its table; the table's body on its
        // own says it in a row.
        fields["poll_error"] = fields["error"].take();
        self.fragment(STOP_POLLING, "partials/oplog_rows.html", &fields)
    }

    // ---- the profiler -----------------------------------------------------

    fn profiler_rendered(
        &self,
        visit: &Visit,
        db: &str,
        refused: Option<(u16, Vec<String>)>,
        notice: Option<&str>,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let mut status = 200;
        let mut errors: Vec<String> = Vec::new();
        let mut refuse = |what: &str, e: ClientError| -> Result<(), PageError> {
            let (refused, message) = refusal(e)?;
            log::warn!("admin console: {what} on {db:?} was refused: {message:?}");
            // Not allowed outranks any other refusal.
            if status != 403 {
                status = refused;
            }
            errors.push(message);
            Ok(())
        };
        let state = match client::profile_state(visit.conn, db) {
            Ok(state) => Some(state),
            Err(e) => {
                refuse("profile", e)?;
                None
            }
        };
        let rows = match client::profile_entries(visit.conn, db, PROFILE_ENTRIES) {
            Ok(entries) => profile_rows(&entries)?,
            Err(e) => {
                refuse("reading system.profile", e)?;
                Vec::new()
            }
        };
        if let Some((refused, messages)) = refused {
            // What the form was refused for is what was asked about.
            status = refused;
            errors.splice(0..0, messages);
        }
        // What was typed stays in a form that was refused; otherwise the
        // form shows the settings as they are.
        let typed = |name: &str, current: Option<String>| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .or(current)
                .unwrap_or_default()
        };
        self.page(
            visit,
            status,
            "pages/profiler.html",
            "Profiler",
            "profiler",
            json!({
                "db_name": db,
                "known": state.is_some(),
                "level": typed("level", state.as_ref().map(|s| s.level.to_string())),
                "slowms": typed("slowms", state.as_ref().map(|s| s.slowms.to_string())),
                "sample_rate": typed(
                    "sample_rate",
                    state.as_ref().map(|s| s.sample_rate.to_string()),
                ),
                "rows": rows,
                "shown": PROFILE_ENTRIES,
                "errors": errors,
                "notice": notice.filter(|notice| !notice.is_empty()),
            }),
        )
    }

    /// `GET /profiler?db=`: the database's profiling level, the server's
    /// threshold and sample rate, and the newest entries of the
    /// database's `system.profile`.
    pub(super) fn profiler_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        self.profiler_rendered(
            visit,
            database_of(request),
            None,
            request.query("notice"),
            &[],
        )
    }

    /// `POST /profiler?db=`: the `profile` command, with the form's level,
    /// threshold and sample rate.
    pub(super) fn set_profiler(
        &self,
        visit: &Visit,
        request: &Request,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let db = database_of(request);
        let refused = match profile_settings(form) {
            Err(errors) => (400, errors),
            Ok((level, slowms, sample_rate)) => {
                match client::set_profile(visit.conn, db, level, slowms, sample_rate) {
                    Ok(_) => {
                        log::info!("admin console: the profiling level of {db:?} set to {level}");
                        return Ok(see_other(&format!(
                            "/profiler?db={}&notice={}",
                            crate::render::encode_segment(db),
                            crate::render::encode_segment(&format!(
                                "Profiling level of {db} set to {level}."
                            )),
                        )));
                    }
                    Err(e) => {
                        let (status, message) = write_refusal(e)?;
                        log::warn!(
                            "admin console: setting the profiler of {db:?} was refused: \
                             {message:?}"
                        );
                        (status, vec![message])
                    }
                }
            }
        };
        self.profiler_rendered(visit, db, Some(refused), None, form)
    }
}

/// The database a page's address names (`?db=`), `admin` when it names
/// none: where mongod keeps its users, and the Python console's default.
pub(super) fn database_of(request: &Request) -> &str {
    request
        .query("db")
        .filter(|db| !db.is_empty())
        .unwrap_or("admin")
}

/// What a table's body shows in place of its rows when the server
/// refused them: the refusal, and nothing that asks again.
fn refused_rows(what: &str, error: ClientError) -> Result<Value, PageError> {
    let (_, message) = refusal(error)?;
    log::warn!("admin console: {what} was refused: {message:?}");
    Ok(json!({"rows": [], "refresh": false, "poll_error": message}))
}

fn not_a_number(what: &str) -> PageError {
    PageError::not_found(&format!("That is not {what}."))
}

fn operation_id(raw: &str) -> Result<i64, PageError> {
    raw.parse().map_err(|_| not_a_number("an operation's id"))
}

fn cursor_id(raw: &str) -> Result<i64, PageError> {
    raw.parse().map_err(|_| not_a_number("a cursor's id"))
}

fn namespace_of(request: &Request) -> Result<&str, PageError> {
    request
        .query("ns")
        .filter(|ns| !ns.is_empty())
        .ok_or_else(|| PageError {
            status: 400,
            summary: "The address names no namespace (ns).".to_string(),
            detail: None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn form(fields: &[(&str, &str)]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn an_operation_row_is_what_current_op_said_and_no_more() {
        let rows = operation_rows(
            &[
                doc! {"type": "op", "desc": "conn9", "connectionId": 9_i64, "client": "10.0.0.1:5",
                "appName": "<b>app</b>", "active": true, "opid": 41_i64, "secs_running": 3_i64,
                "op": "getmore", "ns": "shop.orders", "command": {"getMore": 7_i64},
                "effectiveUsers": [{"user": "ann", "db": "admin"}]},
                // An idle connection, as mongod lists one: no operation.
                doc! {"type": "op", "desc": "conn4", "connectionId": 4, "client": "10.0.0.2:6",
                "active": false},
                // One of the console's own, and a client that only says it is.
                doc! {"type": "op", "desc": "conn2", "connectionId": 2, "appName": crate::APP_NAME,
                "active": true, "opid": 40, "op": "command", "ns": "admin.$cmd",
                "command": {"currentOp": 1}},
                doc! {"type": "op", "desc": "conn3", "connectionId": 3, "appName": crate::APP_NAME,
                "client": "10.0.0.3:7", "active": true, "opid": 39},
                doc! {"type": "idleCursor", "ns": "shop.orders"},
            ],
            // The console's own connections, by the server's ids for them.
            &|id| id == 2,
        );
        let said: Vec<_> = rows
            .iter()
            .map(|row| (row["desc"].as_str().unwrap(), &row["opid"], &row["own"]))
            .collect();
        assert_eq!(
            said,
            [
                ("conn2", &json!(40), &json!(true)),
                ("conn3", &json!(39), &json!(false)),
                ("conn4", &json!(null), &json!(false)),
                ("conn9", &json!(41), &json!(false)),
            ]
        );
        assert_eq!(rows[3]["users"], json!(["ann@admin"]));
        assert_eq!(rows[3]["command"], json!("getMore"));
        assert_eq!(rows[3]["secs"], json!(3));
        assert_eq!(rows[2]["active"], json!(false));
        assert_eq!(rows[2]["op"], json!(null));
    }

    #[test]
    fn a_cursor_row_is_an_idle_cursor_or_one_being_read() {
        let created = bson::DateTime::from_millis(1_797_800_127_727);
        let rows = cursor_rows(&[
            doc! {"type": "idleCursor", "ns": "shop.orders", "cursor": {
            "cursorId": 6_097_217_329_508_529_661_i64, "createdDate": created,
            "nDocsReturned": 10_i64, "nBatchesReturned": 1_i64, "tailable": false,
            "awaitData": false, "noCursorTimeout": true,
            "originatingCommand": {"find": "orders", "filter": {}}}},
            doc! {"type": "op", "ns": "shop.$cmd.aggregate", "opid": 5, "cursor": {
            "cursorId": 12_i64, "tailable": true, "awaitData": true,
            "originatingCommand": {"aggregate": 1, "pipeline": [],
            "comment": crate::feeds::FEED_COMMENT}}},
            doc! {"type": "op", "ns": "admin.$cmd", "opid": 6},
            doc! {"type": "idleCursor", "ns": "", "cursor": {"cursorId": 13_i64}},
        ]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["id"], json!("12"));
        assert_eq!(rows[0]["own"], json!(true));
        assert_eq!(rows[0]["in_use"], json!(true));
        assert_eq!(rows[0]["opened_by"], json!("aggregate"));
        assert_eq!(rows[0]["killable"], json!(true));
        assert_eq!(rows[1]["killable"], json!(false));
        // All 64 bits of the id, as text.
        assert_eq!(rows[2]["id"], json!("6097217329508529661"));
        assert_eq!(rows[2]["created"], json!("2026-12-20T20:55:27.727Z"));
        assert_eq!(rows[2]["no_timeout"], json!(true));
        assert_eq!(rows[2]["own"], json!(false));
        assert_eq!(rows[2]["returned"], json!(10));
    }

    #[test]
    fn a_log_line_has_its_control_characters_written_out() {
        assert_eq!(shown_line("plain\ttext\n"), "plain\ttext");
        assert_eq!(
            shown_line("a\u{1b}[31mred\u{1b}[0m\rb\u{7}\u{0}\n"),
            "a\\u{1b}[31mred\\u{1b}[0m\\u{d}b\\u{7}\\u{0}"
        );
        // A line end inside a line would make it two.
        assert_eq!(shown_line("one\ntwo\n"), "one\\u{a}two");
        assert_eq!(shown_line("<script>"), "<script>");
    }

    #[test]
    fn the_oplog_is_asked_for_what_the_address_says() {
        let query = OplogQuery::of(&Request::get(
            "/oplog?limit=500&op=i&op=x&op=d&op=i&ns=shop.a%2Bb",
        ));
        assert_eq!((query.limit, query.ns.as_str()), (500, "shop.a+b"));
        assert_eq!(query.ops, ["i", "d"]);
        assert_eq!(
            query.filter(),
            doc! {"op": {"$in": ["i", "d"]}, "ns": {"$regex": "shop\\.a\\+b"}}
        );
        assert_eq!(query.query_string(), "limit=500&op=i&op=d&ns=shop.a%2Bb");
        // Every character a pattern reads as its own, and only those.
        assert_eq!(
            regex_literal("a\\b.c+d*e?(f)|[g]{h}^i$ <j> \"k\"=l-m"),
            "a\\\\b\\.c\\+d\\*e\\?\\(f\\)\\|\\[g\\]\\{h\\}\\^i\\$ <j> \"k\"=l-m"
        );
        let resting = OplogQuery::of(&Request::get("/oplog"));
        assert_eq!(resting.limit, 50);
        assert_eq!(resting.filter(), doc! {});
        assert_eq!(resting.query_string(), "limit=50");
        for (raw, limit) in [("0", 1), ("-4", 1), ("999999", 5000), ("many", 50)] {
            let query = OplogQuery::of(&Request::get(&format!("/oplog?limit={raw}")));
            assert_eq!(query.limit, limit, "{raw}");
        }
    }

    #[test]
    fn the_profiler_form_is_a_level_and_two_optional_numbers() {
        assert_eq!(
            profile_settings(&form(&[
                ("level", "2"),
                ("slowms", "5"),
                ("sample_rate", "0.5")
            ])),
            Ok((2, Some(5), Some(0.5)))
        );
        assert_eq!(
            profile_settings(&form(&[
                ("level", "0"),
                ("slowms", ""),
                ("sample_rate", " ")
            ])),
            Ok((0, None, None))
        );
        assert_eq!(
            profile_settings(&form(&[
                ("level", "3"),
                ("slowms", "soon"),
                ("sample_rate", "NaN")
            ])),
            Err(vec![
                "Level must be 0, 1 or 2.".to_string(),
                "slowms must be a whole number of milliseconds.".to_string(),
                "sampleRate must be a number.".to_string(),
            ])
        );
        assert!(profile_settings(&form(&[])).is_err());
    }

    #[test]
    fn a_profile_entry_failed_when_it_says_so() {
        let rows = profile_rows(&[
            doc! {"op": "update", "ns": "shop.orders", "millis": 0, "user": "",
            "ts": bson::DateTime::from_millis(0)},
            doc! {"op": "query", "ns": "shop.orders", "ok": 0.0, "errMsg": "unknown <op>",
            "millis": 4, "user": "ann@admin"},
        ])
        .unwrap();
        assert_eq!(rows[0]["failed"], json!(false));
        assert_eq!(rows[0]["user"], json!(null));
        assert_eq!(rows[0]["ts"], json!("1970-01-01T00:00:00Z"));
        assert_eq!(rows[1]["failed"], json!(true));
        assert_eq!(rows[1]["error"], json!("unknown <op>"));
        assert_eq!(rows[1]["user"], json!("ann@admin"));
        assert!(rows[1]["json"]
            .as_str()
            .unwrap()
            .contains("\"$numberInt\": \"4\""));
    }
}
