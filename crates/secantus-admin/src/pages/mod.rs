//! The pages: one handler per route (`routers/*.py`).
//!
//! A handler asks the server for what its page shows (through
//! [`crate::client`]) and renders a template. What can go wrong is handled
//! in one of three ways, none of them a blank page with a 200:
//!
//! * what the operator typed is wrong (a filter that is not JSON, an edited
//!   page token): the page, with the reason on it;
//! * the server refused a command the page needs: the page, with the
//!   server's message on it and a line in the log. Status 403 when the
//!   refusal is the server's access control (the user who logged in may
//!   not run it), 502 for any other. (A write the server refused is the
//!   operator's request refused, 400: see `writes`);
//! * anything else (no reply at all, a reply of the wrong shape, a template
//!   that does not render): the error page, status 500, and a line in the
//!   log, written by [`crate::App`].

use std::sync::Arc;

use bson::{Bson, Document};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};

use crate::backend::{Backend, Connection};
use crate::client::{self, ClientError, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
use crate::format;
use crate::http::{Request, Response};
use crate::pagination;
use crate::render::Templates;
use crate::session::Login;

mod geo;
mod indexes;
mod maint;
mod ops;
mod query;
mod schema;
mod users;
mod writes;

/// mongod's `Unauthorized`: the server's access control said no.
const UNAUTHORIZED: i32 = 13;

/// The status of a page whose command the server refused.
fn refused_status(code: Option<i32>) -> u16 {
    if code == Some(UNAUTHORIZED) {
        403
    } else {
        502
    }
}

/// Who a page is rendered for, and on whose connection its commands run.
pub struct Visit<'a> {
    /// The connection: the logged-in user's on a server with access
    /// control, the console's unauthenticated one on a server without.
    pub conn: &'a dyn Connection,
    /// Who is logged in, on a server where anyone must be.
    pub login: Option<&'a Login>,
    /// Whether the sidebar's links are off: no one is logged in and
    /// someone must be, so every one of them would lead to the login page.
    pub locked: bool,
}

/// A request that ends in the error page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageError {
    pub status: u16,
    /// What the page says.
    pub summary: String,
    /// What the log says; `None` for an outcome that is the client's own
    /// doing (an address that names nothing) and no fault of the server.
    pub detail: Option<String>,
}

impl PageError {
    pub fn not_found(summary: &str) -> PageError {
        PageError {
            status: 404,
            summary: summary.to_string(),
            detail: None,
        }
    }

    pub fn internal(detail: String) -> PageError {
        PageError {
            status: 500,
            summary: format!("The console could not complete this request: {detail}"),
            detail: Some(detail),
        }
    }

    /// A failure that is not the server refusing a command.
    fn from_client(error: ClientError) -> PageError {
        match error {
            ClientError::Command { code, message, .. } => PageError {
                status: refused_status(code),
                summary: message.clone(),
                detail: Some(message),
            },
            other => PageError::internal(other.to_string()),
        }
    }
}

/// The server's refusal of a command, for a page that shows it in place:
/// the page's status and the server's message. Any other failure ends the
/// request.
fn refusal(error: ClientError) -> Result<(u16, String), PageError> {
    match error {
        ClientError::Command { code, message, .. } => Ok((refused_status(code), message)),
        other => Err(PageError::from_client(other)),
    }
}

/// The path's segments, percent-decoded. `None` when the path names nothing
/// this console could serve (an empty segment, bytes that are not UTF-8).
fn segments(path: &str) -> Option<Vec<String>> {
    let rest = path.strip_prefix('/')?;
    if rest.is_empty() {
        return Some(Vec::new());
    }
    // One trailing slash is the same page; `//` is not the root.
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    rest.split('/')
        .map(|segment| {
            if segment.is_empty() {
                return None;
            }
            percent_decode_str(segment)
                .decode_utf8()
                .ok()
                .map(|s| s.into_owned())
        })
        .collect()
}

/// A document as the pages show it: relaxed Extended JSON, indented, keys
/// in the document's own order.
fn pretty_json(doc: &Document) -> Result<String, PageError> {
    serde_json::to_string_pretty(&Bson::Document(doc.clone()).into_relaxed_extjson())
        .map_err(|e| PageError::internal(format!("a document could not be shown as JSON: {e}")))
}

