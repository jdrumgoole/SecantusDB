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
    let reply = backend
        .run_command(db, &command)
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
