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
