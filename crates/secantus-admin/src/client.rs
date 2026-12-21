//! The commands the pages run, over a [`Connection`] (`client.py`'s
//! `MongoFacade`, without the driver: a command document goes in and the
//! server's reply comes back).

use bson::{doc, Bson, Document};

use crate::backend::{BackendError, Connection};
use crate::pagination::{self, TokenError};

/// The collection viewer's page size when the request names none.
pub const DEFAULT_PAGE_SIZE: i64 = 50;
/// And the largest it will show.
pub const MAX_PAGE_SIZE: i64 = 200;

/// Why a page could not have what it asked the server for.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientError {
    /// The server answered `ok: 0`.
    Command {
        code: Option<i32>,
        code_name: Option<String>,
        message: String,
    },
    /// No reply could be had.
    Backend(BackendError),
    /// The reply was not the shape the command's reply has.
    Shape(String),
    /// The request itself cannot be run (a filter that names `_id`).
    Request(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Command { message, .. } => f.write_str(message),
            ClientError::Backend(e) => write!(f, "the server could not be asked: {e}"),
            ClientError::Shape(what) => write!(f, "unexpected reply from the server: {what}"),
            ClientError::Request(what) => f.write_str(what),
        }
    }
}

impl From<TokenError> for ClientError {
    fn from(e: TokenError) -> Self {
        ClientError::Request(e.0)
    }
}

/// A BSON number as an integer; anything else is 0.
pub fn as_i64(value: Option<&Bson>) -> i64 {
    match value {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(n)) => *n as i64,
        _ => 0,
    }
}

fn is_ok(reply: &Document) -> bool {
    match reply.get("ok") {
        Some(Bson::Double(n)) => *n == 1.0,
        Some(Bson::Int32(n)) => *n == 1,
        Some(Bson::Int64(n)) => *n == 1,
        Some(Bson::Boolean(b)) => *b,
        _ => false,
    }
}

/// Run `command` on `db`; the reply, or the server's refusal as an error.
pub fn run(backend: &dyn Connection, db: &str, command: Document) -> Result<Document, ClientError> {
    run_borrowed(backend, db, &command)
}

fn run_borrowed(
    backend: &dyn Connection,
    db: &str,
    command: &Document,
) -> Result<Document, ClientError> {
    let reply = backend
        .run_command(db, command)
        .map_err(ClientError::Backend)?;
    if is_ok(&reply) {
        return Ok(reply);
    }
    Err(ClientError::Command {
        code: reply.get("code").map(|c| as_i64(Some(c)) as i32),
        code_name: reply.get_str("codeName").ok().map(str::to_string),
        message: reply
            .get_str("errmsg")
            .map(str::to_string)
            .unwrap_or_else(|_| format!("the server refused the command: {reply}")),
    })
}