/// An `_id` as the first column shows it.
fn id_display(id: &Bson) -> String {
    match id {
        Bson::ObjectId(oid) => oid.to_hex(),
        Bson::String(s) => s.clone(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Decimal128(d) => d.to_string(),
        other => other.clone().into_relaxed_extjson().to_string(),
    }
}

/// The collection viewer's filter: Extended JSON, an object, or nothing.
fn parse_filter(raw: &str) -> Result<Document, String> {
    if raw.trim().is_empty() {
        return Ok(Document::new());
    }
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("Filter is not valid JSON: {e}"))?;
    if !value.is_object() {
        return Err("Filter must be a JSON object.".to_string());
    }
    match Bson::try_from(value) {
        Ok(Bson::Document(doc)) => Ok(doc),
        // `{"$oid": "..."}` alone is an ObjectId, not a filter.
        Ok(_) => Err("Filter must be a JSON object.".to_string()),
        Err(e) => Err(format!("Filter is not valid Extended JSON: {e}")),
    }
}

fn clamp_page_size(raw: Option<&str>) -> i64 {
    raw.and_then(|s| s.trim().parse::<i64>().ok())
        .map_or(DEFAULT_PAGE_SIZE, |n| n.clamp(1, MAX_PAGE_SIZE))
}

/// The handlers, over one backend.
pub struct Pages {
    backend: Arc<dyn Backend>,
    templates: Templates,
    /// The console's token, for the hidden field of its forms.
    token: String,
}

impl Pages {
    pub fn new(backend: Arc<dyn Backend>, token: String) -> Result<Pages, String> {
        Ok(Pages {
            backend,
            templates: Templates::new()?,
            token,
        })
    }

    /// What every page's chrome reads: its title, the sidebar entry to
    /// mark, the server the console administers, who is logged in, and the
    /// token its forms carry (see `Gate::allows_write`).
    fn context(&self, visit: &Visit, title: &str, active: &str) -> serde_json::Map<String, Value> {
        let info = self.backend.server_info();
        let mut context = serde_json::Map::new();
        context.insert("title".to_string(), json!(title));
        context.insert("active".to_string(), json!(active));
        context.insert("nav_locked".to_string(), json!(visit.locked));
        context.insert(
            "login".to_string(),
            match visit.login {
                Some(login) => json!({"user": login.user, "db": login.db}),
                None => Value::Null,
            },
        );
        context.insert("form_token".to_string(), json!(self.token));
        context.insert(
            "server".to_string(),
            json!({
                "uri": format!("mongodb://{}", info.address),
                "label": format!("SecantusDB {}", info.version),
            }),
        );
        context
    }

    fn page(
        &self,
        visit: &Visit,
        status: u16,
        template: &str,
        title: &str,
        active: &str,
        fields: Value,
    ) -> Result<Response, PageError> {
        let mut context = self.context(visit, title, active);
        if let Value::Object(fields) = fields {
            context.extend(fields);
        }
        self.templates
            .render(template, &Value::Object(context))
            .map(|html| Response::html(status, html))
            .map_err(PageError::internal)
    }

    /// The error page for `error`. If even that does not render, plain
    /// text with the same status: never nothing.
    pub fn error_page(&self, visit: &Visit, error: &PageError) -> Response {
        let title = match error.status {
            403 => "Not allowed",
            404 => "Not found",
            405 => "Method not allowed",
            _ => "Error",
        };
        match self.page(
            visit,
            error.status,
            "pages/error.html",
            title,
            "",
            json!({"summary": error.summary, "back": "/"}),
        ) {
            Ok(response) => response,
            Err(broken) => {
                log::error!(
                    "admin console: the error page did not render: {}",
                    broken.detail.unwrap_or_default()
                );
                Response::text(error.status, &error.summary)
            }
        }
    }

    /// The login form (`GET /login`, and `POST /login` when it did not log
    /// in): `message` says why not, and `user` and `db` are what was typed,
    /// to be typed over. Never the password.
    pub fn login_page(
        &self,
        visit: &Visit,
        status: u16,
        message: Option<&str>,
        user: &str,
        db: &str,
    ) -> Result<Response, PageError> {
        self.page(
            visit,
            status,
            "pages/login.html",
            "Log in",
            "",
            json!({
                "message": message,
                "user": user,
                "db": db,
                "idle_minutes": crate::session::IDLE.as_secs() / 60,
            }),
        )
    }

