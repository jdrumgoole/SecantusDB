//! The console over a fake [`Backend`]: the gate, the routes, what a hostile
//! name looks like on a page, and what a failure looks like.
//!
//! The fake answers the handful of commands the pages run from documents it
//! holds in memory. It is a test double of the `Backend` seam only: the
//! pages over a real server are `tests/test_rust_admin_console.py`, which
//! starts `secantusd-mdb --admin-port 0`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, Weak};

use bson::{doc, Bson, Document};
use secantus_admin::{
    AdminOptions, AdminServer, App, Backend, BackendError, Connection, Request, Response,
    ServerInfo,
};
use secantus_auth::{ScramState, StoredCredentials};

const TOKEN: &str = "test-token";

/// What the fake does instead of answering a command.
#[derive(Clone)]
enum Fault {
    /// Answer `ok: 0` with this message.
    Refuse(&'static str),
    /// Have no reply at all.
    Unreachable(&'static str),
    Panic,
}

#[derive(Default)]
struct Fake {
    /// `(db, collection)` to its documents.
    data: Mutex<BTreeMap<(String, String), Vec<Document>>>,
    /// Command name to what goes wrong when it is run.
    faults: Mutex<BTreeMap<String, Fault>>,
    /// Open cursors: id to the documents not yet returned.
    cursors: Mutex<BTreeMap<i64, Vec<Document>>>,
    /// Every command run, in order.
    seen: Mutex<Vec<(String, Document)>>,
    /// Whether the fake has access control, as a server started with
    /// `--auth` has: then it has `users`, checks a login with the real
    /// SCRAM server side (`secantus_auth`), and refuses a command its
    /// connection's user may not run.
    auth: bool,
    /// `(authentication database, user)` to the user.
    users: Mutex<BTreeMap<(String, String), User>>,
    /// How many connections were opened.
    connections: Mutex<usize>,
    /// This fake, for the connections it opens.
    me: Weak<Fake>,
}

struct User {
    credentials: StoredCredentials,
    /// The databases the user may read; `None` is all of them, and the
    /// server's status besides (`root`).
    reads: Option<Vec<String>>,
}

/// One connection to the fake: who logged in on it, and the SCRAM
/// conversation in progress.
struct FakeConnection {
    fake: Arc<Fake>,
    scram: Mutex<Option<ScramState>>,
    user: Mutex<Option<(String, String)>>,
}

fn unauthorized(message: String) -> Document {
    doc! {"ok": 0.0, "errmsg": message, "code": 13, "codeName": "Unauthorized"}
}

fn payload(command: &Document) -> Vec<u8> {
    match command.get("payload") {
        Some(Bson::Binary(payload)) => payload.bytes.clone(),
        other => panic!("a SASL payload is binary: {other:?}"),
    }
}

fn sasl_reply(payload: Vec<u8>, done: bool) -> Document {
    doc! {
        "conversationId": 1,
        "done": done,
        "payload": Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: payload,
        }),
        "ok": 1.0,
    }
}

impl Connection for FakeConnection {
    fn run_command(&self, db: &str, command: &Document) -> Result<Document, BackendError> {
        let name = command
            .keys()
            .next()
            .expect("a command has a name")
            .as_str();
        let failed = || {
            doc! {"ok": 0.0, "errmsg": "Authentication failed.", "code": 18,
            "codeName": "AuthenticationFailed"}
        };
        if name.starts_with("sasl") {
            self.fake.saw(command);
        }
        match name {
            "saslStart" => {
                assert_eq!(command.get_str("mechanism"), Ok("SCRAM-SHA-256"));
                let payload = payload(command);
                let user = secantus_auth::peek_username(&payload).unwrap_or_default();
                let users = self.fake.users.lock().unwrap();
                // As mongod: no such user fails at the first step.
                let Some(known) = users.get(&(db.to_string(), user)) else {
                    return Ok(failed());
                };
                let (server_first, state) =
                    secantus_auth::begin_scram(1, db, &payload, Some(known.credentials.clone()))
                        .expect("a well-formed client-first message");
                *self.scram.lock().unwrap() = Some(state);
                return Ok(sasl_reply(server_first, false));
            }
            "saslContinue" => {
                let mut state = self
                    .scram
                    .lock()
                    .unwrap()
                    .take()
                    .expect("a saslStart first");
                return Ok(
                    match secantus_auth::continue_scram(&mut state, &payload(command)) {
                        Ok(server_final) => {
                            *self.user.lock().unwrap() = Some((state.db_name, state.username));
                            sasl_reply(server_final, true)
                        }
                        Err(_) => failed(),
                    },
                );
            }
            _ => {}
        }
        if !self.fake.auth || name == "ping" || name == "buildInfo" {
            return self.fake.answer(db, command, None);
        }
        let Some(who) = self.user.lock().unwrap().clone() else {
            self.fake.saw(command);
            return Ok(unauthorized(format!(
                "Command {name} requires authentication"
            )));
        };
        let reads = {
            let users = self.fake.users.lock().unwrap();
            users[&who].reads.clone()
        };
        let allowed = match (&reads, name) {
            (None, _) => true,
            // Anyone may ask; the answer is what they may see.
            (Some(_), "listDatabases") => true,
            (Some(_), "serverStatus") => false,
            (Some(dbs), _) => dbs.iter().any(|d| d == db),
        };
        if !allowed {
            self.fake.saw(command);
            return Ok(unauthorized(format!(
                "not authorized on {db} to execute command {{ {name}: 1 }}"
            )));
        }
        self.fake.answer(db, command, reads.as_deref())
    }
}

/// How many documents the fake returns per batch: small, so a page of any
/// size is assembled from `getMore`s as well as a first batch.
const BATCH: usize = 3;

fn order(a: &Bson, b: &Bson) -> std::cmp::Ordering {
    match (a, b) {
        (Bson::Int32(x), Bson::Int32(y)) => x.cmp(y),
        (Bson::String(x), Bson::String(y)) => x.cmp(y),
        _ => panic!("the fake orders int32 and string ids only: {a:?} / {b:?}"),
    }
}

fn matches(doc: &Document, filter: &Document) -> bool {
    filter.iter().all(|(key, want)| match (doc.get(key), want) {
        (Some(have), Bson::Document(ops)) if ops.keys().all(|k| k.starts_with('$')) => {
            ops.iter().all(|(op, bound)| match op.as_str() {
                "$gt" => order(have, bound).is_gt(),
                "$lt" => order(have, bound).is_lt(),
                other => panic!("the fake has no {other}"),
            })
        }
        (Some(have), want) => have == want,
        (None, _) => false,
    })
}

impl Fake {
    fn with(collections: &[(&str, &str, Vec<Document>)]) -> Arc<Fake> {
        Fake::build(collections, false)
    }

    /// A fake with access control, and two users of `admin`: `root`
    /// (password `root-pw`), who may do anything, and `reader` (password
    /// `reader-pw`), who may read the database `shop`.
    fn with_auth(collections: &[(&str, &str, Vec<Document>)]) -> Arc<Fake> {
        let fake = Fake::build(collections, true);
        // Few iterations: these are tests of the conversation, not of PBKDF2.
        let credentials =
            |password: &str| secantus_auth::derive_credentials(password, Some(64), None).unwrap();
        let mut users = fake.users.lock().unwrap();
        users.insert(
            ("admin".to_string(), "root".to_string()),
            User {
                credentials: credentials("root-pw"),
                reads: None,
            },
        );
        users.insert(
            ("admin".to_string(), "reader".to_string()),
            User {
                credentials: credentials("reader-pw"),
                reads: Some(vec!["shop".to_string()]),
            },
        );
        drop(users);
        fake
    }

    fn build(collections: &[(&str, &str, Vec<Document>)], auth: bool) -> Arc<Fake> {
        let fake = Arc::new_cyclic(|me| Fake {
            auth,
            me: me.clone(),
            ..Fake::default()
        });
        for (db, coll, docs) in collections {
            fake.data
                .lock()
                .unwrap()
                .insert((db.to_string(), coll.to_string()), docs.clone());
        }
        fake
    }

    fn saw(&self, command: &Document) {
        let name = command.keys().next().expect("a command has a name");
        self.seen
            .lock()
            .unwrap()
            .push((name.clone(), command.clone()));
    }