/// Every document of the cursor `command` opens: its first batch, then each
/// `getMore` until the server closes it. The caller bounds the result (a
/// `limit`, or a command whose reply is small by nature).
fn cursor_all(
    backend: &dyn Connection,
    db: &str,
    command: Document,
) -> Result<Vec<Document>, ClientError> {
    fn take(reply: &Document, field: &str) -> Result<(i64, String, Vec<Document>), ClientError> {
        let cursor = reply
            .get_document("cursor")
            .map_err(|_| ClientError::Shape("no cursor".to_string()))?;
        let batch = cursor
            .get_array(field)
            .map_err(|_| ClientError::Shape(format!("no cursor.{field}")))?;
        let docs = batch
            .iter()
            .map(|d| match d {
                Bson::Document(d) => Ok(d.clone()),
                other => Err(ClientError::Shape(format!(
                    "a {:?} in cursor.{field}",
                    other.element_type()
                ))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let ns = cursor.get_str("ns").unwrap_or_default().to_string();
        Ok((as_i64(cursor.get("id")), ns, docs))
    }

    let (mut id, ns, mut docs) = take(&run(backend, db, command)?, "firstBatch")?;
    while id != 0 {
        let collection = ns.split_once('.').map(|(_, c)| c).unwrap_or_default();
        let more = run(backend, db, doc! {"getMore": id, "collection": collection})?;
        let (next, _, batch) = take(&more, "nextBatch")?;
        docs.extend(batch);
        id = next;
    }
    Ok(docs)
}

/// Whether the server answers (`ping`), and what it said if not.
pub fn ping(backend: &dyn Connection) -> Result<(), ClientError> {
    run(backend, "admin", doc! {"ping": 1}).map(|_| ())
}

pub fn server_status(backend: &dyn Connection) -> Result<Document, ClientError> {
    run(backend, "admin", doc! {"serverStatus": 1})
}

pub fn build_info(backend: &dyn Connection) -> Result<Document, ClientError> {
    run(backend, "admin", doc! {"buildInfo": 1})
}

/// `listDatabases`' entries: `name`, `sizeOnDisk`, `empty`.
pub fn list_databases(backend: &dyn Connection) -> Result<Vec<Document>, ClientError> {
    let reply = run(backend, "admin", doc! {"listDatabases": 1})?;
    let entries = reply
        .get_array("databases")
        .map_err(|_| ClientError::Shape("listDatabases has no databases".to_string()))?;
    Ok(entries
        .iter()
        .filter_map(|e| e.as_document().cloned())
        .collect())
}

/// What `collStats` says of one collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionStats {
    pub count: i64,
    pub data_size: i64,
    pub index_size: i64,
}

/// One row of a database's collection list.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionRow {
    pub name: String,
    /// `collection`, `view` or `timeseries`, as `listCollections` says.
    pub kind: String,
    pub options: Document,
    /// The collection's figures, or why the server would not give them (a
    /// view has none). One collection's refusal does not lose the page,
    /// and is shown as no figure, never as zeros.
    pub stats: Result<CollectionStats, String>,
}

/// The collections of `db`, by name, each with its `collStats` figures.
pub fn list_collections_with_stats(
    backend: &dyn Connection,
    db: &str,
) -> Result<Vec<CollectionRow>, ClientError> {
    let mut rows = Vec::new();
    for entry in cursor_all(backend, db, doc! {"listCollections": 1})? {
        let Ok(name) = entry.get_str("name") else {
            continue;
        };
        let stats = match run(backend, db, doc! {"collStats": name}) {
            Ok(stats) => Ok(CollectionStats {
                count: as_i64(stats.get("count")),
                data_size: as_i64(stats.get("size")),
                index_size: as_i64(stats.get("totalIndexSize")),
            }),
            Err(ClientError::Command { message, .. }) => Err(message),
            // Not a refusal of this one collection: the page fails.
            Err(other) => return Err(other),
        };
        rows.push(CollectionRow {
            name: name.to_string(),
            kind: entry.get_str("type").unwrap_or("collection").to_string(),
            options: entry.get_document("options").cloned().unwrap_or_default(),
            stats,
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// The names of `db`'s collections and views, as the server lists them.
pub fn collection_names(backend: &dyn Connection, db: &str) -> Result<Vec<String>, ClientError> {
    Ok(
        cursor_all(backend, db, doc! {"listCollections": 1, "nameOnly": true})?
            .iter()
            .filter_map(|entry| entry.get_str("name").ok())
            .map(str::to_string)
            .collect(),
    )
}

/// One page of a collection.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub rows: Vec<Document>,
    /// The token of the next page; `None` on the last.
    pub next: Option<String>,
    /// There is a next page and no token can name where it starts.
    pub next_error: Option<String>,
}

/// `page_size` documents of `db.coll` matching `filter`, in `_id` order,
/// after `cursor`. One more than the page is asked for: its presence is how
/// a page knows it is not the last.
pub fn paged_collection(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    filter: &Document,
    descending: bool,
    cursor: Option<&Bson>,
    page_size: i64,
) -> Result<Page, ClientError> {
    if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
        return Err(ClientError::Request(format!(
            "page_size must be between 1 and {MAX_PAGE_SIZE}"
        )));
    }
    let filter = pagination::page_filter(filter, cursor, descending)?;
    let mut rows = cursor_all(
        backend,
        db,
        doc! {
            "find": coll,
            "filter": filter,
            "sort": {"_id": if descending { -1 } else { 1 }},
            "limit": page_size + 1,
        },
    )?;
    let page = page_size as usize;
    let (mut next, mut next_error) = (None, None);
    if rows.len() > page {
        rows.truncate(page);
        match rows.last().and_then(|last| last.get("_id")) {
            Some(id) => match pagination::encode_id(id) {
                Ok(token) => next = Some(token),
                Err(e) => next_error = Some(e.0),
            },
            None => next_error = Some("the page's last document has no _id".to_string()),
        }
    }
    Ok(Page {
        rows,
        next,
        next_error,
    })
}

/// The document of `db.coll` whose `_id` is `id`, if there is one.
pub fn get_doc(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    id: &Bson,
) -> Result<Option<Document>, ClientError> {
    let mut filter = Document::new();
    filter.insert("_id", id.clone());
    Ok(cursor_all(
        backend,
        db,
        doc! {"find": coll, "filter": filter, "limit": 1},
    )?
    .into_iter()
    .next())
}
/// What a write command (`insert`, `update`, `delete`) did. Such a command
/// answers `ok: 1` even when a write of its failed: the failure is in the
/// reply's `writeErrors`, and a caller that read only `ok` would report a
/// duplicate key as a success.
#[derive(Debug, Clone, PartialEq)]
pub struct WriteOutcome {
    /// The reply's `n`: documents inserted, matched or deleted.
    pub n: i64,
    /// The first write error, or failing that the write concern error:
    /// its code and the server's message.
    pub error: Option<(Option<i32>, String)>,
}

impl WriteOutcome {
    fn of(reply: &Document) -> WriteOutcome {
        let described = |e: &Document| {
            (
                e.get("code").map(|c| as_i64(Some(c)) as i32),
                e.get_str("errmsg")
                    .map(str::to_string)
                    .unwrap_or_else(|_| format!("the server reported a write error: {e}")),
            )
        };
        let write_error = reply
            .get_array("writeErrors")
            .ok()
            .and_then(|errors| errors.first())
            .and_then(Bson::as_document)
            .map(described);
        let concern_error = reply.get_document("writeConcernError").ok().map(described);
        WriteOutcome {
            n: as_i64(reply.get("n")),
            error: write_error.or(concern_error),
        }
    }

    /// The outcome when nothing failed; the first failure as the error a
    /// refused command is.
    pub fn done(self) -> Result<i64, ClientError> {
        match self.error {
            None => Ok(self.n),
            Some((code, message)) => Err(ClientError::Command {
                code,
                code_name: None,
                message,
            }),
        }
    }
}

/// `command`, named `name` with the value `target`, then `options`' fields:
/// how `create` and `collMod` take theirs. A field of `options` named as
/// the command is would replace its target, so it is refused.
fn with_options(name: &str, target: &str, options: &Document) -> Result<Document, ClientError> {
    if options.contains_key(name) {
        return Err(ClientError::Request(format!(
            "The options must not have a field named {name}: that is the command itself."
        )));
    }
    let mut command = doc! {name: target};
    command.extend(options.clone());
    Ok(command)
}

/// `create`: the collection `db.name`, with `options` passed through as
/// they are. The server judges the name and every option.
pub fn create_collection(
    backend: &dyn Connection,
    db: &str,
    name: &str,
    options: &Document,
) -> Result<(), ClientError> {
    run(backend, db, with_options("create", name, options)?).map(|_| ())
}

/// `collMod` on `db.coll`, with `changes` passed through as they are.
pub fn coll_mod(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    changes: &Document,
) -> Result<(), ClientError> {
    run(backend, db, with_options("collMod", coll, changes)?).map(|_| ())
}

/// The namespace a rename's `target` names: itself when it has a dot
/// (`otherdb.name`), a collection of `db` when it has none.
pub fn rename_target(db: &str, target: &str) -> String {
    if target.contains('.') {
        target.to_string()
    } else {
        format!("{db}.{target}")
    }
}

/// `renameCollection`, which is run on `admin` and takes whole namespaces.
pub fn rename_collection(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    target: &str,
    drop_target: bool,
) -> Result<(), ClientError> {
    run(
        backend,
        "admin",
        doc! {
            "renameCollection": format!("{db}.{coll}"),
            "to": rename_target(db, target),
            "dropTarget": drop_target,
        },
    )
    .map(|_| ())
}

/// `insert` `docs` into `db.coll`, in order, stopping at the first that
/// fails. Each must have its `_id` already: a driver gives a document
/// without one an ObjectId before it sends it, and so does the caller.
pub fn insert_many(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    docs: &[Document],
) -> Result<WriteOutcome, ClientError> {
    let documents: Vec<Bson> = docs.iter().cloned().map(Bson::Document).collect();
    let reply = run(
        backend,
        db,
        doc! {"insert": coll, "documents": documents, "ordered": true},
    )?;
    Ok(WriteOutcome::of(&reply))
}

/// Replace the document of `db.coll` whose `_id` is `id` with `new_doc`,
/// if it is still `original`, the document the editor was opened on. One
/// `update`: the comparison and the replacement are one operation on the
/// server, so nothing can change the document between them. Never an
/// upsert. `n` is 1 when it was replaced and 0 when no document with that
/// `_id` is `original` any more (it is gone, or it was changed).
///
/// The comparison is the server's `$eq` of the whole document, which
/// tells documents apart by their fields, their order and their values,
/// but takes numbers of equal value and different type for equal. A
/// change by someone else that only made an `int32` 5 an `int64` 5 is
/// therefore not noticed.
pub fn replace_if_unchanged(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    id: &Bson,
    original: &Document,
    new_doc: &Document,
) -> Result<WriteOutcome, ClientError> {
    let mut filter = Document::new();
    filter.insert("_id", id.clone());
    // `$literal`: the original is a value to compare with, whatever field
    // names and strings it holds, never an expression.
    filter.insert(
        "$expr",
        doc! {"$eq": ["$$ROOT", {"$literal": original.clone()}]},
    );
    let reply = run(
        backend,
        db,
        doc! {
            "update": coll,
            "updates": [{"q": filter, "u": new_doc.clone(), "upsert": false, "multi": false}],
            "ordered": true,
        },
    )?;
    Ok(WriteOutcome::of(&reply))
}

/// Delete the document of `db.coll` whose `_id` is `id`. `n` is 0 when
/// there was none.
pub fn delete_doc(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    id: &Bson,
) -> Result<WriteOutcome, ClientError> {
    let mut filter = Document::new();
    filter.insert("_id", id.clone());
    let reply = run(
        backend,
        db,
        doc! {"delete": coll, "deletes": [{"q": filter, "limit": 1}], "ordered": true},
    )?;
    Ok(WriteOutcome::of(&reply))
}

/// `NamespaceNotFound`: the collection is not there.
const NAMESPACE_NOT_FOUND: i32 = 26;

/// The indexes of `db.coll`, as `listIndexes` gives them. None when the
/// collection does not exist: the page shows an empty table, not an error.
pub fn list_indexes(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
) -> Result<Vec<Document>, ClientError> {
    match cursor_all(backend, db, doc! {"listIndexes": coll}) {
        Err(ClientError::Command {
            code: Some(NAMESPACE_NOT_FOUND),
            ..
        }) => Ok(Vec::new()),
        other => other,
    }
}

/// The name a driver gives an index that was given none: each key and its
/// value, joined by `_` (`{a: 1, loc: "2dsphere"}` is `a_1_loc_2dsphere`).
pub fn index_name(key: &Document) -> String {
    let part = |value: &Bson| match value {
        Bson::String(s) => s.clone(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(n) => n.to_string(),
        other => other.to_string(),
    };
    key.iter()
        .map(|(field, value)| format!("{field}_{}", part(value)))
        .collect::<Vec<_>>()
        .join("_")
}

/// `createIndexes` on `db.coll` with the one index `spec` (its `key`, and
/// whatever options were given: the server judges them). A spec without a
/// `name` gets the one a driver would give it, since the command requires
/// one, placed after the key, where the form's own name goes: the server's
/// messages quote the specification in the order it was sent.
pub fn create_index(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    spec: Document,
) -> Result<(), ClientError> {
    let spec = if spec.contains_key("name") {
        spec
    } else {
        let name = spec.get_document("key").map(index_name).unwrap_or_default();
        let mut named = Document::new();
        for (field, value) in spec {
            let is_key = field == "key";
            named.insert(field, value);
            if is_key {
                named.insert("name", name.clone());
            }
        }
        if !named.contains_key("name") {
            named.insert("name", name);
        }
        named
    };
    run(backend, db, doc! {"createIndexes": coll, "indexes": [spec]}).map(|_| ())
}

/// `dropIndexes` on `db.coll` for the one index named `name`.
pub fn drop_index(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    name: &str,
) -> Result<(), ClientError> {
    // `*` is not a name: to `dropIndexes` it means every index.
    if name == "*" {
        return Err(ClientError::Request(
            "* is not an index's name: it would drop every index of the collection.".to_string(),
        ));
    }
    run(backend, db, doc! {"dropIndexes": coll, "index": name}).map(|_| ())
}

/// `explain` of a `find` on `db.coll`, with the execution statistics: the
/// server runs the query to count what it examined.
pub fn explain_find(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    filter: &Document,
    sort: Option<&Document>,
    hint: Option<&Bson>,
) -> Result<Document, ClientError> {
    let mut find = doc! {"find": coll, "filter": filter.clone()};
    if let Some(sort) = sort.filter(|sort| !sort.is_empty()) {
        find.insert("sort", sort.clone());
    }
    if let Some(hint) = hint {
        find.insert("hint", hint.clone());
    }
    run(
        backend,
        db,
        doc! {"explain": find, "verbosity": "executionStats"},
    )
}

/// A `find` for the query page: at most `limit` documents. The server
/// closes the cursor when it has given them, or run out.
pub fn run_find(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    filter: &Document,
    sort: Option<&Document>,
    projection: Option<&Document>,
    limit: i64,
) -> Result<Vec<Document>, ClientError> {
    let mut find = doc! {"find": coll, "filter": filter.clone(), "limit": limit};
    if let Some(sort) = sort.filter(|sort| !sort.is_empty()) {
        find.insert("sort", sort.clone());
    }
    if let Some(projection) = projection.filter(|projection| !projection.is_empty()) {
        find.insert("projection", projection.clone());
    }
    cursor_all(backend, db, find)
}

/// The cursor of a reply: its id, the collection part of its namespace
/// (what `getMore` and `killCursors` are told), and the batch under `field`.
pub fn cursor_batch(
    reply: &Document,
    field: &str,
) -> Result<(i64, String, Vec<Document>), ClientError> {
    let cursor = reply
        .get_document("cursor")
        .map_err(|_| ClientError::Shape("no cursor".to_string()))?;
    let docs = cursor
        .get_array(field)
        .map_err(|_| ClientError::Shape(format!("no cursor.{field}")))?
        .iter()
        .map(|d| match d {
            Bson::Document(d) => Ok(d.clone()),
            other => Err(ClientError::Shape(format!(
                "a {:?} in cursor.{field}",
                other.element_type()
            ))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let ns = cursor.get_str("ns").unwrap_or_default();
    let collection = ns.split_once('.').map(|(_, c)| c).unwrap_or_default();
    Ok((as_i64(cursor.get("id")), collection.to_string(), docs))
}

/// An `aggregate` for the query page: the first `limit` documents of the
/// pipeline's result. The pipeline is run as typed (nothing is added to
/// it), so a result longer than `limit` leaves a cursor open on the
/// server: that cursor is killed before this returns, whether it returns
/// documents or an error.
pub fn run_aggregate(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    pipeline: &[Document],
    limit: usize,
) -> Result<Vec<Document>, ClientError> {
    let first = run(
        backend,
        db,
        doc! {"aggregate": coll, "pipeline": pipeline.to_vec(), "cursor": {}},
    )?;
    let (mut id, collection, mut docs) = cursor_batch(&first, "firstBatch")?;
    let mut failed = None;
    while id != 0 && docs.len() < limit {
        let more = run(
            backend,
            db,
            doc! {"getMore": id, "collection": collection.as_str()},
        )
        .and_then(|more| cursor_batch(&more, "nextBatch"));
        match more {
            Ok((next, _, batch)) => {
                docs.extend(batch);
                id = next;
            }
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    if id != 0 {
        // Not exhausted: not left open. (After a failed `getMore` the
        // server has usually closed it already, and says so.)
        let killed = run(
            backend,
            db,
            doc! {"killCursors": collection.as_str(), "cursors": [id]},
        );
        match (&failed, killed) {
            (None, Err(e)) => return Err(e),
            (None, Ok(reply)) => {
                let gone = |field: &str| {
                    reply
                        .get_array(field)
                        .is_ok_and(|ids| ids.iter().any(|c| as_i64(Some(c)) == id))
                };
                if !gone("cursorsKilled") && !gone("cursorsNotFound") {
                    return Err(ClientError::Shape(format!(
                        "the cursor the query opened was not closed: {reply}"
                    )));
                }
            }
            (Some(_), _) => {}
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    docs.truncate(limit);
    Ok(docs)
}

/// A command typed into the query page's runCommand box: the server's
/// reply whatever it says, and whether it says `ok`. A refusal is a reply
/// the operator wants to read, not a failure of the page.
pub fn run_shell(
    backend: &dyn Connection,
    db: &str,
    command: &Document,
) -> Result<(Document, bool), ClientError> {
    let reply = backend
        .run_command(db, command)
        .map_err(ClientError::Backend)?;
    let ok = is_ok(&reply);
    Ok((reply, ok))
}

// ---- operations: what is running, the log, the profiler, the oplog --------

/// The documents under `field` of `reply`, an array of them.
fn documents(reply: &Document, field: &str) -> Result<Vec<Document>, ClientError> {
    reply
        .get_array(field)
        .map_err(|_| ClientError::Shape(format!("no {field}")))?
        .iter()
        .map(|d| match d {
            Bson::Document(d) => Ok(d.clone()),
            other => Err(ClientError::Shape(format!(
                "a {:?} in {field}",
                other.element_type()
            ))),
        })
        .collect()
}

/// What the server is doing, for every user: `currentOp` with `$all`, which
/// on mongod lists the connections that are idle as well as the operations
/// that are running.
pub fn current_ops(backend: &dyn Connection) -> Result<Vec<Document>, ClientError> {
    let reply = run(backend, "admin", doc! {"currentOp": 1, "$all": true})?;
    documents(&reply, "inprog")
}

/// The server's open cursors, for every user: the rows of `$currentOp`
/// with `idleCursors` that have a cursor, which is each idle cursor and
/// each one a `getMore` is reading now.
pub fn open_cursors(backend: &dyn Connection) -> Result<Vec<Document>, ClientError> {
    let stage = doc! {"$currentOp": {"allUsers": true, "idleCursors": true}};
    let rows = cursor_all(
        backend,
        "admin",
        doc! {"aggregate": 1, "pipeline": [stage], "cursor": {}},
    )?;
    Ok(rows
        .into_iter()
        .filter(|row| row.get_document("cursor").is_ok())
        .collect())
}

/// `killOp` for the operation `opid`. The server answers `ok` whether or
/// not an operation has that id, as mongod does ("attempting to kill op").
pub fn kill_op(backend: &dyn Connection, opid: i64) -> Result<(), ClientError> {
    run(backend, "admin", doc! {"killOp": 1, "op": opid}).map(|_| ())
}

/// `killCursors` for the cursor `id` of the namespace `ns`; whether the
/// server says it killed it.
pub fn kill_cursor(backend: &dyn Connection, ns: &str, id: i64) -> Result<bool, ClientError> {
    let Some((db, coll)) = ns
        .split_once('.')
        .filter(|(db, coll)| !db.is_empty() && !coll.is_empty())
    else {
        return Err(ClientError::Request(format!(
            "{ns:?} is not a namespace (database.collection)."
        )));
    };
    let reply = run(backend, db, doc! {"killCursors": coll, "cursors": [id]})?;
    Ok(reply
        .get_array("cursorsKilled")
        .is_ok_and(|ids| ids.iter().any(|killed| as_i64(Some(killed)) == id)))
}

/// `getLog` of the log `name`: how many lines were ever written to it, and
/// the lines the server still has, oldest first.
pub fn get_log(backend: &dyn Connection, name: &str) -> Result<(i64, Vec<String>), ClientError> {
    let reply = run(backend, "admin", doc! {"getLog": name})?;
    let lines = reply
        .get_array("log")
        .map_err(|_| ClientError::Shape("no log".to_string()))?
        .iter()
        .map(|line| match line {
            Bson::String(line) => Ok(line.clone()),
            other => Err(ClientError::Shape(format!(
                "a {:?} in log",
                other.element_type()
            ))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((as_i64(reply.get("totalLinesWritten")), lines))
}

/// The profiler's settings, as `profile: -1` reports them.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileState {
    /// 0 (off), 1 (slow operations) or 2 (every operation): of the
    /// database asked.
    pub level: i64,
    /// The threshold of a slow operation, in milliseconds: the server's,
    /// not the database's.
    pub slowms: i64,
    /// The share of slow operations that is recorded: the server's too.
    pub sample_rate: f64,
}

fn profile_state_of(reply: &Document) -> ProfileState {
    ProfileState {
        level: as_i64(reply.get("was")),
        slowms: as_i64(reply.get("slowms")),
        sample_rate: match reply.get("sampleRate") {
            Some(Bson::Double(rate)) => *rate,
            other => as_i64(other) as f64,
        },
    }
}

pub fn profile_state(backend: &dyn Connection, db: &str) -> Result<ProfileState, ClientError> {
    run(backend, db, doc! {"profile": -1}).map(|reply| profile_state_of(&reply))
}

/// Set `db`'s profiling level, and the server's threshold and sample rate
/// when given. The settings before the change, which is what the command
/// answers.
pub fn set_profile(
    backend: &dyn Connection,
    db: &str,
    level: i32,
    slowms: Option<i64>,
    sample_rate: Option<f64>,
) -> Result<ProfileState, ClientError> {
    let mut command = doc! {"profile": level};
    if let Some(slowms) = slowms {
        command.insert("slowms", slowms);
    }
    if let Some(rate) = sample_rate {
        command.insert("sampleRate", rate);
    }
    run(backend, db, command).map(|reply| profile_state_of(&reply))
}

/// The newest `limit` entries of `db.system.profile`, newest first. None
/// when the database was never profiled: the collection is not there.
pub fn profile_entries(
    backend: &dyn Connection,
    db: &str,
    limit: i64,
) -> Result<Vec<Document>, ClientError> {
    cursor_all(
        backend,
        db,
        doc! {"find": "system.profile", "filter": {}, "sort": {"$natural": -1}, "limit": limit},
    )
}

/// The newest `limit` entries of the oplog that match `filter`, newest
/// first. A `find` with a limit: the server closes its cursor when the
/// last entry is read, and nothing tails.
pub fn oplog_entries(
    backend: &dyn Connection,
    filter: &Document,
    limit: i64,
) -> Result<Vec<Document>, ClientError> {
    cursor_all(
        backend,
        "local",
        doc! {"find": "oplog.rs", "filter": filter.clone(), "sort": {"$natural": -1},
        "limit": limit},
    )
}

// ---- users and roles ------------------------------------------------------

/// Run `command`, which carries a password under `pwd`, and blank this
/// copy of the password whatever the server answers.
fn run_with_password(
    backend: &dyn Connection,
    db: &str,
    mut command: Document,
) -> Result<Document, ClientError> {
    use zeroize::Zeroize as _;
    let reply = run_borrowed(backend, db, &command);
    // The one copy this console made. (The server makes its own as it
    // runs the command: those are the server's to look after.)
    if let Some(Bson::String(password)) = command.get_mut("pwd") {
        password.zeroize();
    }
    reply
}

/// The users of `db`, as `usersInfo` lists them.
pub fn list_users(backend: &dyn Connection, db: &str) -> Result<Vec<Document>, ClientError> {
    documents(&run(backend, db, doc! {"usersInfo": 1})?, "users")
}

/// The user `name` of `db`, if there is one.
pub fn get_user(
    backend: &dyn Connection,
    db: &str,
    name: &str,
) -> Result<Option<Document>, ClientError> {
    let reply = run(backend, db, doc! {"usersInfo": {"user": name, "db": db}})?;
    Ok(documents(&reply, "users")?.into_iter().next())
}

pub fn create_user(
    backend: &dyn Connection,
    db: &str,
    name: &str,
    password: &str,
    roles: Vec<Bson>,
) -> Result<(), ClientError> {
    run_with_password(
        backend,
        db,
        doc! {"createUser": name, "pwd": password, "roles": roles},
    )
    .map(|_| ())
}

pub fn set_user_password(
    backend: &dyn Connection,
    db: &str,
    name: &str,
    password: &str,
) -> Result<(), ClientError> {
    run_with_password(backend, db, doc! {"updateUser": name, "pwd": password}).map(|_| ())
}

/// Make `roles` the user's roles: one `updateUser`, so the change is whole
/// or not made.
pub fn set_user_roles(
    backend: &dyn Connection,
    db: &str,
    name: &str,
    roles: Vec<Bson>,
) -> Result<(), ClientError> {
    run(backend, db, doc! {"updateUser": name, "roles": roles}).map(|_| ())
}

pub fn drop_user(backend: &dyn Connection, db: &str, name: &str) -> Result<(), ClientError> {
    run(backend, db, doc! {"dropUser": name}).map(|_| ())
}

/// The roles of `db` as `rolesInfo` lists them: the built-in ones too, and
/// each with its privileges when `privileges` is set.
pub fn list_roles(
    backend: &dyn Connection,
    db: &str,
    privileges: bool,
) -> Result<Vec<Document>, ClientError> {
    let mut command = doc! {"rolesInfo": 1, "showBuiltinRoles": true};
    if privileges {
        command.insert("showPrivileges", true);
    }
    documents(&run(backend, db, command)?, "roles")
}

/// The role `name` of `db` with its privileges, if there is one.
pub fn get_role(
    backend: &dyn Connection,
    db: &str,
    name: &str,
) -> Result<Option<Document>, ClientError> {
    let reply = run(
        backend,
        db,
        doc! {"rolesInfo": {"role": name, "db": db}, "showPrivileges": true},
    )?;
    Ok(documents(&reply, "roles")?.into_iter().next())
}

pub fn create_role(
    backend: &dyn Connection,
    db: &str,
    name: &str,
    privileges: Vec<Bson>,
    roles: Vec<Bson>,
) -> Result<(), ClientError> {
    run(
        backend,
        db,
        doc! {"createRole": name, "privileges": privileges, "roles": roles},
    )
    .map(|_| ())
}

/// Replace the role's privileges and the roles it inherits.
pub fn update_role(
    backend: &dyn Connection,
    db: &str,
    name: &str,
    privileges: Vec<Bson>,
    roles: Vec<Bson>,
) -> Result<(), ClientError> {
    run(
        backend,
        db,
        doc! {"updateRole": name, "privileges": privileges, "roles": roles},
    )
    .map(|_| ())
}

pub fn drop_role(backend: &dyn Connection, db: &str, name: &str) -> Result<(), ClientError> {
    run(backend, db, doc! {"dropRole": name}).map(|_| ())
}

// ---- maintenance and backup ------------------------------------------------

/// `fsync`: a checkpoint. What the server says it flushed (`numFiles`).
pub fn fsync(backend: &dyn Connection) -> Result<i64, ClientError> {
    run(backend, "admin", doc! {"fsync": 1}).map(|reply| as_i64(reply.get("numFiles")))
}

/// One of this server's two pruning commands (`secantusAdmin.pruneOplog`,
/// `secantusAdmin.pruneTtl`): how many it says it pruned.
pub fn prune(backend: &dyn Connection, command: &str) -> Result<i64, ClientError> {
    let mut doc = Document::new();
    doc.insert(command, 1);
    run(backend, "admin", doc).map(|reply| as_i64(reply.get("pruned")))
}

/// `validate` or `compact` of one collection: the server's reply, whole.
/// `force` is `compact`'s: a replica-set primary, which this server always
/// is, refuses to compact without it.
pub fn collection_tool(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    command: &str,
    force: bool,
) -> Result<Document, ClientError> {
    let mut doc = Document::new();
    doc.insert(command, coll);
    if force {
        doc.insert("force", true);
    }
    run(backend, db, doc)
}

/// `dropDatabase`. The server's reply is `ok` and nothing else, whether
/// there was such a database or not (as mongod 8.2's is).
pub fn drop_database(backend: &dyn Connection, db: &str) -> Result<(), ClientError> {
    run(backend, db, doc! {"dropDatabase": 1}).map(|_| ())
}

/// `drop`. Whether the server dropped a collection: it answers `ok` for one
/// that is not there, and names the one it dropped (`ns`).
pub fn drop_collection(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
) -> Result<bool, ClientError> {
    run(backend, db, doc! {"drop": coll}).map(|reply| reply.contains_key("ns"))
}

/// A path of a reply, and the size beside it.
fn written(reply: &Document) -> Result<(String, i64), ClientError> {
    let path = reply
        .get_str("path")
        .map_err(|_| ClientError::Shape("no path".to_string()))?;
    Ok((path.to_string(), as_i64(reply.get("sizeBytes"))))
}

/// `secantusAdmin.backupArchive`: the store as one archive at
/// `output_path`, a path on the server's machine that the server writes.
/// Where the server says it wrote it, and how many bytes.
pub fn backup_archive(
    backend: &dyn Connection,
    output_path: &str,
) -> Result<(String, i64), ClientError> {
    let reply = run(
        backend,
        "admin",
        doc! {"secantusAdmin.backupArchive": 1, "outputPath": output_path},
    )?;
    written(&reply)
}

/// What `secantusAdmin.restoreArchive` says it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub target_dir: String,
    pub archive: String,
    pub files: i64,
}

/// `secantusAdmin.restoreArchive`: the server extracts the archive at
/// `archive_path` into `target_dir`, both paths on its own machine.
pub fn restore_archive(
    backend: &dyn Connection,
    archive_path: &str,
    target_dir: &str,
    allow_existing: bool,
) -> Result<Extracted, ClientError> {
    let reply = run(
        backend,
        "admin",
        doc! {
            "secantusAdmin.restoreArchive": 1,
            "archivePath": archive_path,
            "targetDir": target_dir,
            "allowExisting": allow_existing,
        },
    )?;
    let text = |field: &str| {
        reply
            .get_str(field)
            .map(str::to_string)
            .map_err(|_| ClientError::Shape(format!("no {field}")))
    };
    Ok(Extracted {
        target_dir: text("targetDir")?,
        archive: text("archive")?,
        files: as_i64(reply.get("fileCount")),
    })
}

/// `secantusAdmin.archiveBaseSnapshot`: a base snapshot for point-in-time
/// recovery, written by the server into `archive_dir` on its own machine.
pub fn archive_base_snapshot(
    backend: &dyn Connection,
    archive_dir: &str,
) -> Result<(String, i64), ClientError> {
    let reply = run(
        backend,
        "admin",
        doc! {"secantusAdmin.archiveBaseSnapshot": 1, "archiveDir": archive_dir},
    )?;
    written(&reply)
}

// ---- sampling: the schema and geo pages ------------------------------------

/// How long the server may work on one sample (`maxTimeMS`), in
/// milliseconds: past it the server ends the command itself, with
/// `MaxTimeMSExpired`, as it would for a driver that asked the same.
pub const SAMPLE_MAX_TIME_MS: i64 = 30_000;

/// How many documents a sample is fetched at a time. Small, so that what
/// the console holds at once is a batch and never the whole sample.
const SAMPLE_BATCH: i32 = 50;

/// A random sample of at most `size` documents of a collection (`$sample`,
/// what the Python console ran), each handed to `each` as it arrives;
/// `projection`, when there is one, is a `$project` after it. `each`
/// answers whether it wants more: when it does not, the cursor is killed
/// and the rest is never fetched. Whether the sample was read to its end.
///
/// A collection that is not there has no documents: the server answers an
/// empty batch, as mongod does.
pub fn sample_each(
    backend: &dyn Connection,
    db: &str,
    coll: &str,
    size: i64,
    projection: Option<&Document>,
    each: &mut dyn FnMut(&Document) -> bool,
) -> Result<bool, ClientError> {
    let mut pipeline = vec![doc! {"$sample": {"size": size}}];
    if let Some(projection) = projection {
        pipeline.push(doc! {"$project": projection.clone()});
    }
    let first = run(
        backend,
        db,
        doc! {
            "aggregate": coll,
            "pipeline": pipeline,
            "cursor": {"batchSize": SAMPLE_BATCH},
            "maxTimeMS": SAMPLE_MAX_TIME_MS,
        },
    )?;
    let (mut id, collection, mut docs) = cursor_batch(&first, "firstBatch")?;
    let mut wanted = true;
    let mut failed = None;
    loop {
        for doc in &docs {
            if !each(doc) {
                wanted = false;
                break;
            }
        }
        if id == 0 || !wanted {
            break;
        }
        let more = run(
            backend,
            db,
            doc! {"getMore": id, "collection": collection.as_str(), "batchSize": SAMPLE_BATCH},
        )
        .and_then(|more| cursor_batch(&more, "nextBatch"));
        match more {
            Ok((next, _, batch)) => {
                docs = batch;
                id = next;
            }
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    if id != 0 {
        // Not read to its end: not left open. (After a failed `getMore`
        // the server has usually closed it already, and says so.)
        let killed = run(
            backend,
            db,
            doc! {"killCursors": collection.as_str(), "cursors": [id]},
        );
        match (&failed, killed) {
            (None, Err(e)) => return Err(e),
            (None, Ok(reply)) => {
                let gone = |field: &str| {
                    reply
                        .get_array(field)
                        .is_ok_and(|ids| ids.iter().any(|c| as_i64(Some(c)) == id))
                };
                if !gone("cursorsKilled") && !gone("cursorsNotFound") {
                    return Err(ClientError::Shape(format!(
                        "the cursor the sample opened was not closed: {reply}"
                    )));
                }
            }
            (Some(_), _) => {}
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(wanted),
    }
}
