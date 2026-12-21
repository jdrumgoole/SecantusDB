//! The pages that change something: a collection created, modified or
//! renamed (`routers/databases.py`), a document edited or deleted
//! (`routers/collection.py`), and the insert page (`routers/insert.py`).
//!
//! Every request here has passed `Gate::allows_write` in [`crate::App`]:
//! it carries the console's token where only the console's own pages or a
//! script that holds it can put it, never just the browser's cookies.
//!
//! What the server refuses is said in the server's words where the
//! operator is looking, the page or the modal, with a 4xx status (403 when
//! the refusal is access control), and logged. A write command answers
//! `ok: 1` when a write of its failed, with the failure in `writeErrors`:
//! that is read too (`client::WriteOutcome`), so a duplicate key is never
//! reported as a success.
//!
//! Names are passed to the server as they were typed: not trimmed, not
//! checked. The server is the judge of a namespace.

use bson::oid::ObjectId;
use sha2::{Digest as _, Sha256};

use super::*;
use crate::extjson;

/// The status of a page whose write the server refused: the operator's
/// request was not one the server would carry out.
pub(super) fn write_status(code: Option<i32>) -> u16 {
    if code == Some(UNAUTHORIZED) {
        403
    } else {
        400
    }
}

/// Why a write did not happen, for the page: its status and its message.
/// Any failure that is not the server's answer ends the request.
pub(super) fn write_refusal(error: ClientError) -> Result<(u16, String), PageError> {
    match error {
        ClientError::Command { code, message, .. } => Ok((write_status(code), message)),
        ClientError::Request(message) => Ok((400, message)),
        other => Err(PageError::from_client(other)),
    }
}

/// The first value of the form field `name`, or nothing.
pub(super) fn field<'a>(form: &'a [(String, String)], name: &str) -> &'a str {
    form.iter()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

/// A lifecycle form's options: Extended JSON, an object; empty is `{}`.
fn parse_options(raw: &str, what: &str) -> Result<Document, String> {
    if raw.trim().is_empty() {
        return Ok(Document::new());
    }
    extjson::parse_document(raw, what)
}

/// The insert page's documents: one document, an array of them, or one a
/// line (NDJSON, blank lines ignored).
fn parse_documents(raw: &str) -> Result<Vec<Document>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("Document(s) field is required.".to_string());
    }
    let document = |value: Value, what: &str| match Bson::try_from(value) {
        Ok(Bson::Document(doc)) => Ok(doc),
        Ok(_) => Err(format!("{what} is not a JSON object.")),
        Err(e) => Err(format!("{what} is not valid Extended JSON: {e}")),
    };
    // The whole text as one JSON value first: the usual cases.
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return match value {
            Value::Object(_) => Ok(vec![document(value, "The document")?]),
            Value::Array(items) if items.is_empty() => Err("Document array is empty.".to_string()),
            Value::Array(items) => items
                .into_iter()
                .enumerate()
                .map(|(i, item)| {
                    if item.is_object() {
                        document(item, &format!("Element {i}"))
                    } else {
                        Err(format!("Element {i} is not a JSON object."))
                    }
                })
                .collect(),
            _ => Err("Documents must be a JSON object or array of objects.".to_string()),
        };
    }
    // Then a document a line.
    let mut docs = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let what = format!("Line {}", number + 1);
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("{what} is not valid Extended JSON: {e}"))?;
        if !value.is_object() {
            return Err(format!("{what} is not a JSON object."));
        }
        docs.push(document(value, &what)?);
    }
    if docs.is_empty() {
        return Err("No documents to insert.".to_string());
    }
    Ok(docs)
}

/// `doc` with an `_id`, as a driver sends it: a document without one gets
/// a new ObjectId, first.
fn with_id(doc: Document) -> Document {
    if doc.contains_key("_id") {
        return doc;
    }
    let mut out = Document::new();
    out.insert("_id", ObjectId::new());
    out.extend(doc);
    out
}