    fn fault(&self, command: &str, fault: Fault) {
        self.faults
            .lock()
            .unwrap()
            .insert(command.to_string(), fault);
    }

    fn ran(&self, name: &str) -> Vec<Document> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, d)| d.clone())
            .collect()
    }

    fn batch(&self, mut rest: Vec<Document>, field: &str, ns: &str) -> Document {
        let tail = rest.split_off(rest.len().min(BATCH));
        let id = if tail.is_empty() {
            0
        } else {
            let mut cursors = self.cursors.lock().unwrap();
            let id = 1000 + cursors.len() as i64;
            cursors.insert(id, tail);
            id
        };
        let mut cursor = doc! {"id": id, "ns": ns};
        cursor.insert(field, rest);
        doc! {"cursor": cursor, "ok": 1.0}
    }
}

impl Fake {
    /// The reply to `command`. `reads`: the databases its user may see,
    /// when not all of them.
    fn answer(
        &self,
        db: &str,
        command: &Document,
        reads: Option<&[String]>,
    ) -> Result<Document, BackendError> {
        let (name, target) = command.iter().next().expect("a command has a name");
        self.saw(command);
        // Looked up and let go: a fault that panics must not poison the lock.
        let fault = self.faults.lock().unwrap().get(name).cloned();
        match fault {
            Some(Fault::Refuse(message)) => {
                return Ok(doc! {"ok": 0.0, "errmsg": message, "code": 8000, "codeName": "Refused"})
            }
            Some(Fault::Unreachable(message)) => return Err(BackendError(message.to_string())),
            Some(Fault::Panic) => panic!("the fake backend was told to panic"),
            None => {}
        }
        let data = self.data.lock().unwrap();
        Ok(match name.as_str() {
            "ping" => doc! {"ok": 1.0},
            "buildInfo" => doc! {"version": "8.2.11", "ok": 1.0},
            "serverStatus" => doc! {
                "host": "fakehost",
                "pid": 4242_i64,
                "uptime": 185.0,
                "connections": {"current": 3, "totalCreated": 17},
                "opcounters": {"insert": 5, "query": 6, "update": 7, "delete": 8,
                               "getmore": 9, "command": 10},
                "network": {"numRequests": 1234_i64},
                "storageEngine": {"name": "wiredTiger"},
                "ok": 1.0,
            },
            "listDatabases" => {
                let mut names: Vec<&String> = data
                    .keys()
                    .map(|(db, _)| db)
                    .filter(|db| reads.is_none_or(|may| may.contains(db)))
                    .collect();
                names.dedup();
                let databases: Vec<Document> = names
                    .into_iter()
                    .map(|n| doc! {"name": n, "sizeOnDisk": 4096_i64, "empty": false})
                    .collect();
                doc! {"databases": databases, "ok": 1.0}
            }
            "listCollections" => {
                let entries: Vec<Document> = data
                    .keys()
                    .filter(|(d, _)| d == db)
                    .map(|(_, c)| {
                        let (kind, options) = match c.as_str() {
                            "a_view" => ("view", doc! {"viewOn": "x", "pipeline": []}),
                            "capped" => ("collection", doc! {"capped": true, "size": 4096}),
                            _ => ("collection", doc! {}),
                        };
                        doc! {"name": c, "type": kind, "options": options}
                    })
                    .collect();
                drop(data);
                self.batch(entries, "firstBatch", &format!("{db}.$cmd.listCollections"))
            }
            "collStats" => {
                let coll = target.as_str().unwrap();
                if coll == "a_view" {
                    return Ok(doc! {
                        "ok": 0.0,
                        "errmsg": "Namespace is a view, not a collection",
                        "code": 166,
                        "codeName": "CommandNotSupportedOnView",
                    });
                }
                let docs = &data[&(db.to_string(), coll.to_string())];
                doc! {"count": docs.len() as i32, "size": 2048, "totalIndexSize": 1536, "ok": 1.0}
            }
            "find" => {
                let coll = target.as_str().unwrap();
                let filter = command.get_document("filter").cloned().unwrap_or_default();
                let mut found: Vec<Document> = data
                    .get(&(db.to_string(), coll.to_string()))
                    .map(|docs| {
                        docs.iter()
                            .filter(|d| matches(d, &filter))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if let Ok(sort) = command.get_document("sort") {
                    let descending = sort.get_i32("_id").unwrap() < 0;
                    found.sort_by(|a, b| {
                        let o = order(a.get("_id").unwrap(), b.get("_id").unwrap());
                        if descending {
                            o.reverse()
                        } else {
                            o
                        }
                    });
                }
                if let Some(limit) = command.get("limit") {
                    found.truncate(
                        limit.as_i64().or(limit.as_i32().map(i64::from)).unwrap() as usize
                    );
                }
                drop(data);
                self.batch(found, "firstBatch", &format!("{db}.{coll}"))
            }
            "getMore" => {
                let id = target.as_i64().expect("getMore takes a 64-bit cursor id");
                let rest = self
                    .cursors
                    .lock()
                    .unwrap()
                    .remove(&id)
                    .expect("a cursor the fake opened");
                let coll = command.get_str("collection").unwrap();
                drop(data);
                self.batch(rest, "nextBatch", &format!("{db}.{coll}"))
            }
            other => doc! {
                "ok": 0.0,
                "errmsg": format!("no such command: '{other}'"),
                "code": 59,
                "codeName": "CommandNotFound",
            },
        })
    }
}

impl Backend for Fake {
    fn connect(&self) -> Arc<dyn Connection> {
        *self.connections.lock().unwrap() += 1;
        Arc::new(FakeConnection {
            fake: self.me.upgrade().expect("the fake is alive"),
            scram: Mutex::new(None),
            user: Mutex::new(None),
        })
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            version: "9.9.9-test".to_string(),
            address: "127.0.0.1:27018".to_string(),
            storage_path: Some("/data/<store>".to_string()),
            replica_set: Some("secantus".to_string()),
            auth_enabled: self.auth,
            tls_enabled: false,
        }
    }
}

fn numbered(n: i32) -> Vec<Document> {
    (1..=n)
        .map(|i| doc! {"_id": i, "label": format!("row-{i}")})
        .collect()
}

fn app(fake: &Arc<Fake>) -> App {
    App::new(TOKEN.to_string(), fake.clone()).unwrap()
}

/// A `GET` that carries the token as its header.
fn authed(url: &str) -> Request {
    Request::get(url).with_header("X-Admin-Token", TOKEN)
}

/// The chrome every full page has.
fn assert_chrome(html: &str) {
    assert!(html.contains("<aside class=\"sidebar\">"), "no sidebar");
    // The templates' escaping writes `/` in a value as `&#x2f;`.
    assert!(
        html.contains("<code>mongodb:&#x2f;&#x2f;127.0.0.1:27018</code>"),
        "no server badge"
    );
    assert!(html.contains("SecantusDB 9.9.9-test"), "no version label");
}

// ------------------------------------------------------------------ gate --

#[test]
fn each_token_carrier_opens_the_console_and_the_first_sets_the_cookie() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let cookie = "secantus-admin-token=test-token; HttpOnly; Path=/; SameSite=Strict";

    let by_query = app.handle(&Request::get("/?t=test-token"));
    assert_eq!(by_query.status, 200);
    assert_eq!(by_query.header("Set-Cookie"), Some(cookie));

    let by_header = app.handle(&Request::get("/db").with_header("X-Admin-Token", TOKEN));
    assert_eq!(by_header.status, 200);
    assert_eq!(by_header.header("Set-Cookie"), Some(cookie));

    let by_cookie =
        app.handle(&Request::get("/db").with_header("Cookie", "secantus-admin-token=test-token"));
    assert_eq!(by_cookie.status, 200);
    assert_eq!(by_cookie.header("Set-Cookie"), None, "it already has it");
}