    /// The handler for `request`'s path. `/static/` and the method are
    /// [`crate::App`]'s.
    pub fn route(&self, request: &Request, visit: &Visit) -> Result<Response, PageError> {
        let nowhere = || PageError::not_found("There is no page at this address.");
        let segments = segments(&request.path).ok_or_else(nowhere)?;
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        match segments.as_slice() {
            [] => self.dashboard(visit),
            ["server"] => self.server(visit),
            ["changestream"] => self.changestream(visit, request),
            ["db"] => self.databases(visit),
            ["db", db] => self.collections_page(visit, db, None, request.query("notice")),
            ["db", db, coll] => self.collection(visit, request, db, coll),
            ["db", db, coll, "docs", token] => self.document(visit, request, db, coll, token),
            other => self
                .write_pages(request, visit, other)
                .unwrap_or_else(|| Err(nowhere())),
        }
    }

    /// `GET /healthz`: the console is up, and whether the server it
    /// administers answers a `ping`. Open (no token, no login): it says nothing else.
    /// `conn` is the console's own unauthenticated connection, and `ping`
    /// is a command the server answers to anyone.
    pub fn healthz(&self, conn: &dyn Connection) -> Response {
        let (mongo_ok, mongo_detail) = match client::ping(conn) {
            Ok(()) => (true, "ok".to_string()),
            Err(e) => {
                log::warn!("admin console: /healthz: the server did not answer ping: {e}");
                (false, e.to_string())
            }
        };
        Response::json(
            200,
            &json!({
                "ok": true,
                "version": self.backend.server_info().version,
                "mongo_ok": mongo_ok,
                "mongo_detail": mongo_detail,
            }),
        )
    }

    /// `GET /changestream`: the change stream viewer. The page is the
    /// controls; the events come over `/events/changes/{scope}`
    /// (`crate::feeds`), which the page opens when Watch is pressed, or at
    /// once when its address names a scope. What the address says is put
    /// back in the controls, so a reload or a shared link watches the same
    /// thing with the same options.
    fn changestream(&self, visit: &Visit, request: &Request) -> Result<Response, PageError> {
        let given = |name: &str| request.query(name).unwrap_or_default();
        let or = |name: &str, resting: &str| match given(name) {
            "" => resting.to_string(),
            value => value.to_string(),
        };
        self.page(
            visit,
            200,
            "pages/changestream.html",
            "Change stream",
            "changestream",
            json!({
                "initial": {
                    "scope": or("scope", "cluster"),
                    // Whether the address named a scope: then the page
                    // watches as it loads.
                    "watch": !given("scope").is_empty(),
                    "db": given("db"),
                    "coll": given("coll"),
                    "fullDocument": or("fullDocument", "default"),
                    "fullDocumentBeforeChange": or("fullDocumentBeforeChange", "off"),
                    "resumeAfter": given("resumeAfter"),
                    "startAfter": given("startAfter"),
                    "startAtOperationTime": given("startAtOperationTime"),
                    "pipeline": given("pipeline"),
                },
            }),
        )
    }