/// What the editor's form carries to say which document it was opened on:
/// the SHA-256 of the document's canonical Extended JSON, which names
/// every value's type and keeps the fields' order. Not a secret and not a
/// proof of anything: a form that carries another gets "the document was
/// changed", and one that carries the right one is compared again by the
/// server as it writes.
fn fingerprint(doc: &Document) -> Result<String, PageError> {
    let text = extjson::canonical_compact(doc).map_err(PageError::internal)?;
    Ok(Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(super) fn see_other(location: &str) -> Response {
    Response::text(303, "").with_header("Location", location)
}

/// A fragment for htmx to put in `#modal`, whatever element the request
/// was to fill and whatever its status: `modal-shell.js` lets a reply
/// bound for `#modal` be swapped in even when it is an error, which htmx
/// on its own would drop without a word.
pub(super) fn into_modal(response: Response) -> Response {
    response
        .with_header("HX-Retarget", "#modal")
        .with_header("HX-Reswap", "innerHTML")
}

const DOCUMENT_GONE: &str = "Document no longer exists.";
const DOCUMENT_CHANGED: &str = "The document was changed by someone else after this editor was \
                                opened. Nothing was saved: close this, open the document again \
                                and make the change again.";

impl Pages {
    /// The handler for a request that changes something. `None`: no such
    /// route.
    pub fn write(
        &self,
        request: &Request,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Option<Result<Response, PageError>> {
        let segments = segments(&request.path)?;
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        Some(match (request.method.as_str(), segments.as_slice()) {
            ("POST", ["insert"]) => self.insert(visit, form),
            ("POST", ["db", db, "collections"]) => self.create_collection(visit, db, form),
            ("POST", ["db", db, coll, "collmod"]) => self.coll_mod(visit, db, coll, form),
            ("POST", ["db", db, coll, "rename"]) => self.rename_collection(visit, db, coll, form),
            ("POST", ["db", db, coll, "docs", token]) => {
                self.replace_document(visit, db, coll, token, form)
            }
            ("DELETE", ["db", db, coll, "docs", token]) => {
                self.delete_document(visit, db, coll, token)
            }
            ("POST", ["db", db, coll, "indexes"]) => {
                self.create_index(request, visit, db, coll, form)
            }
            ("DELETE", ["db", db, coll, "indexes", name]) => self.drop_index(visit, db, coll, name),
            ("POST", ["query", "find"]) => self.query_find(visit, form),
            ("POST", ["query", "aggregate"]) => self.query_aggregate(visit, form),
            ("POST", ["query", "runCommand"]) => self.query_run_command(visit, form),
            ("DELETE", ["connections", opid]) => self.kill_op(visit, opid),
            ("DELETE", ["cursors", id]) => self.kill_cursor(visit, request, id),
            ("POST", ["profiler"]) => self.set_profiler(visit, request, form),
            ("POST", ["users"]) => self.create_user(visit, request, form),
            ("POST", ["users", db, user, "password"]) => {
                self.set_user_password(visit, db, user, form)
            }
            ("POST", ["users", db, user, "roles"]) => self.set_user_roles(visit, db, user, form),
            ("DELETE", ["users", db, user]) => self.drop_user(visit, db, user),
            ("POST", ["roles"]) => self.create_role(visit, request, form),
            ("POST", ["roles", db, role]) => self.update_role(visit, db, role, form),
            ("DELETE", ["roles", db, role]) => self.drop_role(visit, db, role),
            ("POST", ["maintenance", action @ ("fsync" | "prune-oplog" | "prune-ttl")]) => {
                self.maintenance_action(visit, action)
            }
            ("POST", ["maintenance", tool @ ("validate" | "compact")]) => {
                self.collection_tool(visit, tool, form)
            }
            ("DELETE", ["maintenance", "databases", db]) => self.drop_database(visit, db),
            ("DELETE", ["maintenance", "collections", db, coll]) => {
                self.drop_collection(visit, db, coll)
            }
            ("POST", ["backup", "archive"]) => self.backup_archive(visit, form),
            ("POST", ["backup", "restore-archive"]) => self.restore_archive(visit, form),
            ("POST", ["backup", "base-snapshot"]) => self.base_snapshot(visit, form),
            _ => return None,
        })
    }

    /// The methods the path of `request` answers to, for a 405's `Allow`.
    pub fn allowed_methods(request: &Request) -> &'static str {
        let segments = segments(&request.path).unwrap_or_default();
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        match segments.as_slice() {
            ["insert"] | ["login"] => "GET, HEAD, POST",
            ["logout"] => "POST",
            // The page of a collection named `collections`, and the form
            // that creates a collection.
            ["db", _, "collections"] => "GET, HEAD, POST",
            ["db", _, _, "collmod" | "rename"] => "POST",
            ["db", _, _, "docs", _] => "GET, HEAD, POST, DELETE",
            // The page of the indexes, and the form that creates one.
            ["db", _, _, "indexes"] => "GET, HEAD, POST",
            // The table's body, and an index that happens to be named so.
            ["db", _, _, "indexes", "_rows"] => "GET, HEAD, DELETE",
            ["db", _, _, "indexes", _] => "DELETE",
            ["query", "find" | "aggregate" | "runCommand"] => "POST",
            // The tables' bodies, and an operation or a cursor to kill.
            ["connections" | "cursors", "_rows"] => "GET, HEAD",
            ["connections" | "cursors", _] => "DELETE",
            ["profiler" | "users" | "roles"] => "GET, HEAD, POST",
            ["users", _, _, "password" | "roles"] => "GET, HEAD, POST",
            ["users", _, _] => "DELETE",
            ["roles", _, _] => "POST, DELETE",
            ["maintenance", "fsync" | "prune-oplog" | "prune-ttl" | "validate" | "compact"] => {
                "POST"
            }
            ["maintenance", "databases", _] | ["maintenance", "collections", _, _] => "DELETE",
            ["backup", "archive" | "restore-archive" | "base-snapshot"] => "POST",
            _ => "GET, HEAD",
        }
    }

    /// An error as a modal, for a request htmx made: the View, Edit and
    /// Delete buttons, and what their modals submit.
    pub fn error_modal(&self, error: &PageError) -> Response {
        let fields = json!({"summary": error.summary});
        match self.templates.render("partials/error_modal.html", &fields) {
            Ok(html) => into_modal(Response::html(error.status, html)),
            Err(broken) => {
                log::error!("admin console: the error modal did not render: {broken}");
                Response::text(error.status, &error.summary)
            }
        }
    }

    // ---- collections ----------------------------------------------------

    /// The collections page again, with why the form on it did nothing.
    fn collections_refused(
        &self,
        visit: &Visit,
        db: &str,
        error: ClientError,
    ) -> Result<Response, PageError> {
        let (status, message) = write_refusal(error)?;
        log::warn!("admin console: a change to {db:?}'s collections was refused: {message:?}");
        self.collections_page(visit, db, Some((status, message)), None)
    }

    /// Back to the collections page, by GET, saying what was done: a
    /// reload of the page that follows does not send the form again.
    fn collections_done(db: &str, notice: &str) -> Response {
        log::info!("admin console: {notice:?}");
        see_other(&format!(
            "/db/{}?notice={}",
            crate::render::encode_segment(db),
            crate::render::encode_segment(notice)
        ))
    }

    /// `POST /db/{db}/collections`: `create`, with `name` and the
    /// `options` document as typed.
    fn create_collection(
        &self,
        visit: &Visit,
        db: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let name = field(form, "name");
        let created = parse_options(field(form, "options"), "Options")
            .map_err(ClientError::Request)
            .and_then(|options| client::create_collection(visit.conn, db, name, &options));
        match created {
            Ok(()) => Ok(Pages::collections_done(db, &format!("Created {db}.{name}"))),
            Err(e) => self.collections_refused(visit, db, e),
        }
    }

    /// `POST /db/{db}/{coll}/collmod`: `collMod`, with the `changes`
    /// document as typed.
    fn coll_mod(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let modified = parse_options(field(form, "changes"), "Changes")
            .map_err(ClientError::Request)
            .and_then(|changes| {
                if changes.is_empty() {
                    return Err(ClientError::Request(
                        "Changes document is required — collMod with no changes is a no-op."
                            .to_string(),
                    ));
                }
                client::coll_mod(visit.conn, db, coll, &changes)
            });
        match modified {
            Ok(()) => Ok(Pages::collections_done(
                db,
                &format!("Modified {db}.{coll}"),
            )),
            Err(e) => self.collections_refused(visit, db, e),
        }
    }

    /// `POST /db/{db}/{coll}/rename`: `renameCollection` to `target`, a
    /// name in this database or `otherdb.name`; `drop_target` when the
    /// box was ticked (a box that is not sends nothing).
    fn rename_collection(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let target = field(form, "target");
        let drop_target = !field(form, "drop_target").is_empty();
        match client::rename_collection(visit.conn, db, coll, target, drop_target) {
            Ok(()) => Ok(Pages::collections_done(
                db,
                &format!(
                    "Renamed {db}.{coll} to {}",
                    client::rename_target(db, target)
                ),
            )),
            Err(e) => self.collections_refused(visit, db, e),
        }
    }

    // ---- documents ------------------------------------------------------

    fn id_of(token: &str) -> Result<Bson, PageError> {
        pagination::decode_id(token)
            .map_err(|e| PageError::not_found(&format!("Bad document id token: {e}.")))
    }

    fn stored(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        id: &Bson,
    ) -> Result<Document, PageError> {
        client::get_doc(visit.conn, db, coll, id)
            .map_err(PageError::from_client)?
            .ok_or_else(|| PageError::not_found("Document not found."))
    }

    /// The edit modal. `body` is the text in its box, `loaded` says which
    /// document the editor was opened on ([`fingerprint`]), and `refused`
    /// is why the last save did nothing.
    #[allow(clippy::too_many_arguments)]
    fn edit_modal(
        &self,
        db: &str,
        coll: &str,
        token: &str,
        id: &Bson,
        body: &str,
        loaded: &str,
        refused: Option<(u16, String)>,
        editable: bool,
    ) -> Result<Response, PageError> {
        let (status, error) = match refused {
            Some((status, message)) => (status, Some(message)),
            None => (200, None),
        };
        let fields = json!({
            "db_name": db,
            "coll_name": coll,
            "id_token": token,
            "doc_id": id_display(id),
            "doc_json": body,
            "loaded": loaded,
            "error": error,
            "editable": editable,
        });
        let response = self
            .templates
            .render("partials/doc_edit_modal.html", &fields)
            .map(|html| Response::html(status, html))
            .map_err(PageError::internal)?;
        Ok(if status == 200 {
            response
        } else {
            into_modal(response)
        })
    }

    /// `GET /db/{db}/{coll}/docs/{token}/edit`: the document in the
    /// editor, as canonical Extended JSON, which names every value's type:
    /// saved untouched, it is stored as it was.
    fn edit_document(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        token: &str,
    ) -> Result<Response, PageError> {
        let id = Pages::id_of(token)?;
        let doc = self.stored(visit, db, coll, &id)?;
        let text = extjson::canonical_pretty(&doc).map_err(PageError::internal)?;
        match extjson::round_trips(&doc) {
            Ok(()) => {
                let loaded = fingerprint(&doc)?;
                self.edit_modal(db, coll, token, &id, &text, &loaded, None, true)
            }
            // Shown, and not editable: a save would store something else.
            Err(why) => self.edit_modal(
                db,
                coll,
                token,
                &id,
                &text,
                "",
                Some((200, format!("This document cannot be edited here: {why}."))),
                false,
            ),
        }
    }

    /// `POST /db/{db}/{coll}/docs/{token}`: replace the document with the
    /// editor's text (`body`).
    ///
    /// The rules:
    ///
    /// * the document replaced is the one whose `_id` the address names;
    ///   the text may leave `_id` out, and may not give another (nor the
    ///   same number as another type);
    /// * it is replaced only if it is still the document the editor was
    ///   opened on. The form carries that document's [`fingerprint`]
    ///   (`loaded`); the document is read again and must have the same
    ///   one, and the `update` that replaces it compares the stored
    ///   document with the one just read as it writes, so nothing can
    ///   come between the comparison and the write. A document that has
    ///   gone, or that someone changed in the meantime, is reported (409)
    ///   and nothing is written. The Python console had no such rule: its
    ///   save overwrote whatever was there;
    /// * never an upsert: a save cannot create a document.
    fn replace_document(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        token: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let id = Pages::id_of(token)?;
        let (body, loaded) = (field(form, "body"), field(form, "loaded"));
        let refuse = |status: u16, message: String| {
            log::warn!(
                "admin console: an edit of a document of {db:?}.{coll:?} was refused: {message:?}"
            );
            self.edit_modal(
                db,
                coll,
                token,
                &id,
                body,
                loaded,
                Some((status, message)),
                true,
            )
        };
        let current = match client::get_doc(visit.conn, db, coll, &id) {
            Ok(Some(current)) => current,
            Ok(None) => return refuse(409, DOCUMENT_GONE.to_string()),
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                return refuse(status, message);
            }
        };
        if fingerprint(&current)? != loaded {
            return refuse(409, DOCUMENT_CHANGED.to_string());
        }
        // The stored `_id`, with its own type: the token's is the same
        // number, and may be another width.
        let Some(stored_id) = current.get("_id").cloned() else {
            return Err(PageError::internal(
                "a stored document has no _id".to_string(),
            ));
        };
        let mut new_doc = match extjson::parse_document(body, "Document") {
            Ok(doc) => doc,
            Err(e) => return refuse(400, e),
        };
        match new_doc.get("_id") {
            Some(given) if !extjson::same(given, &stored_id) => {
                return refuse(400, "_id is immutable.".to_string())
            }
            Some(_) => {}
            None => {
                let mut with_id = Document::new();
                with_id.insert("_id", stored_id.clone());
                with_id.extend(new_doc);
                new_doc = with_id;
            }
        }
        // The server reads an update document whose first field starts
        // with `$` as update operators, which would change the document in
        // place rather than replace it with what the editor shows.
        if let Some(operator) = new_doc.keys().find(|k| k.starts_with('$')) {
            return refuse(
                400,
                format!(
                    "A top-level field name cannot start with $ ({operator}): the server would \
                     read the document as update operators, not as a document."
                ),
            );
        }
        let replaced =
            client::replace_if_unchanged(visit.conn, db, coll, &stored_id, &current, &new_doc)
                .and_then(client::WriteOutcome::done);
        match replaced {
            Ok(1) => {}
            Ok(0) => {
                // Nothing with that _id is the document read a moment ago:
                // gone, or changed. Which, for the message.
                let now =
                    client::get_doc(visit.conn, db, coll, &id).map_err(PageError::from_client)?;
                return refuse(
                    409,
                    match now {
                        None => DOCUMENT_GONE.to_string(),
                        Some(_) => DOCUMENT_CHANGED.to_string(),
                    },
                );
            }
            Ok(n) => {
                return Err(PageError::internal(format!(
                    "a replacement of one document matched {n}"
                )))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                return refuse(status, message);
            }
        }
        log::info!("admin console: a document of {db:?}.{coll:?} was replaced");
        let row = json!({
            "db_name": db,
            "coll_name": coll,
            "row": {
                "id": id_display(&stored_id),
                "id_token": token,
                "json": pretty_json(&new_doc)?,
            },
        });
        self.templates
            .render("partials/doc_row.html", &row)
            .map(|html| Response::html(200, html).with_header("HX-Trigger", "doc-saved"))
            .map_err(PageError::internal)
    }

    /// `GET /db/{db}/{coll}/docs/{token}/delete-confirm`: the document,
    /// and a box to type its `_id` in before the button works.
    fn delete_confirm(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        token: &str,
    ) -> Result<Response, PageError> {
        let id = Pages::id_of(token)?;
        let doc = self.stored(visit, db, coll, &id)?;
        let fields = json!({
            "db_name": db,
            "coll_name": coll,
            "id_token": token,
            "doc_id": id_display(&id),
            "doc_json": pretty_json(&doc)?,
        });
        self.templates
            .render("partials/doc_delete_modal.html", &fields)
            .map(|html| Response::html(200, html))
            .map_err(PageError::internal)
    }

    /// `DELETE /db/{db}/{coll}/docs/{token}`: delete the document whose
    /// `_id` the address names. The reply is empty, which htmx swaps in
    /// for the row. A document that was already gone is gone: its row
    /// goes too.
    fn delete_document(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        token: &str,
    ) -> Result<Response, PageError> {
        let id = Pages::id_of(token)?;
        let deleted =
            client::delete_doc(visit.conn, db, coll, &id).and_then(client::WriteOutcome::done);
        match deleted {
            Ok(n) => {
                log::info!("admin console: {n} document(s) of {db:?}.{coll:?} deleted");
                Ok(Response::html(200, String::new()).with_header("HX-Trigger", "doc-deleted"))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!("admin console: a delete from {db:?}.{coll:?} was refused: {message:?}");
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }

    // ---- the insert page ------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn insert_rendered(
        &self,
        visit: &Visit,
        status: u16,
        db: &str,
        coll: &str,
        docs: &str,
        errors: Vec<String>,
        result: Option<(i64, String)>,
    ) -> Result<Response, PageError> {
        // Suggestions for the database box: having none is not an error.
        let mut databases: Vec<String> = match client::list_databases(visit.conn) {
            Ok(databases) => databases
                .iter()
                .filter_map(|d| d.get_str("name").ok())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect(),
            Err(e) => {
                log::debug!("admin console: no database names for the insert page: {e}");
                Vec::new()
            }
        };
        databases.sort();
        let result = result.map(|(count, json)| json!({"inserted_count": count, "json": json}));
        self.page(
            visit,
            status,
            "pages/insert.html",
            "Insert",
            "insert",
            json!({
                "databases": databases,
                "form": {"db": db, "coll": coll, "docs": docs},
                "errors": errors,
                "result": result,
            }),
        )
    }

    /// `GET /insert`.
    fn insert_page(&self, visit: &Visit) -> Result<Response, PageError> {
        self.insert_rendered(visit, 200, "", "", "", Vec::new(), None)
    }

    /// `GET /insert/_collections?db=`: the collection names of `db`, for
    /// the collection box's suggestions. None (a database that is not
    /// there, or not this user's to list) is an empty list.
    pub(super) fn insert_collections(&self, visit: &Visit, request: &Request) -> Response {
        let db = request.query("db").unwrap_or_default();
        let mut names = if db.is_empty() {
            Vec::new()
        } else {
            client::collection_names(visit.conn, db).unwrap_or_else(|e| {
                log::debug!(
                    "admin console: no collection names of {db:?} for the insert page: {e}"
                );
                Vec::new()
            })
        };
        names.sort();
        Response::json(200, &json!({"collections": names}))
    }

    /// `POST /insert`: insert `docs` (one document, an array, or one a
    /// line) into `db`.`coll`, in order.
    fn insert(&self, visit: &Visit, form: &[(String, String)]) -> Result<Response, PageError> {
        let (db, coll, raw) = (field(form, "db"), field(form, "coll"), field(form, "docs"));
        let mut errors = Vec::new();
        if db.is_empty() {
            errors.push("Database is required.".to_string());
        }
        if coll.is_empty() {
            errors.push("Collection is required.".to_string());
        }
        let docs = match parse_documents(raw) {
            Ok(docs) => docs,
            Err(e) => {
                errors.push(e);
                Vec::new()
            }
        };
        if !errors.is_empty() {
            return self.insert_rendered(visit, 400, db, coll, raw, errors, None);
        }
        let docs: Vec<Document> = docs.into_iter().map(with_id).collect();
        let outcome = match client::insert_many(visit.conn, db, coll, &docs) {
            Ok(outcome) => outcome,
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!(
                    "admin console: an insert into {db:?}.{coll:?} was refused: {message:?}"
                );
                return self.insert_rendered(visit, status, db, coll, raw, vec![message], None);
            }
        };
        if let Some((code, message)) = outcome.error {
            log::warn!(
                "admin console: an insert into {db:?}.{coll:?} failed after {} of {} documents: \
                 {message:?}",
                outcome.n,
                docs.len()
            );
            let mut errors = vec![message];
            // In order, and stopped at the first failure: the ones before
            // it are in the collection, and sending the same text again
            // would collide with them.
            if docs.len() > 1 {
                errors.push(format!(
                    "{} of the {} documents were inserted before this error; the rest were not.",
                    outcome.n,
                    docs.len()
                ));
            }
            return self.insert_rendered(visit, write_status(code), db, coll, raw, errors, None);
        }
        if outcome.n != docs.len() as i64 {
            return Err(PageError::internal(format!(
                "the server reported no error and {} of {} documents inserted",
                outcome.n,
                docs.len()
            )));
        }
        log::info!(
            "admin console: {} document(s) inserted into {db:?}.{coll:?}",
            outcome.n
        );
        let ids: Vec<Bson> = docs.iter().filter_map(|d| d.get("_id").cloned()).collect();
        let summary = extjson::relaxed_pretty(&bson::doc! {
            "acknowledged": true,
            "insertedCount": outcome.n,
            "insertedIds": ids,
        })
        .map_err(PageError::internal)?;
        // The names stay for the next insert; the documents are done with.
        self.insert_rendered(
            visit,
            200,
            db,
            coll,
            "",
            Vec::new(),
            Some((outcome.n, summary)),
        )
    }

    /// The pages of this module that only read: the insert page, its
    /// suggestions, and the two modals. `None`: not one of them.
    pub(super) fn write_pages(
        &self,
        request: &Request,
        visit: &Visit,
        segments: &[&str],
    ) -> Option<Result<Response, PageError>> {
        Some(match segments {
            ["insert"] => self.insert_page(visit),
            ["insert", "_collections"] => Ok(self.insert_collections(visit, request)),
            ["db", db, coll, "indexes"] => self.indexes_page(visit, db, coll),
            ["db", db, coll, "indexes", "_rows"] => self.indexes_rows(visit, db, coll),
            ["db", db, coll, "indexes", name, "drop-confirm"] => {
                self.index_drop_confirm(visit, db, coll, name)
            }
            ["db", db, coll, "explain"] => self.explain(visit, request, db, coll),
            ["db", db, coll, "schema"] => self.schema_page(visit, request, db, coll),
            ["db", db, coll, "geo"] => self.geo_page(visit, request, db, coll),
            ["query"] => self.query_page(visit, request),
            ["query", "_collections"] => Ok(self.insert_collections(visit, request)),
            ["query", "history", id] => Ok(self.query_history_entry(visit, id)),
            ["db", db, coll, "docs", token, "edit"] => self.edit_document(visit, db, coll, token),
            ["db", db, coll, "docs", token, "delete-confirm"] => {
                self.delete_confirm(visit, db, coll, token)
            }
            ["connections"] => self.connections_page(visit),
            ["connections", "_rows"] => self.connections_rows(visit),
            ["connections", opid, "kill-confirm"] => self.kill_op_confirm(visit, opid),
            ["cursors"] => self.cursors_page(visit),
            ["cursors", "_rows"] => self.cursors_rows(visit),
            ["cursors", id, "kill-confirm"] => self.kill_cursor_confirm(visit, request, id),
            ["logs"] => self.logs_page(visit),
            ["logs", "_lines"] => self.logs_lines(visit),
            ["oplog"] => self.oplog_page(visit, request),
            ["oplog", "_rows"] => self.oplog_rows(visit, request),
            ["profiler"] => self.profiler_page(visit, request),
            ["users"] => self.users_page(visit, request),
            ["users", db, user, "password"] => self.user_password_modal(db, user),
            ["users", db, user, "roles"] => self.user_roles_modal(visit, db, user),
            ["users", db, user, "drop-confirm"] => self.user_drop_confirm(visit, db, user),
            ["roles"] => self.roles_page(visit, request),
            ["roles", db, role, "edit"] => self.role_edit_modal(visit, db, role),
            ["roles", db, role, "drop-confirm"] => self.role_drop_confirm(db, role),
            ["maintenance"] => self.maintenance_page(visit, request),
            ["maintenance", "databases", db, "drop-confirm"] => self.drop_database_confirm(db),
            ["maintenance", "drop-collection"] => self.drop_collection_confirm(request),
            ["backup"] => self.backup_page(visit, request),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn documents_are_one_an_array_or_one_a_line() {
        assert_eq!(parse_documents(r#" {"a": 1} "#), Ok(vec![doc! {"a": 1}]));
        assert_eq!(
            parse_documents(r#"[{"a": 1}, {"b": {"$numberLong": "2"}}]"#),
            Ok(vec![doc! {"a": 1}, doc! {"b": 2_i64}])
        );
        assert_eq!(
            parse_documents("{\"a\": 1}\n\n  \n{\"b\": 2}\r\n{\"c\": 3}"),
            Ok(vec![doc! {"a": 1}, doc! {"b": 2}, doc! {"c": 3}])
        );
        // A document over several lines is one document, not NDJSON.
        assert_eq!(
            parse_documents("{\n  \"a\": 1,\n  \"b\": 2\n}"),
            Ok(vec![doc! {"a": 1, "b": 2}])
        );
    }

    #[test]
    fn what_cannot_be_inserted_is_said_with_its_place() {
        for (text, says) in [
            ("", "Document(s) field is required."),
            ("  \n ", "Document(s) field is required."),
            ("[]", "Document array is empty."),
            ("[{\"a\": 1}, 2]", "Element 1 is not a JSON object."),
            ("5", "Documents must be a JSON object or array of objects."),
            (
                "\"x\"",
                "Documents must be a JSON object or array of objects.",
            ),
            ("{\"a\": 1}\n[1]", "Line 2 is not a JSON object."),
            (
                "{\"$oid\": \"5f1d7f3e9c1e4b0001a1b2c3\"}",
                "The document is not a JSON object.",
            ),
        ] {
            assert_eq!(parse_documents(text), Err(says.to_string()), "{text}");
        }
        for (text, starts) in [
            ("{\"a\": 1}\n{nope", "Line 2 is not valid Extended JSON: "),
            ("{nope", "Line 1 is not valid Extended JSON: "),
            (
                "{\"a\": {\"$oid\": \"x\"}}",
                "The document is not valid Extended JSON: ",
            ),
            (
                "[{\"a\": 1}, {\"a\": {\"$oid\": \"x\"}}]",
                "Element 1 is not valid Extended JSON: ",
            ),
        ] {
            let said = parse_documents(text).unwrap_err();
            assert!(said.starts_with(starts), "{text}: {said}");
        }
    }

    #[test]
    fn a_document_without_an_id_gets_one_first_and_one_with_keeps_its_own() {
        let given = with_id(doc! {"a": 1, "_id": 7});
        assert_eq!(given, doc! {"a": 1, "_id": 7});
        assert_eq!(given.keys().next().map(String::as_str), Some("a"));
        let made = with_id(doc! {"a": 1});
        assert_eq!(made.keys().collect::<Vec<_>>(), ["_id", "a"]);
        assert!(matches!(made.get("_id"), Some(Bson::ObjectId(_))));
        assert_ne!(with_id(doc! {}).get("_id"), with_id(doc! {}).get("_id"));
    }

    #[test]
    fn options_are_a_document_and_empty_is_none() {
        assert_eq!(parse_options("", "Options"), Ok(Document::new()));
        assert_eq!(parse_options("  ", "Options"), Ok(Document::new()));
        assert_eq!(
            parse_options(r#"{"capped": true, "size": 4096}"#, "Options"),
            Ok(doc! {"capped": true, "size": 4096})
        );
        assert_eq!(
            parse_options("[1]", "Changes").unwrap_err(),
            "Changes must be a JSON object."
        );
        assert!(parse_options("{", "Changes")
            .unwrap_err()
            .starts_with("Changes is not valid Extended JSON: "));
    }

    #[test]
    fn a_refused_write_is_the_operators_400_or_access_controls_403() {
        assert_eq!(write_status(Some(13)), 403);
        assert_eq!(write_status(Some(11000)), 400);
        assert_eq!(write_status(Some(121)), 400);
        assert_eq!(write_status(None), 400);
    }

    #[test]
    fn a_fingerprint_tells_types_and_field_order_apart() {
        let of = |doc: Document| fingerprint(&doc).unwrap_or_default();
        let base = of(doc! {"_id": 1, "a": 5_i32, "b": 1});
        assert_eq!(base.len(), 64);
        assert_eq!(base, of(doc! {"_id": 1, "a": 5_i32, "b": 1}));
        assert_ne!(base, of(doc! {"_id": 1, "a": 5_i64, "b": 1}));
        assert_ne!(base, of(doc! {"_id": 1, "a": 5.0_f64, "b": 1}));
        assert_ne!(base, of(doc! {"_id": 1, "b": 1, "a": 5_i32}));
    }
}