#[test]
fn without_the_token_every_page_is_401_and_nothing_is_asked_of_the_server() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    for request in [
        Request::get("/"),
        Request::get("/db"),
        Request::get("/db/shop"),
        Request::get("/db/shop/orders"),
        Request::get("/server"),
        Request::get("/no-such-page"),
        Request::get("/?t=wrong"),
        Request::get("/db").with_header("X-Admin-Token", "wrong"),
        Request::get("/db").with_header("Cookie", "secantus-admin-token=wrong"),
        Request::new("POST", "/db"),
        // Spellings of the open paths that are not the open paths.
        Request::get("/healthz/"),
        Request::get("/healthz/../db"),
        Request::get("/static"),
        Request::get("/%73tatic/css/admin.css"),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.status, 401, "{} {}", request.method, request.path);
        assert_eq!(response.content_type, "application/json");
        assert_eq!(
            response.body_text(),
            r#"{"error":"missing or invalid admin token"}"#
        );
        assert_eq!(response.header("Set-Cookie"), None);
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a denied request ran a command"
    );
}

#[test]
fn healthz_and_static_files_are_open() {
    let fake = Fake::with(&[]);
    let app = app(&fake);

    let health = app.handle(&Request::get("/healthz"));
    assert_eq!(health.status, 200);
    assert_eq!(health.content_type, "application/json");
    let body: serde_json::Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "ok": true, "version": "9.9.9-test", "mongo_ok": true, "mongo_detail": "ok"
        })
    );
    assert_eq!(health.header("Set-Cookie"), None);

    for (path, content_type) in [
        ("/static/css/admin.css", "text/css; charset=utf-8"),
        ("/static/js/htmx.min.js", "text/javascript; charset=utf-8"),
        (
            "/static/js/chart.umd.min.js",
            "text/javascript; charset=utf-8",
        ),
        (
            "/static/js/json-pretty.js",
            "text/javascript; charset=utf-8",
        ),
        (
            "/static/js/modal-shell.js",
            "text/javascript; charset=utf-8",
        ),
        ("/static/js/alpine.min.js", "text/javascript; charset=utf-8"),
    ] {
        let file = app.handle(&Request::get(path));
        assert_eq!(file.status, 200, "{path}");
        assert_eq!(file.content_type, content_type, "{path}");
        assert!(!file.body.is_empty(), "{path}");
        // Asked again with its validator, it is not sent again.
        let etag = file.header("ETag").expect("a validator").to_string();
        let again = app.handle(&Request::get(path).with_header("If-None-Match", &etag));
        assert_eq!(again.status, 304, "{path}");
        assert!(again.body.is_empty());
    }
}

#[test]
fn static_serves_only_its_own_files() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for path in [
        "/static/",
        "/static/css/",
        "/static/nope.js",
        "/static/../healthz",
        "/static/css/../../db",
        "/static/css/%2e%2e/%2e%2e/db",
        "/static/js/leaflet.min.js",
    ] {
        let response = app.handle(&Request::get(path));
        assert_eq!(response.status, 404, "{path}");
        assert_eq!(response.body_text(), "not found", "{path}");
    }
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[test]
fn healthz_reports_a_server_that_does_not_answer() {
    let fake = Fake::with(&[]);
    fake.fault("ping", Fault::Unreachable("the store is closed"));
    let health = app(&fake).handle(&Request::get("/healthz"));
    assert_eq!(health.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["mongo_ok"], false);
    assert!(body["mongo_detail"]
        .as_str()
        .unwrap()
        .contains("the store is closed"));
}

#[test]
fn every_reply_carries_the_hardening_headers() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for request in [
        Request::get("/"),
        authed("/"),
        Request::get("/healthz"),
        authed("/nope"),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(response.header("X-Frame-Options"), Some("DENY"));
        assert_eq!(response.header("Referrer-Policy"), Some("no-referrer"));
        assert_eq!(response.header("Cache-Control"), Some("no-store"));
    }
}

// ----------------------------------------------------------------- pages --

#[test]
fn the_dashboard_shows_a_snapshot_and_opens_no_feed() {
    let fake = Fake::with(&[]);
    let response = app(&fake).handle(&authed("/"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Dashboard</h1>"));
    assert!(html.contains("class=\"nav-current\">Dashboard</a>"));
    // The figures of the one serverStatus, where the component reads them.
    for figure in [
        "\"uptime\":185",
        "\"current\":3",
        "\"totalCreated\":17",
        "\"command\":10",
        "\"requests\":1234",
    ] {
        assert!(html.contains(figure), "{figure} is not in the snapshot");
    }
    // No socket is opened to a feed that does not exist yet, and the page
    // says the figures do not move.
    assert!(!html.contains("WebSocket"));
    assert!(!html.contains("/ws/metrics"));
    assert!(html.contains("Live feed not in this build yet"));
}

#[test]
fn the_chrome_loads_alpine_last() {
    // Alpine starts as its script runs, so every global a component reaches
    // for (Chart, setupModal) must be defined by a script before it.
    let fake = Fake::with(&[]);
    let html = app(&fake).handle(&authed("/")).body_text();
    let scripts: Vec<&str> = html
        .split("<script src=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert_eq!(
        scripts,
        [
            "/static/js/htmx.min.js",
            "/static/js/chart.umd.min.js",
            "/static/js/json-pretty.js",
            "/static/js/modal-shell.js",
            "/static/js/alpine.min.js",
        ]
    );
}

#[test]
fn pages_of_later_slices_are_listed_but_not_linked_and_nothing_writes() {
    let fake = Fake::with(&[("shop", "orders", numbered(2)), ("shop", "capped", vec![])]);
    let app = app(&fake);
    for url in ["/", "/db", "/db/shop", "/db/shop/orders", "/server"] {
        let html = app.handle(&authed(url)).body_text();
        // The only links in the sidebar are the pages that exist.
        for later in [
            "/query",
            "/insert",
            "/users",
            "/roles",
            "/changestream",
            "/connections",
            "/cursors",
            "/profiler",
            "/oplog",
            "/maintenance",
            "/logs",
            "/backup",
        ] {
            assert!(
                !html.contains(&format!("href=\"{later}\"")),
                "{url} links {later}"
            );
        }
        assert_eq!(html.matches("class=\"nav-disabled\"").count(), 12, "{url}");
        for link in ["href=\"/server\"", "href=\"/\"", "href=\"/db\""] {
            assert!(html.contains(link), "{url} lacks {link}");
        }
        // No control that would write: slice 2 adds them with their routes.
        for write in [
            "method=\"post\"",
            "hx-post",
            "hx-delete",
            "hx-put",
            "hx-patch",
        ] {
            assert!(!html.contains(write), "{url} has {write}");
        }
        for later in [
            "/indexes",
            "/explain",
            "/schema",
            "/geo",
            "/edit",
            "/delete-confirm",
        ] {
            assert!(!html.contains(&format!("{later}\"")), "{url} links {later}");
        }
    }
}

#[test]
fn the_databases_page_lists_each_database_with_its_size() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(2)),
        ("zoo", "animals", numbered(1)),
    ]);
    let response = app(&fake).handle(&authed("/db"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("<a href=\"/db/shop\">shop</a>"));
    assert!(html.contains("<a href=\"/db/zoo\">zoo</a>"));
    assert_eq!(html.matches("<td class=\"num\">4.0 KB</td>").count(), 2);
    // `/db/` is the same page.
    assert_eq!(app(&fake).handle(&authed("/db/")).status, 200);
}

#[test]
fn the_databases_page_says_when_there_are_none() {
    let fake = Fake::with(&[]);
    let html = app(&fake).handle(&authed("/db")).body_text();
    assert!(html.contains("<td colspan=\"2\" class=\"empty\">No databases.</td>"));
}