    /// `GET /`: the dashboard. Its tiles are one `serverStatus`, read as
    /// the page is made, so the page has its figures before any script
    /// runs; the feed `/events/metrics` (`crate::feeds`) then moves them
    /// and draws the charts.
    fn dashboard(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, snapshot, error) = match client::server_status(visit.conn) {
            Ok(status) => (200, status, None),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: serverStatus was refused: {message}");
                (status, Document::new(), Some(message))
            }
        };
        let section = |name: &str| snapshot.get_document(name).cloned().unwrap_or_default();
        let (connections, opcounters, network) = (
            section("connections"),
            section("opcounters"),
            section("network"),
        );
        let counters = ["insert", "query", "update", "delete", "getmore", "command"];
        let opcounters: serde_json::Map<String, Value> = counters
            .iter()
            .map(|c| (c.to_string(), json!(client::as_i64(opcounters.get(*c)))))
            .collect();
        // A rate needs two samples and this is one: no figure, not a zero.
        let delta: serde_json::Map<String, Value> = counters
            .iter()
            .chain(["requests"].iter())
            .map(|c| (c.to_string(), json!("–")))
            .collect();
        self.page(
            visit,
            status,
            "pages/dashboard.html",
            "Dashboard",
            "dashboard",
            json!({
                "snapshot": {
                    "uptime": client::as_i64(snapshot.get("uptime")),
                    "connections": {
                        "current": client::as_i64(connections.get("current")),
                        "totalCreated": client::as_i64(connections.get("totalCreated")),
                    },
                    "opcounters": opcounters,
                    "delta": delta,
                    "requests": client::as_i64(network.get("numRequests")),
                },
                "snapshot_error": error,
            }),
        )
    }

    /// `GET /db`: the databases and their sizes.
    fn databases(&self, visit: &Visit) -> Result<Response, PageError> {
        let (status, databases, error) = match client::list_databases(visit.conn) {
            Ok(databases) => (200, databases, None),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: listDatabases was refused: {message}");
                (status, Vec::new(), Some(message))
            }
        };
        let databases: Vec<Value> = databases
            .iter()
            .map(|db| {
                json!({
                    "name": db.get_str("name").unwrap_or_default(),
                    "sizeOnDisk": client::as_i64(db.get("sizeOnDisk")),
                })
            })
            .collect();
        self.page(
            visit,
            status,
            "pages/databases.html",
            "Databases",
            "databases",
            json!({"databases": databases, "error": error}),
        )
    }

    /// `GET /db/{db}`: the database's collections, with their figures and
    /// the forms that create, modify and rename one. `refused` is why one
    /// of those forms did nothing (the page's status and the message), and
    /// `notice` what one of them did, from the address it redirected to.
    ///
    /// The list is shown even under a refusal: a rejected `create` leaves
    /// the collections perfectly readable, and a blank page would lose
    /// what the operator needs to correct the input.
    fn collections_page(
        &self,
        visit: &Visit,
        db: &str,
        refused: Option<(u16, String)>,
        notice: Option<&str>,
    ) -> Result<Response, PageError> {
        let listed = client::list_collections_with_stats(visit.conn, db);
        let (mut status, rows, mut errors) = match listed {
            Ok(rows) => (200, rows, Vec::new()),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: listing {db:?}'s collections was refused: {message}");
                (status, Vec::new(), vec![message])
            }
        };
        if let Some((refused_status, message)) = refused {
            // The form's refusal is what was asked about: first, and the
            // page's status.
            status = refused_status;
            errors.insert(0, message);
        }
        let collections: Vec<Value> = rows
            .iter()
            .map(|row| {
                let (stats, stats_error) = match &row.stats {
                    Ok(stats) => (
                        json!({
                            "count": stats.count,
                            "dataSize": stats.data_size,
                            "indexSize": stats.index_size,
                        }),
                        Value::Null,
                    ),
                    Err(why) => (Value::Null, json!(why)),
                };
                json!({
                    "name": row.name,
                    "stats": stats,
                    "stats_error": stats_error,
                    "capped": matches!(row.options.get("capped"), Some(Bson::Boolean(true))),
                    "validator": row.options.get_document("validator").is_ok_and(|v| !v.is_empty()),
                    "view": row.kind == "view",
                })
            })
            .collect();
        self.page(
            visit,
            status,
            "pages/collections.html",
            &format!("Collections in {db}"),
            "databases",
            json!({
                "db_name": db,
                "collections": collections,
                "errors": errors,
                "notice": notice.filter(|notice| !notice.is_empty()),
            }),
        )
    }

    /// `GET /db/{db}/{coll}`: one page of the collection's documents, in
    /// `_id` order. `filter` (Extended JSON, not naming `_id`), `sort`
    /// (`asc` or `desc`), `page_size` (1 to 200, 50 by default) and
    /// `cursor` (the token a page's "Next page" link carries).
    fn collection(
        &self,
        visit: &Visit,
        request: &Request,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        let raw_filter = request.query("filter").unwrap_or_default();
        let descending = request.query("sort") == Some("desc");
        let raw_cursor = request.query("cursor").filter(|c| !c.is_empty());
        let page_size = clamp_page_size(request.query("page_size"));

        let mut status = 200;
        let mut errors: Vec<String> = Vec::new();
        let mut rows: Vec<Value> = Vec::new();
        let mut next_cursor: Option<String> = None;
        match parse_filter(raw_filter) {
            Err(message) => errors.push(message),
            Ok(filter) => {
                let cursor = match raw_cursor.map(pagination::decode_id) {
                    Some(Ok(id)) => Some(id),
                    Some(Err(e)) => {
                        errors.push(format!(
                            "Invalid page cursor — restarting from the first page ({e})."
                        ));
                        None
                    }
                    None => None,
                };
                match client::paged_collection(
                    visit.conn,
                    db,
                    coll,
                    &filter,
                    descending,
                    cursor.as_ref(),
                    page_size,
                ) {
                    Ok(page) => {
                        for doc in &page.rows {
                            let id = doc.get("_id");
                            rows.push(json!({
                                "id": id.map(id_display),
                                "id_token": id.and_then(|id| pagination::encode_id(id).ok()),
                                "json": pretty_json(doc)?,
                            }));
                        }
                        next_cursor = page.next;
                        if let Some(why) = page.next_error {
                            errors.push(format!(
                                "There are more documents, but no link to them: {why}."
                            ));
                        }
                    }
                    // The operator's own filter (it names `_id`).
                    Err(ClientError::Request(message)) => errors.push(message),
                    Err(e) => {
                        let (refused, message) = refusal(e)?;
                        log::warn!("admin console: find on {db}.{coll} was refused: {message}");
                        status = refused;
                        errors.push(message);
                    }
                }
            }
        }
        self.page(
            visit,
            status,
            "pages/collection.html",
            &format!("{db}.{coll}"),
            "databases",
            json!({
                "db_name": db,
                "coll_name": coll,
                "raw_filter": raw_filter,
                "sort": if descending { "desc" } else { "asc" },
                "page_size": page_size,
                "rows": rows,
                "next_cursor": next_cursor,
                "is_first_page": raw_cursor.is_none(),
                "errors": errors,
            }),
        )
    }

    /// `GET /db/{db}/{coll}/docs/{token}`: one document, read-only. htmx
    /// (the collection page's View button) gets the modal; the address
    /// opened on its own gets a page.
    fn document(
        &self,
        visit: &Visit,
        request: &Request,
        db: &str,
        coll: &str,
        token: &str,
    ) -> Result<Response, PageError> {
        let id = pagination::decode_id(token)
            .map_err(|e| PageError::not_found(&format!("Bad document id token: {e}.")))?;
        let doc = client::get_doc(visit.conn, db, coll, &id)
            .map_err(PageError::from_client)?
            .ok_or_else(|| PageError::not_found("Document not found."))?;
        let fields = json!({
            "db_name": db,
            "coll_name": coll,
            "doc_id": id_display(&id),
            "doc_json": pretty_json(&doc)?,
        });
        if request.header("HX-Request") == Some("true") {
            return self
                .templates
                .render("partials/doc_view_modal.html", &fields)
                .map(|html| Response::html(200, html))
                .map_err(PageError::internal);
        }
        self.page(
            visit,
            200,
            "pages/document.html",
            &format!("{db}.{coll}"),
            "databases",
            fields,
        )
    }

    /// `GET /server`: what the server this console administers is.
    fn server(&self, visit: &Visit) -> Result<Response, PageError> {
        let info = self.backend.server_info();
        let mut status = 200;
        let mut errors: Vec<String> = Vec::new();
        let mut ask = |what: &str, asked: Result<Document, ClientError>| match asked {
            Ok(reply) => Ok(reply),
            Err(e) => {
                let (refused, message) = refusal(e)?;
                log::warn!("admin console: {what} was refused: {message}");
                // Not allowed outranks any other refusal: it is the one
                // the reader can do something about (log in as another).
                if status != 403 {
                    status = refused;
                }
                errors.push(format!("{what}: {message}"));
                Ok(Document::new())
            }
        };
        let build = ask("buildInfo", client::build_info(visit.conn))?;
        let server_status = ask("serverStatus", client::server_status(visit.conn))?;

        let on_off = |on: bool| if on { "on" } else { "off" }.to_string();
        let mut rows: Vec<(&str, String)> = vec![
            ("Address", format!("mongodb://{}", info.address)),
            ("SecantusDB version", info.version.clone()),
        ];
        if let Ok(version) = build.get_str("version") {
            rows.push(("MongoDB version it answers as", version.to_string()));
        }
        if let Some(path) = &info.storage_path {
            rows.push(("Storage path", path.clone()));
        }
        if let Ok(engine) = server_status
            .get_document("storageEngine")
            .and_then(|e| e.get_str("name"))
        {
            rows.push(("Storage engine", engine.to_string()));
        }
        rows.push((
            "Replica set",
            info.replica_set
                .clone()
                .unwrap_or_else(|| "none (standalone)".to_string()),
        ));
        rows.push(("Access control", on_off(info.auth_enabled)));
        rows.push(("TLS", on_off(info.tls_enabled)));
        if let Ok(host) = server_status.get_str("host") {
            rows.push(("Host", host.to_string()));
        }
        if let Some(pid) = server_status.get("pid") {
            rows.push(("Process id", client::as_i64(Some(pid)).to_string()));
        }
        if let Some(uptime) = server_status.get("uptime") {
            rows.push((
                "Uptime",
                format::format_uptime_seconds(client::as_i64(Some(uptime))),
            ));
        }
        let rows: Vec<Value> = rows
            .into_iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        self.page(
            visit,
            status,
            "pages/server.html",
            "Server",
            "server",
            json!({"rows": rows, "errors": errors}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn segments_are_decoded_after_the_split() {
        assert_eq!(segments("/"), Some(vec![]));
        assert_eq!(segments("/db"), Some(vec!["db".to_string()]));
        assert_eq!(segments("/db/"), Some(vec!["db".to_string()]));
        // An encoded slash is part of a name, not a separator.
        assert_eq!(
            segments("/db/a%2Fb/c%20d"),
            Some(vec!["db".to_string(), "a/b".to_string(), "c d".to_string()])
        );
        assert_eq!(segments("/db//x"), None);
        assert_eq!(segments("//"), None);
        assert_eq!(segments("/db/%ff"), None);
        assert_eq!(segments("db"), None);
    }

    #[test]
    fn a_filter_is_extended_json_and_an_object() {
        assert_eq!(parse_filter(""), Ok(Document::new()));
        assert_eq!(parse_filter("  \n"), Ok(Document::new()));
        assert_eq!(parse_filter(r#"{"x": 1}"#), Ok(doc! {"x": 1}));
        let oid = bson::oid::ObjectId::parse_str("5f1d7f3e9c1e4b0001a1b2c3").unwrap();
        assert_eq!(
            parse_filter(r#"{"ref": {"$oid": "5f1d7f3e9c1e4b0001a1b2c3"}}"#),
            Ok(doc! {"ref": oid})
        );
        assert!(parse_filter("{nope")
            .unwrap_err()
            .starts_with("Filter is not valid JSON"));
        assert_eq!(
            parse_filter("[1]").unwrap_err(),
            "Filter must be a JSON object."
        );
        assert_eq!(
            parse_filter(r#"{"$oid": "5f1d7f3e9c1e4b0001a1b2c3"}"#).unwrap_err(),
            "Filter must be a JSON object."
        );
    }

    #[test]
    fn the_page_size_is_clamped_and_defaults() {
        assert_eq!(clamp_page_size(None), 50);
        assert_eq!(clamp_page_size(Some("abc")), 50);
        assert_eq!(clamp_page_size(Some("")), 50);
        assert_eq!(clamp_page_size(Some("0")), 1);
        assert_eq!(clamp_page_size(Some("-3")), 1);
        assert_eq!(clamp_page_size(Some("7")), 7);
        assert_eq!(clamp_page_size(Some("100000")), 200);
    }

    #[test]
    fn an_id_reads_as_the_python_console_showed_it() {
        let oid = bson::oid::ObjectId::parse_str("5f1d7f3e9c1e4b0001a1b2c3").unwrap();
        assert_eq!(id_display(&Bson::ObjectId(oid)), "5f1d7f3e9c1e4b0001a1b2c3");
        assert_eq!(id_display(&Bson::Int64(7)), "7");
        assert_eq!(id_display(&Bson::String("a b".into())), "a b");
        assert_eq!(id_display(&Bson::Document(doc! {"a": 1})), r#"{"a":1}"#);
    }
}