#[test]
fn the_collections_page_shows_figures_and_marks_what_has_none() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(1234)),
        ("shop", "capped", vec![]),
        ("shop", "a_view", vec![]),
        ("other", "elsewhere", numbered(1)),
    ]);
    let response = app(&fake).handle(&authed("/db/shop"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Collections in shop</h1>"));
    assert!(html.contains("<a href=\"/db/shop/orders\">orders</a>"));
    assert!(!html.contains("elsewhere"), "another database's collection");
    assert!(html.contains("<td class=\"num\">1,234</td>"));
    assert!(html.contains("<td class=\"num\">2.0 KB</td>"));
    assert!(html.contains("<td class=\"num\">1.5 KB</td>"));
    assert!(html.contains("<span class=\"badge\">capped</span>"));
    assert!(html.contains("<span class=\"badge\">view</span>"));
    // collStats refuses a view: its row has no figures, and says why,
    // rather than three zeros.
    assert_eq!(
        html.matches("title=\"Namespace is a view, not a collection\">—</td>")
            .count(),
        3
    );
    // In name order.
    let at = |name: &str| html.find(&format!(">{name}</a>")).unwrap();
    assert!(at("a_view") < at("capped") && at("capped") < at("orders"));
}

#[test]
fn a_database_with_no_collections_says_so() {
    let fake = Fake::with(&[]);
    let response = app(&fake).handle(&authed("/db/empty"));
    assert_eq!(response.status, 200);
    assert!(response
        .body_text()
        .contains("<td colspan=\"5\" class=\"empty\">No collections.</td>"));
}

/// The `cursor=` value of a page's "Next page" link, if it has one.
fn next_cursor(html: &str) -> Option<String> {
    let link = html.split("&cursor=").nth(1)?;
    Some(link.split('"').next().unwrap().to_string())
}

fn ids_on(html: &str) -> Vec<i32> {
    html.split("<td class=\"doc-id\">")
        .skip(1)
        .map(|rest| rest.split('<').next().unwrap().parse().unwrap())
        .collect()
}

#[test]
fn the_collection_page_pages_to_the_end_in_id_order() {
    let fake = Fake::with(&[("shop", "orders", numbered(23))]);
    let app = app(&fake);
    let mut url = "/db/shop/orders?page_size=10".to_string();
    let mut seen: Vec<i32> = Vec::new();
    let mut pages = 0;
    loop {
        let response = app.handle(&authed(&url));
        assert_eq!(response.status, 200, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        seen.extend(ids_on(&html));
        pages += 1;
        // Every page but the first offers the way back to it.
        assert_eq!(html.contains("← First page"), pages > 1, "{url}");
        match next_cursor(&html) {
            Some(cursor) => {
                url = format!("/db/shop/orders?page_size=10&cursor={cursor}");
            }
            None => break,
        }
        assert!(pages < 10, "the pages do not end");
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, (1..=23).collect::<Vec<_>>());
    // Each page asked for one more document than it shows.
    let limits: Vec<i64> = fake
        .ran("find")
        .iter()
        .map(|f| f.get_i64("limit").unwrap())
        .collect();
    assert_eq!(limits, [11, 11, 11]);
    // And each took more than one batch from the server.
    assert!(fake.ran("getMore").len() >= 6);
}

#[test]
fn the_collection_page_sorts_descending_and_keeps_the_choice_in_its_links() {
    let fake = Fake::with(&[("shop", "orders", numbered(5))]);
    let app = app(&fake);
    let html = app
        .handle(&authed("/db/shop/orders?sort=desc&page_size=2"))
        .body_text();
    assert_eq!(ids_on(&html), [5, 4]);
    assert!(html.contains("<option value=\"desc\" selected>"));
    assert!(html.contains("?filter=&sort=desc&page_size=2&cursor="));
    let cursor = next_cursor(&html).unwrap();
    let html = app
        .handle(&authed(&format!(
            "/db/shop/orders?sort=desc&page_size=2&cursor={cursor}"
        )))
        .body_text();
    assert_eq!(ids_on(&html), [3, 2]);
}

#[test]
fn the_collection_page_applies_a_filter_and_carries_it_to_the_next_page() {
    let mut docs = numbered(6);
    for d in docs.iter_mut().take(4) {
        d.insert("kind", "a b&c");
    }
    let fake = Fake::with(&[("shop", "orders", docs)]);
    let app = app(&fake);
    let html = app
        .handle(&authed(
            "/db/shop/orders?page_size=3&filter=%7B%22kind%22%3A+%22a+b%26c%22%7D",
        ))
        .body_text();
    assert_eq!(ids_on(&html), [1, 2, 3]);
    // The filter is back in its box, escaped, and in the link, encoded.
    assert!(html.contains("{&quot;kind&quot;: &quot;a b&amp;c&quot;}</textarea>"));
    assert!(
        html.contains("?filter=%7B%22kind%22%3A%20%22a%20b%26c%22%7D&sort=asc&page_size=3&cursor=")
    );
    let cursor = next_cursor(&html).unwrap();
    let html = app
        .handle(&authed(&format!(
            "/db/shop/orders?page_size=3&filter=%7B%22kind%22%3A+%22a+b%26c%22%7D&cursor={cursor}"
        )))
        .body_text();
    assert_eq!(ids_on(&html), [4]);
}

#[test]
fn what_the_operator_typed_wrong_is_said_on_the_page() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);

    let bad_json = app.handle(&authed("/db/shop/orders?filter=%7Bnope"));
    assert_eq!(bad_json.status, 200);
    assert!(bad_json
        .body_text()
        .contains("<div class=\"error\">Filter is not valid JSON"));
    assert!(
        fake.ran("find").is_empty(),
        "a filter that does not parse ran"
    );

    let not_object = app
        .handle(&authed("/db/shop/orders?filter=%5B1%5D"))
        .body_text();
    assert!(not_object.contains("<div class=\"error\">Filter must be a JSON object.</div>"));

    let on_id = app
        .handle(&authed("/db/shop/orders?filter=%7B%22_id%22%3A1%7D"))
        .body_text();
    assert!(on_id.contains("filter must not include _id when using skip-ID pagination"));
    assert!(fake.ran("find").is_empty());

    // An edited cursor: said, and the first page shown.
    let bad_cursor = app
        .handle(&authed("/db/shop/orders?cursor=garbage"))
        .body_text();
    assert!(bad_cursor.contains("Invalid page cursor — restarting from the first page"));
    assert_eq!(ids_on(&bad_cursor), [1, 2, 3]);

    // No match is not an error.
    let none = app.handle(&authed(
        "/db/shop/orders?filter=%7B%22label%22%3A%22x%22%7D",
    ));
    assert_eq!(none.status, 200);
    assert!(none.body_text().contains("match the filter."));
    let empty = app.handle(&authed("/db/shop/nothing")).body_text();
    assert!(empty.contains("No documents in <code>shop.nothing</code>.</p>"));
}

#[test]
fn a_page_whose_next_id_no_token_can_carry_says_so_and_still_shows_its_rows() {
    // Sorted by the fake as strings; the page's last _id is a double.
    let fake = Arc::new(Fake::default());
    struct Doubles(Arc<Fake>);
    struct DoublesConnection;
    impl Connection for DoublesConnection {
        fn run_command(&self, _: &str, command: &Document) -> Result<Document, BackendError> {
            assert_eq!(command.iter().next().unwrap().0, "find");
            Ok(doc! {"cursor": {"id": 0_i64, "ns": "d.c", "firstBatch": [
            {"_id": 1.5}, {"_id": 2.5}, {"_id": 3.5}]}, "ok": 1.0})
        }
    }
    impl Backend for Doubles {
        fn connect(&self) -> Arc<dyn Connection> {
            Arc::new(DoublesConnection)
        }
        fn server_info(&self) -> ServerInfo {
            self.0.server_info()
        }
    }
    let app = App::new(TOKEN.to_string(), Arc::new(Doubles(fake))).unwrap();
    let response = app.handle(&authed("/db/d/c?page_size=2"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert!(html.contains("There are more documents, but no link to them: unsupported _id type"));
    assert_eq!(html.matches("<td class=\"doc-id\">").count(), 2);
    assert!(!html.contains("&cursor="));
    // A row whose _id has no token has no view, and no id attribute.
    assert!(!html.contains("hx-get"));
    assert!(!html.contains("id=\"row-"));
}

#[test]
fn the_document_view_is_a_modal_for_htmx_and_a_page_otherwise() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);
    let list = app.handle(&authed("/db/shop/orders")).body_text();
    // The row's View button names the document by its token.
    let link = list
        .split("hx-get=\"")
        .nth(2)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert!(link.starts_with("/db/shop/orders/docs/"), "{link}");

    let modal = app.handle(&authed(link).with_header("HX-Request", "true"));
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(
        html.trim_start()
            .starts_with("<div\n  class=\"modal-overlay\""),
        "{html}"
    );
    assert!(
        !html.contains("<aside class=\"sidebar\">"),
        "a partial has no chrome"
    );
    assert!(html.contains("_id: <code>2</code>"));
    assert!(html.contains("&quot;label&quot;: &quot;row-2&quot;"));
    assert!(!html.contains("Delete") && !html.contains("Save"));

    let page = app.handle(&authed(link));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert!(html.contains("<a href=\"/db/shop/orders\">orders</a>"));
    assert!(html.contains("&quot;label&quot;: &quot;row-2&quot;"));
}

#[test]
fn a_document_that_is_not_there_is_404() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);
    let missing = secantus_admin::pagination::encode_id(&Bson::Int32(99)).unwrap();
    for (url, says) in [
        (
            format!("/db/shop/orders/docs/{missing}"),
            "Document not found.",
        ),
        (
            "/db/shop/orders/docs/garbage".to_string(),
            "Bad document id token",
        ),
    ] {
        let response = app.handle(&authed(&url));
        assert_eq!(response.status, 404, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(says), "{url}: {html}");
    }
}

#[test]
fn the_server_page_describes_the_server_it_runs_in() {
    let fake = Fake::with(&[]);
    let response = app(&fake).handle(&authed("/server"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("class=\"nav-current\">Server</a>"));
    for (name, value) in [
        ("Address", "mongodb:&#x2f;&#x2f;127.0.0.1:27018"),
        ("SecantusDB version", "9.9.9-test"),
        ("MongoDB version it answers as", "8.2.11"),
        ("Storage path", "&#x2f;data&#x2f;&lt;store&gt;"),
        ("Storage engine", "wiredTiger"),
        ("Replica set", "secantus"),
        ("Access control", "off"),
        ("TLS", "off"),
        ("Host", "fakehost"),
        ("Process id", "4242"),
        ("Uptime", "3m 5s"),
    ] {
        let row = format!("<td>{name}</td>\n        <td><code>{value}</code></td>");
        assert!(html.contains(&row), "no row {name} = {value}");
    }
    // Nothing of the Python console's target switching.
    for gone in [
        "/server/switch",
        "/embedded/start",
        "Recently used",
        "<form",
    ] {
        assert!(!html.contains(gone), "{gone}");
    }
}

// -------------------------------------------------------------- escaping --

const HOSTILE_DB: &str = "<script>alert('db')</script>";
const HOSTILE_COLL: &str = "a\"b<img src=x onerror=alert(1)>/c?d#e&f";

fn assert_no_markup_from_names(html: &str) {
    for raw in ["<script>alert(", "<img src=x", "onerror=alert(1)>", "a\"b"] {
        assert!(!html.contains(raw), "{raw:?} reached the page unescaped");
    }
}

#[test]
fn a_hostile_database_or_collection_name_is_escaped_everywhere_it_appears() {
    let hostile_doc = doc! {
        "_id": "</pre><script>alert('id')</script>",
        "note": "</pre></script><script>alert('doc')</script>",
    };
    let fake = Fake::with(&[(HOSTILE_DB, HOSTILE_COLL, vec![hostile_doc])]);
    let app = app(&fake);
    let db = "%3Cscript%3Ealert%28%27db%27%29%3C%2Fscript%3E";
    let coll = "a%22b%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E%2Fc%3Fd%23e%26f";

    // The list of databases: escaped as text, encoded as a link.
    let html = app.handle(&authed("/db")).body_text();
    assert_no_markup_from_names(&html);
    assert!(
        html.contains(&format!(
            "<a href=\"/db/{db}\">&lt;script&gt;alert(&#x27;db&#x27;)&lt;&#x2f;script&gt;</a>"
        )),
        "{html}"
    );

    // The database's page, reached by that link.
    let response = app.handle(&authed(&format!("/db/{db}")));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_no_markup_from_names(&html);
    assert!(
        html.contains(&format!("<a href=\"/db/{db}/{coll}\">")),
        "{html}"
    );
    // The link's one segment is the whole name, its slash included.
    assert_eq!(
        fake.ran("collStats")[0].get_str("collStats").unwrap(),
        HOSTILE_COLL
    );

    // The collection's page, reached by that link: title, breadcrumb, form
    // action, the row, its document and its View address.
    let response = app.handle(&authed(&format!("/db/{db}/{coll}")));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_no_markup_from_names(&html);
    assert!(!html.contains("<script>alert('id')"));
    assert!(!html.contains("<script>alert('doc')"));
    assert!(!html.contains("</pre><script>"));
    assert!(html.contains(&format!("action=\"/db/{db}/{coll}\"")));
    assert_eq!(fake.ran("find")[0].get_str("find").unwrap(), HOSTILE_COLL);
    assert!(html.contains("&lt;script&gt;alert(&#x27;doc&#x27;)"));

    // The document, as a modal and as a page.
    let link = html
        .split("hx-get=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    assert!(
        link.starts_with(&format!("/db/{db}/{coll}/docs/")),
        "{link}"
    );
    for request in [
        authed(&link),
        authed(&link).with_header("HX-Request", "true"),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.status, 200);
        let html = response.body_text();
        assert_no_markup_from_names(&html);
        assert!(!html.contains("<script>alert('id')"));
        assert!(!html.contains("<script>alert('doc')"));
        assert!(html.contains("&lt;script&gt;alert(&#x27;id&#x27;)"));
    }
}

#[test]
fn hostile_text_in_an_error_or_a_query_parameter_is_escaped() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    fake.fault(
        "listDatabases",
        Fault::Refuse("<script>alert('err')</script>"),
    );
    let app = app(&fake);
    let html = app.handle(&authed("/db")).body_text();
    assert!(!html.contains("<script>alert('err')"));
    assert!(html.contains("&lt;script&gt;alert(&#x27;err&#x27;)"));

    // A filter that closes its textarea, and a sort and page size that are
    // not what the form offers.
    let html = app
        .handle(&authed(
            "/db/shop/orders?filter=%3C%2Ftextarea%3E%3Cscript%3Ealert(1)%3C%2Fscript%3E\
             &sort=%22%3E%3Cscript%3E&page_size=%22%3E%3Cscript%3E",
        ))
        .body_text();
    assert!(!html.contains("</textarea><script>"));
    assert!(!html.contains("\"><script>"));
    assert!(html.contains("value=\"50\""));

    // A 404's address is not echoed at all.
    let html = app
        .handle(&authed("/%3Cscript%3Ealert(1)%3C%2Fscript%3E"))
        .body_text();
    assert!(!html.contains("alert(1)"));
}

// ---------------------------------------------------------------- errors --

#[test]
fn an_unknown_address_is_a_404_with_the_chrome() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for url in [
        "/nope",
        "/db/a/b/c",
        "/db/a/b/docs",
        "/db/a/b/docs/t/more",
        "/server/switch",
        "/query",
        "/db//x",
        "/db/%ff",
        "/ws/metrics",
    ] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 404, "{url}");
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains("<h1>Not found</h1>"), "{url}");
        assert!(html.contains("<div class=\"error\">There is no page at this address.</div>"));
    }
    assert!(fake.seen.lock().unwrap().is_empty(), "a 404 ran a command");
}

#[test]
fn a_method_that_is_not_a_read_is_405() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        for url in [
            "/db/shop/orders",
            "/db/shop/collections",
            "/static/css/admin.css",
        ] {
            let request = Request::new(method, url).with_header("X-Admin-Token", TOKEN);
            let response = app.handle(&request);
            assert_eq!(response.status, 405, "{method} {url}");
            assert_eq!(response.header("Allow"), Some("GET, HEAD"));
            assert_chrome(&response.body_text());
        }
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a refused method ran a command"
    );
    // HEAD is a read.
    let head = Request::new("HEAD", "/db").with_header("X-Admin-Token", TOKEN);
    assert_eq!(app.handle(&head).status, 200);
}

#[test]
fn a_command_the_server_refuses_is_shown_on_its_page_with_a_502() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for (command, url, says) in [
        (
            "listDatabases",
            "/db",
            "Could not list databases: the disk is on fire",
        ),
        (
            "listCollections",
            "/db/shop",
            "<div class=\"error\">the disk is on fire</div>",
        ),
        (
            "find",
            "/db/shop/orders",
            "<div class=\"error\">the disk is on fire</div>",
        ),
        (
            "serverStatus",
            "/",
            "Could not read the server's status: the disk is on fire",
        ),
        (
            "serverStatus",
            "/server",
            "serverStatus: the disk is on fire",
        ),
        ("buildInfo", "/server", "buildInfo: the disk is on fire"),
    ] {
        fake.faults.lock().unwrap().clear();
        fake.fault(command, Fault::Refuse("the disk is on fire"));
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 502, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(says), "{url}: {html}");
    }
    // The document view has no page to show it on: the error page.
    fake.faults.lock().unwrap().clear();
    let token = secantus_admin::pagination::encode_id(&Bson::Int32(1)).unwrap();
    fake.fault("find", Fault::Refuse("the disk is on fire"));
    let response = app.handle(&authed(&format!("/db/shop/orders/docs/{token}")));
    assert_eq!(response.status, 502);
    assert!(response
        .body_text()
        .contains("<div class=\"error\">the disk is on fire</div>"));
}

#[test]
fn a_backend_failure_is_the_error_page_with_a_500() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for (command, url) in [
        ("listDatabases", "/db"),
        ("listCollections", "/db/shop"),
        ("collStats", "/db/shop"),
        ("find", "/db/shop/orders"),
        ("serverStatus", "/"),
        ("buildInfo", "/server"),
    ] {
        fake.faults.lock().unwrap().clear();
        fake.fault(command, Fault::Unreachable("the store is closed"));
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 500, "{url}");
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains("<h1>Error</h1>"), "{url}");
        assert!(html.contains("the store is closed"), "{url}: {html}");
        assert!(html.contains("href=\"/\">Dashboard</a>"), "a way back");
    }
}

#[test]
fn a_reply_of_the_wrong_shape_is_an_error_not_an_empty_page() {
    struct Shapeless;
    impl Connection for Shapeless {
        fn run_command(&self, _: &str, _: &Document) -> Result<Document, BackendError> {
            Ok(doc! {"ok": 1.0})
        }
    }
    impl Backend for Shapeless {
        fn connect(&self) -> Arc<dyn Connection> {
            Arc::new(Shapeless)
        }
        fn server_info(&self) -> ServerInfo {
            Fake::default().server_info()
        }
    }
    let app = App::new(TOKEN.to_string(), Arc::new(Shapeless)).unwrap();
    for url in ["/db", "/db/shop", "/db/shop/orders"] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 500, "{url}");
        assert!(
            response
                .body_text()
                .contains("unexpected reply from the server"),
            "{url}"
        );
    }
}

#[test]
fn a_handler_that_panics_is_a_500_and_the_console_goes_on() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    fake.fault("listDatabases", Fault::Panic);
    let app = app(&fake);
    let response = app.handle(&authed("/db"));
    assert_eq!(response.status, 500);
    assert!(response.body_text().contains("the handler panicked"));
    assert_eq!(app.handle(&authed("/db/shop")).status, 200);
}

// ------------------------------------------------------------- the socket --

/// One HTTP/1.1 exchange on a new connection: the status and the raw reply.
fn exchange(address: std::net::SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let status = reply
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("no status line in {reply:?}"))
        .parse()
        .unwrap();
    (status, reply)
}

fn get(address: std::net::SocketAddr, url: &str, extra: &str) -> (u16, String) {
    exchange(
        address,
        &format!("GET {url} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{extra}\r\n"),
    )
}

#[test]
fn the_listener_serves_the_console_over_http_and_stops() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let mut server = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let address = server.address();
    assert!(address.ip().is_loopback(), "{address}");
    assert_ne!(address.port(), 0);
    let token = server.token().to_string();
    assert_eq!(token.len(), 43, "256 bits, base64");
    assert_eq!(server.url(), format!("http://{address}/?t={token}"));

    let (status, reply) = get(address, "/", "");
    assert_eq!(status, 401, "{reply}");
    assert!(reply.ends_with(r#"{"error":"missing or invalid admin token"}"#));

    let (status, reply) = get(address, &format!("/?t={token}"), "");
    assert_eq!(status, 200);
    let lower = reply.to_ascii_lowercase();
    assert!(
        lower.contains("content-type: text/html; charset=utf-8"),
        "{reply}"
    );
    assert!(lower.contains(&format!(
        "set-cookie: secantus-admin-token={}; httponly; path=/; samesite=strict",
        token.to_ascii_lowercase()
    )));
    assert!(reply.contains("<h1>Dashboard</h1>"));

    let cookie = format!("Cookie: secantus-admin-token={token}\r\n");
    let (status, reply) = get(address, "/db/shop/orders", &cookie);
    assert_eq!(status, 200);
    assert!(reply.contains("row-2"));
    assert!(!reply.to_ascii_lowercase().contains("set-cookie"));

    let (status, _) = get(address, "/db", &format!("X-Admin-Token: {token}\r\n"));
    assert_eq!(status, 200);
    let (status, reply) = get(address, "/healthz", "");
    assert_eq!(status, 200);
    assert!(reply.contains("\"version\":\"9.9.9-test\""));
    let (status, _) = get(address, "/static/css/admin.css", "");
    assert_eq!(status, 200);

    // HEAD: the headers, and no body.
    let (status, reply) = exchange(
        address,
        &format!("HEAD /db HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{cookie}\r\n"),
    );
    assert_eq!(status, 200);
    assert!(!reply.contains("<html"), "{reply}");

    server.stop();
    assert!(
        TcpStream::connect(address).is_err(),
        "still listening after stop"
    );
    // Nothing of the console holds the backend any more.
    drop(server);
    assert_eq!(Arc::strong_count(&fake), 1);
}

#[test]
fn each_launch_has_its_own_token_and_the_port_it_was_given() {
    let fake = Fake::with(&[]);
    let a = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let b = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    assert_ne!(a.token(), b.token());
    assert_ne!(a.address().port(), b.address().port());
    // One launch's token does not open the other.
    let (status, _) = get(b.address(), &format!("/?t={}", a.token()), "");
    assert_eq!(status, 401);
    // A port already taken is an error, not a console on some other port.
    let taken = AdminOptions {
        bind: "127.0.0.1".to_string(),
        port: a.address().port(),
    };
    assert!(AdminServer::start(&taken, fake.clone()).is_err());
}

// ----------------------------------------------------------------- login --
//
// A server with access control: the token opens the port and nothing more.
// Behind it the console asks for a database user, the server (here the
// fake, running the real SCRAM server side) checks the password, and each
// page runs on that user's connection.

const TOKEN_COOKIE: &str = "secantus-admin-token=test-token";
const SESSION: &str = "secantus-admin-session";

fn shop_and_hr() -> Arc<Fake> {
    Fake::with_auth(&[
        ("hr", "people", numbered(2)),
        ("shop", "orders", numbered(3)),
    ])
}

/// A login as a browser makes it: the page's form, hidden token field
/// included, with the token cookie.
fn login_request(user: &str, password: &str) -> Request {
    Request::post(
        "/login",
        &[
            ("admin_token", TOKEN),
            ("user", user),
            ("password", password),
            ("db", "admin"),
        ],
    )
    .with_header("Cookie", TOKEN_COOKIE)
}

/// The session id a reply's `Set-Cookie` carries.
fn session_id(response: &Response) -> Option<String> {
    response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Set-Cookie"))
        .find_map(|(_, value)| value.strip_prefix(&format!("{SESSION}=")))
        .map(|rest| rest.split(';').next().unwrap().to_string())
        .filter(|id| !id.is_empty())
}

/// Log in, and the session's id.
fn log_in(app: &App, user: &str, password: &str) -> String {
    let response = app.handle(&login_request(user, password));
    assert_eq!(response.status, 303, "{}", response.body_text());
    assert_eq!(response.header("Location"), Some("/"));
    session_id(&response).expect("a session cookie")
}

/// A `GET` from a browser that holds the token and the session `id`.
fn visit(url: &str, id: &str) -> Request {
    Request::get(url).with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={id}"))
}

#[test]
fn a_server_without_access_control_has_no_login() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    for request in [authed("/login"), login_request("root", "root-pw")] {
        let response = app.handle(&request);
        assert_eq!(response.status, 303, "{}", request.method);
        assert_eq!(response.header("Location"), Some("/"));
        assert_eq!(session_id(&response), None);
    }
    let page = app.handle(&authed("/db")).body_text();
    assert!(page.contains("<a href=\"/db/shop\">shop</a>"));
    assert!(!page.contains("Log out") && !page.contains("/logout"));
    assert_eq!(app.sessions(), 0);
    // One connection, the console's own, and no SCRAM on it.
    assert_eq!(*fake.connections.lock().unwrap(), 1);
    assert!(fake.ran("saslStart").is_empty());
}

#[test]
fn with_access_control_the_token_alone_gets_the_login_page_and_no_data() {
    let fake = shop_and_hr();
    let app = app(&fake);
    for url in [
        "/",
        "/db",
        "/db/shop",
        "/db/shop/orders",
        "/server",
        "/nope",
    ] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 303, "{url}");
        assert_eq!(response.header("Location"), Some("/login"), "{url}");
        assert_eq!(response.body_text(), "", "{url}");
        // htmx would put a followed redirect's page inside an element.
        let partial = app.handle(&authed(url).with_header("HX-Request", "true"));
        assert_eq!(partial.status, 401, "{url}");
        assert_eq!(partial.header("HX-Redirect"), Some("/login"), "{url}");
        assert_eq!(partial.body_text(), "", "{url}");
    }
    // A session id that is not one is no session.
    let stale = app.handle(&visit("/db", "not-a-session"));
    assert_eq!(stale.header("Location"), Some("/login"));
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a request with no session ran a command"
    );

    let form = app.handle(&authed("/login"));
    assert_eq!(form.status, 200);
    let html = form.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Log in</h1>"));
    assert!(html.contains(r#"<form method="post" action="/login""#));
    assert!(html.contains(r#"<input type="hidden" name="admin_token" value="test-token" />"#));
    assert!(html.contains(r#"name="user""#) && html.contains(r#"type="password" name="password""#));
    assert!(html.contains(r#"name="db" value="admin""#));
    assert!(html.contains("A session ends after 30 minutes without use"));
    // No page is linked from it: each would lead back here.
    assert!(!html.contains("<a href=\"/db\"") && !html.contains("<a href=\"/\""));
    assert!(html.contains(r#"title="Log in first">Databases</span>"#));
    assert!(!html.contains("Log out"));

    // The token still guards the login page itself, and the open paths
    // stay open.
    assert_eq!(app.handle(&Request::get("/login")).status, 401);
    assert_eq!(app.handle(&Request::get("/healthz")).status, 200);
    assert_eq!(
        app.handle(&Request::get("/static/css/admin.css")).status,
        200
    );
    // And a session without the token is not let in by the gate.
    let id = log_in(&app, "root", "root-pw");
    let no_token = Request::get("/db").with_header("Cookie", &format!("{SESSION}={id}"));
    assert_eq!(app.handle(&no_token).status, 401);
}

#[test]
fn a_wrong_password_and_an_unknown_user_get_the_same_refusal() {
    let fake = shop_and_hr();
    let app = app(&fake);
    // A form with no name is not a login attempt.
    let no_name = app.handle(&login_request("", "x"));
    assert_eq!(no_name.status, 400);
    assert!(no_name.body_text().contains("Enter a user name."));
    assert!(fake.ran("saslStart").is_empty());

    let wrong = app.handle(&login_request("root", "not-the-pw"));
    let unknown = app.handle(&login_request("nobody", "not-the-pw"));
    for response in [&wrong, &unknown] {
        assert_eq!(response.status, 401);
        assert_eq!(session_id(response), None);
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(r#"<div class="error">Authentication failed.</div>"#));
        assert!(!html.contains("not-the-pw"), "the password is on the page");
        assert!(html.contains(r#"type="password" name="password" autocomplete"#));
    }
    // Nothing but the name that was typed tells the two apart.
    assert_eq!(
        wrong.body_text(),
        unknown.body_text().replace("nobody", "root")
    );
    // A user of another database is not this one.
    let other_db = Request::post(
        "/login",
        &[
            ("admin_token", TOKEN),
            ("user", "root"),
            ("password", "root-pw"),
            ("db", "shop"),
        ],
    )
    .with_header("Cookie", TOKEN_COOKIE);
    assert_eq!(app.handle(&other_db).status, 401);
    assert_eq!(app.sessions(), 0);
    assert!(fake.ran("find").is_empty() && fake.ran("listDatabases").is_empty());
}

#[test]
fn a_root_user_logs_in_and_sees_everything() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let response = app.handle(&login_request("root", "root-pw"));
    assert_eq!(response.status, 303);
    let id = session_id(&response).unwrap();
    assert_eq!(id.len(), 43, "256 bits from the OS, base64");
    assert_eq!(
        response.header("Set-Cookie"),
        Some(format!("{SESSION}={id}; HttpOnly; Path=/; SameSite=Strict").as_str())
    );
    assert_eq!(app.sessions(), 1);
    // The conversation was the server's: both steps, on a connection of
    // the session's own.
    assert_eq!(fake.ran("saslStart").len(), 1);
    assert_eq!(fake.ran("saslContinue").len(), 1);
    assert_eq!(*fake.connections.lock().unwrap(), 2);

    let databases = app.handle(&visit("/db", &id));
    assert_eq!(databases.status, 200);
    let html = databases.body_text();
    assert!(html.contains("<a href=\"/db/hr\">hr</a>"));
    assert!(html.contains("<a href=\"/db/shop\">shop</a>"));
    // The header says who, and offers the way out, token in its form.
    assert!(html.contains("<span title=\"Signed in as this database user\">root@admin</span>"));
    assert!(html.contains(r#"<form method="post" action="/logout""#));
    assert!(html.contains(r#"<input type="hidden" name="admin_token" value="test-token" />"#));
    assert!(
        html.contains("<a href=\"/db\""),
        "the sidebar is linked again"
    );
    for url in ["/", "/db/hr", "/db/hr/people", "/db/shop/orders", "/server"] {
        assert_eq!(app.handle(&visit(url, &id)).status, 200, "{url}");
    }
    // Logged in, the login page has nothing to ask.
    let again = app.handle(&visit("/login", &id));
    assert_eq!((again.status, again.header("Location")), (303, Some("/")));
}

#[test]
fn a_user_sees_what_the_server_allows_and_a_403_for_the_rest() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "reader", "reader-pw");

    // listDatabases answers a user with the databases it may see.
    let databases = app.handle(&visit("/db", &id));
    assert_eq!(databases.status, 200);
    let html = databases.body_text();
    assert!(html.contains("<a href=\"/db/shop\">shop</a>"));
    assert!(!html.contains("/db/hr"), "{html}");
    assert!(html.contains("reader@admin"));

    assert_eq!(app.handle(&visit("/db/shop", &id)).status, 200);
    let orders = app.handle(&visit("/db/shop/orders", &id));
    assert_eq!(orders.status, 200);
    assert!(orders.body_text().contains("row-3"));

    // Another database's pages: the server's refusal, in its words, on
    // the page, in the chrome, with a 403.
    let refusal = "not authorized on hr to execute command { listCollections: 1 }";
    let collections = app.handle(&visit("/db/hr", &id));
    assert_eq!(collections.status, 403);
    let html = collections.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Collections in hr</h1>"));
    assert!(
        html.contains(&format!("<div class=\"error\">{refusal}</div>")),
        "{html}"
    );
    assert!(html.contains("reader@admin") && html.contains("<a href=\"/db\""));

    let people = app.handle(&visit("/db/hr/people", &id));
    assert_eq!(people.status, 403);
    let html = people.body_text();
    assert_chrome(&html);
    assert!(html.contains("not authorized on hr to execute command { find: 1 }"));
    assert!(!html.contains("row-1"), "a refused page showed documents");

    let token = secantus_admin::pagination::encode_id(&Bson::Int32(1)).unwrap();
    for request in [
        visit(&format!("/db/hr/people/docs/{token}"), &id),
        visit(&format!("/db/hr/people/docs/{token}"), &id).with_header("HX-Request", "true"),
    ] {
        let document = app.handle(&request);
        assert_eq!(document.status, 403);
        assert!(document.body_text().contains("not authorized on hr"));
        assert!(!document.body_text().contains("row-1"));
    }

    // The dashboard and the server page need serverStatus, which this
    // user may not run: said so, not shown as zeros with a 200.
    let dashboard = app.handle(&visit("/", &id));
    assert_eq!(dashboard.status, 403);
    assert!(dashboard
        .body_text()
        .contains("not authorized on admin to execute command { serverStatus: 1 }"));
    let server = app.handle(&visit("/server", &id));
    assert_eq!(server.status, 403);
    assert!(server
        .body_text()
        .contains("serverStatus: not authorized on admin"));
}

#[test]
fn two_sessions_are_two_users_on_two_connections() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let reader = log_in(&app, "reader", "reader-pw");
    let root = log_in(&app, "root", "root-pw");
    assert_ne!(reader, root);
    assert_eq!(app.sessions(), 2);
    // Interleaved: neither becomes the other.
    for _ in 0..2 {
        assert_eq!(app.handle(&visit("/db/hr", &reader)).status, 403);
        assert_eq!(app.handle(&visit("/db/hr", &root)).status, 200);
    }
    assert!(app
        .handle(&visit("/db", &root))
        .body_text()
        .contains("root@admin"));
    assert!(app
        .handle(&visit("/db", &reader))
        .body_text()
        .contains("reader@admin"));

    // The same browser logging in again leaves its old session.
    let again = app.handle(
        &login_request("reader", "reader-pw")
            .with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={root}")),
    );
    let newer = session_id(&again).unwrap();
    assert_eq!(app.sessions(), 2);
    assert_eq!(app.handle(&visit("/db", &root)).status, 303);
    assert_eq!(app.handle(&visit("/db/hr", &newer)).status, 403);
}

#[test]
fn logging_out_ends_the_session() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "root", "root-pw");
    assert_eq!(app.handle(&visit("/db", &id)).status, 200);

    let out = app.handle(
        &Request::post("/logout", &[("admin_token", TOKEN)])
            .with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={id}")),
    );
    assert_eq!((out.status, out.header("Location")), (303, Some("/login")));
    assert_eq!(
        out.header("Set-Cookie"),
        Some("secantus-admin-session=; Max-Age=0; HttpOnly; Path=/; SameSite=Strict")
    );
    assert_eq!(app.sessions(), 0);
    // The id the browser held opens nothing now.
    let after = app.handle(&visit("/db", &id));
    assert_eq!(
        (after.status, after.header("Location")),
        (303, Some("/login"))
    );
    // Logging out twice, or with no session, is not an error.
    let out = app.handle(
        &Request::post("/logout", &[("admin_token", TOKEN)]).with_header("Cookie", TOKEN_COOKIE),
    );
    assert_eq!(out.status, 303);
}

#[test]
fn a_post_that_carries_only_cookies_is_refused() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "root", "root-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={id}");
    let ran_before = fake.ran("saslStart").len();

    // What another site's form, submitted in the operator's browser, would
    // send: the right fields and the browser's cookies, without the token.
    let forged_login = Request::post(
        "/login",
        &[
            ("user", "reader"),
            ("password", "reader-pw"),
            ("db", "admin"),
        ],
    )
    .with_header("Cookie", &cookies);
    let forged_logout = Request::post("/logout", &[]).with_header("Cookie", &cookies);
    // The token in the URL is not the token in the form either.
    let by_query = Request::post("/logout?t=test-token", &[]).with_header("Cookie", &cookies);
    let wrong_token =
        Request::post("/logout", &[("admin_token", "guess")]).with_header("Cookie", &cookies);
    // And with the token, a request the browser says is another site's.
    let cross_site = Request::post("/logout", &[("admin_token", TOKEN)])
        .with_header("Cookie", &cookies)
        .with_header("Sec-Fetch-Site", "cross-site");
    let other_origin = Request::post("/logout", &[("admin_token", TOKEN)])
        .with_header("Cookie", &cookies)
        .with_header("Host", "127.0.0.1:8081")
        .with_header("Origin", "http://evil.example");
    for (what, request) in [
        ("login", forged_login),
        ("logout", forged_logout),
        ("?t=", by_query),
        ("wrong token", wrong_token),
        ("cross-site", cross_site),
        ("origin", other_origin),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.status, 403, "{what}");
        assert!(
            response.body_text().contains("This request was refused"),
            "{what}"
        );
        assert_eq!(session_id(&response), None, "{what}");
        assert_eq!(response.header("Set-Cookie"), None, "{what}");
    }
    // Nothing happened: no login was tried, and the session is alive.
    assert_eq!(fake.ran("saslStart").len(), ran_before);
    assert_eq!(app.sessions(), 1);
    assert_eq!(app.handle(&visit("/db", &id)).status, 200);

    // The same from the page (its hidden field), or from a script (the
    // header), goes through.
    let by_header = Request::post("/logout", &[])
        .with_header("Cookie", &cookies)
        .with_header("X-Admin-Token", TOKEN)
        .with_header("Host", "127.0.0.1:8081")
        .with_header("Origin", "http://127.0.0.1:8081")
        .with_header("Sec-Fetch-Site", "same-origin");
    assert_eq!(app.handle(&by_header).status, 303);
    assert_eq!(app.sessions(), 0);
}

#[test]
fn a_session_ends_when_idle_and_the_number_of_sessions_is_capped() {
    let fake = shop_and_hr();
    let idle = std::time::Duration::from_millis(300);
    let app = App::with_session_limits(TOKEN.to_string(), fake.clone(), idle, 2).unwrap();
    let first = log_in(&app, "root", "root-pw");
    assert_eq!(app.handle(&visit("/db", &first)).status, 200);
    std::thread::sleep(idle + std::time::Duration::from_millis(100));
    let late = app.handle(&visit("/db", &first));
    assert_eq!(
        (late.status, late.header("Location")),
        (303, Some("/login"))
    );
    assert_eq!(app.sessions(), 0);

    // Three logins where two fit: the one used longest ago makes room.
    let long = std::time::Duration::from_secs(3600);
    let app = App::with_session_limits(TOKEN.to_string(), fake.clone(), long, 2).unwrap();
    let a = log_in(&app, "root", "root-pw");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let b = log_in(&app, "reader", "reader-pw");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(app.handle(&visit("/db", &a)).status, 200);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let c = log_in(&app, "root", "root-pw");
    assert_eq!(app.sessions(), 2);
    assert_eq!(app.handle(&visit("/db", &b)).status, 303);
    assert_eq!(app.handle(&visit("/db", &a)).status, 200);
    assert_eq!(app.handle(&visit("/db", &c)).status, 200);
}

#[test]
fn repeated_failed_logins_from_an_address_are_made_to_wait() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let here: std::net::IpAddr = "192.0.2.7".parse().unwrap();
    let elsewhere: std::net::IpAddr = "192.0.2.8".parse().unwrap();
    for _ in 0..3 {
        let response = app.handle(&login_request("root", "guess").with_remote(here));
        assert_eq!(response.status, 401);
    }
    let tried = fake.ran("saslStart").len();
    assert_eq!(tried, 3);
    // The next is not looked at, right password or not.
    let held = app.handle(&login_request("root", "root-pw").with_remote(here));
    assert_eq!(held.status, 429);
    assert_eq!(held.header("Retry-After"), Some("1"));
    assert!(held
        .body_text()
        .contains("Too many failed logins from this address. Try again in 1 second."));
    assert_eq!(session_id(&held), None);
    assert_eq!(fake.ran("saslStart").len(), tried, "a held login was tried");
    // Another address is not held for this one's failures.
    let other = app.handle(&login_request("root", "root-pw").with_remote(elsewhere));
    assert_eq!(other.status, 303);
    // After the wait, the right password logs in, and the count is cleared.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let later = app.handle(&login_request("root", "root-pw").with_remote(here));
    assert_eq!(later.status, 303, "{}", later.body_text());
    assert_eq!(
        app.handle(&login_request("root", "guess").with_remote(here))
            .status,
        401
    );
}
