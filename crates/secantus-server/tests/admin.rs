//! The admin console (`secantus-mdb-admin`: `secantus_admin`'s pages over
//! its wire-protocol backend) against this server, as a client of it on a
//! socket. The server holds users and nothing else, so this runs in the
//! `rust` CI job: that the console is behind its token, that it is a
//! program apart from the server, and that on a server with access
//! control it has no privileges of its own. There the token gets the login
//! page; the password is checked by the server's own SCRAM; each session's
//! pages show what its user's roles allow, through the same access control
//! that refuses a wire client; and logging out ends it. The pages
//! themselves are tested in `secantus-admin`, and over a real store in
//! `tests/test_rust_admin_console.py`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bson::{doc, Bson, Document};
use secantus_admin::scram::ScramClient;
use secantus_admin::wire::{Target, WireBackend};
use secantus_admin::{AdminOptions, AdminServer};
use secantus_commands::storage::{RawHint, Storage, StorageError, UpdateOutcome};
use secantus_commands::CursorRegistry;
use secantus_server::{bind, RunningServer, ServerConfig};
use secantus_wire::{build_op_msg_reply, Header, Op, HEADER_SIZE};

/// A storage of users only: `bind` needs a storage, and a login needs
/// somewhere for `createUser` to have put the user. It names two
/// databases, `hr` and `shop`, each with one empty collection `c`.
#[derive(Default)]
struct UsersOnly {
    users: Mutex<BTreeMap<(String, String), Vec<u8>>>,
    /// Every document an insert was asked to store, and where. (None is
    /// stored: this is a storage of users only.)
    inserted: Mutex<Vec<(String, String, Document)>>,
}

impl Storage for UsersOnly {
    fn insert(
        &self,
        db: &str,
        coll: &str,
        docs: Vec<Vec<u8>>,
        _ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError> {
        let mut inserted = self.inserted.lock().unwrap();
        for doc in &docs {
            let doc = secantus_commands::bsondoc::from_bytes(doc).expect("a BSON document");
            inserted.push((db.to_string(), coll.to_string(), doc));
        }
        Ok((docs.len(), Vec::new()))
    }
    fn update_matching(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _update: &Document,
        _multi: bool,
        _upsert: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        Ok(UpdateOutcome::default())
    }
    fn delete_matching(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _limit: usize,
    ) -> Result<usize, StorageError> {
        Ok(0)
    }
    fn count_matching(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
    ) -> Result<usize, StorageError> {
        Ok(0)
    }
    fn find(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _sort: Option<&Document>,
        _hint: Option<RawHint<'_>>,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        Ok(Vec::new())
    }
    fn list_databases(&self) -> Result<Vec<String>, StorageError> {
        Ok(vec!["hr".to_string(), "shop".to_string()])
    }
    fn list_collections(&self, db: &str) -> Result<Vec<String>, StorageError> {
        Ok(match db {
            "hr" | "shop" => vec!["c".to_string()],
            _ => Vec::new(),
        })
    }
    fn add_user(
        &self,
        db: &str,
        username: &str,
        record: &[u8],
        replace: bool,
    ) -> Result<bool, StorageError> {
        let mut users = self.users.lock().unwrap();
        let key = (db.to_string(), username.to_string());
        if users.contains_key(&key) && !replace {
            return Ok(false);
        }
        users.insert(key, record.to_vec());
        Ok(true)
    }
    fn get_user(&self, db: &str, username: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let users = self.users.lock().unwrap();
        Ok(users.get(&(db.to_string(), username.to_string())).cloned())
    }
    fn drop_user(&self, db: &str, username: &str) -> Result<bool, StorageError> {
        let mut users = self.users.lock().unwrap();
        Ok(users
            .remove(&(db.to_string(), username.to_string()))
            .is_some())
    }
    fn list_users(
        &self,
        db: Option<&str>,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        let users = self.users.lock().unwrap();
        Ok(users
            .iter()
            .filter(|((its_db, _), _)| db.is_none_or(|db| db == its_db))
            .skip(skip)
            .take(if limit == 0 { usize::MAX } else { limit })
            .map(|(_, record)| record.clone())
            .collect())
    }
}

fn start(require_auth: bool) -> RunningServer {
    start_keeping(require_auth).0
}

/// [`start`], and the storage, to see what was written to it.
fn start_keeping(require_auth: bool) -> (RunningServer, Arc<UsersOnly>) {
    start_configured(require_auth, false)
}

/// [`start_keeping`], with the test commands (`configureFailPoint`) on or
/// off.
fn start_configured(require_auth: bool, test_commands: bool) -> (RunningServer, Arc<UsersOnly>) {
    start_named(require_auth, test_commands, None)
}

/// [`start_configured`], as a member of the replica set `replica_set`: a
/// change stream is opened only on one.
fn start_named(
    require_auth: bool,
    test_commands: bool,
    replica_set: Option<&str>,
) -> (RunningServer, Arc<UsersOnly>) {
    let kept = Arc::new(UsersOnly::default());
    let storage: Arc<dyn Storage> = kept.clone();
    let config = ServerConfig {
        replica_set_name: replica_set.map(str::to_string),
        require_auth,
        enable_test_commands: test_commands,
        db_path: Some("/data/store".to_string()),
        ..ServerConfig::default()
    };
    let server = bind(
        "127.0.0.1:0",
        config,
        storage,
        Arc::new(CursorRegistry::new()),
    )
    .unwrap();
    (server, kept)
}

/// A console pointed at a server, as `secantus-mdb-admin` is: it stops when
/// dropped, and its history files go with it.
struct Console {
    served: AdminServer,
    /// Where it keeps the query page's history.
    history: PathBuf,
}

impl Console {
    fn url(&self) -> String {
        self.served.url()
    }

    fn address(&self) -> SocketAddr {
        self.served.address()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.served.stop();
        let _ = std::fs::remove_dir_all(&self.history);
    }
}

/// Start a console for `server`, connecting to it over its wire protocol.
fn start_console(server: &RunningServer) -> Console {
    static CONSOLES: AtomicUsize = AtomicUsize::new(0);
    let history = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "admin-history-{}-{}",
        std::process::id(),
        CONSOLES.fetch_add(1, Ordering::SeqCst)
    ));
    let target = Target::parse(&server.uri()).unwrap();
    let backend = WireBackend::open(target, Some(history.clone())).unwrap();
    let served = AdminServer::start(&AdminOptions::default(), Arc::new(backend)).unwrap();
    Console { served, history }
}

/// A wire client's connection: one socket, kept, as a driver's is.
struct Wire {
    sock: TcpStream,
}

impl Wire {
    fn connect(address: SocketAddr) -> Wire {
        let sock = TcpStream::connect(address).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Wire { sock }
    }

    fn command(&mut self, command: Document) -> Document {
        let mut body = Vec::new();
        command.to_writer(&mut body).unwrap();
        self.sock
            .write_all(&build_op_msg_reply(0, 1, &body, 0))
            .unwrap();
        let mut head = [0u8; HEADER_SIZE];
        self.sock.read_exact(&mut head).unwrap();
        let header = Header::unpack(&head).unwrap();
        let mut body = vec![0u8; header.body_len().unwrap()];
        self.sock.read_exact(&mut body).unwrap();
        match secantus_wire::parse_body(header.op_code, &body).unwrap() {
            Op::Msg(msg) => secantus_commands::bsondoc::from_bytes(msg.body).unwrap(),
            _ => panic!("expected OP_MSG"),
        }
    }

    /// Authenticate this connection, as a driver does (SCRAM-SHA-256).
    fn log_in(&mut self, user: &str, password: &str) {
        let binary = |bytes: Vec<u8>| {
            Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes,
            })
        };
        let payload = |reply: &Document| match reply.get("payload") {
            Some(Bson::Binary(payload)) => payload.bytes.clone(),
            _ => panic!("no payload in {reply}"),
        };
        let client = ScramClient::new(user).unwrap();
        let start = self.command(doc! {
            "saslStart": 1, "mechanism": "SCRAM-SHA-256",
            "payload": binary(client.client_first()), "$db": "admin",
        });
        assert_eq!(start.get_f64("ok"), Ok(1.0), "{start}");
        let (client_final, signature) = client.client_final(password, &payload(&start)).unwrap();
        let done = self.command(doc! {
            "saslContinue": 1, "conversationId": start.get_i32("conversationId").unwrap(),
            "payload": binary(client_final), "$db": "admin",
        });
        assert_eq!(done.get_f64("ok"), Ok(1.0), "{done}");
        signature.verify(&payload(&done)).unwrap();
    }
}

/// The server's users, made as an operator makes them: the first over the
/// localhost exception, the second by the first. `root` may do anything;
/// `reader` may read the database `shop`.
fn create_users(server: &RunningServer) {
    let mut wire = Wire::connect(server.address());
    let made = wire.command(doc! {
        "createUser": "root", "pwd": "root-pw",
        "roles": [{"role": "root", "db": "admin"}], "$db": "admin",
    });
    assert_eq!(made.get_f64("ok"), Ok(1.0), "{made}");
    wire.log_in("root", "root-pw");
    let made = wire.command(doc! {
        "createUser": "reader", "pwd": "reader-pw",
        "roles": [{"role": "read", "db": "shop"}], "$db": "admin",
    });
    assert_eq!(made.get_f64("ok"), Ok(1.0), "{made}");
}

/// One HTTP reply.
struct Reply {
    status: u16,
    /// The header lines, lower-cased names.
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The value of the cookie `name` among the reply's `Set-Cookie`s.
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k == "set-cookie")
            .find_map(|(_, v)| v.strip_prefix(&format!("{name}=")))
            .map(|rest| rest.split(';').next().unwrap().to_string())
    }
}

/// One request on a new connection. `form`: a `POST` of these fields.
fn http(address: SocketAddr, url: &str, cookies: &str, form: Option<&[(&str, &str)]>) -> Reply {
    let mut sock = TcpStream::connect(address).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let cookie = if cookies.is_empty() {
        String::new()
    } else {
        format!("Cookie: {cookies}\r\n")
    };
    let request = match form {
        None => {
            format!("GET {url} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{cookie}\r\n")
        }
        Some(fields) => {
            // The values these tests send need no escaping.
            let body: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let body = body.join("&");
            format!(
                "POST {url} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{cookie}\
                 Content-Type: application/x-www-form-urlencoded\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
        }
    };
    sock.write_all(request.as_bytes()).unwrap();
    let mut reply = Vec::new();
    sock.read_to_end(&mut reply).unwrap();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let (head, body) = reply
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no header end in {reply:?}"));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_else(|| panic!("no status line in {reply:?}"))
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_string(),
    }
}

/// One `GET` on a new connection: the status and the body.
fn http_get(address: SocketAddr, url: &str) -> (u16, String) {
    let reply = http(address, url, "", None);
    (reply.status, reply.body)
}

#[test]
fn the_console_is_served_behind_its_token_and_is_a_program_apart() {
    let mut server = start(false);
    let mut console = start_console(&server);
    let url = console.url();
    let address = console.address();
    assert!(address.ip().is_loopback(), "{address}");
    assert_ne!(address, server.address(), "a port of its own");
    let token = url
        .strip_prefix(&format!("http://{address}/?t="))
        .unwrap_or_else(|| panic!("{url}"));
    assert_eq!(token.len(), 43, "256 bits from the OS, base64: {token}");

    let (status, _) = http_get(address, "/");
    assert_eq!(status, 401);
    let (status, _) = http_get(address, "/db");
    assert_eq!(status, 401);
    let (status, reply) = http_get(address, "/healthz");
    assert_eq!(status, 200);
    // The server's own version, as its `buildInfo` gives it.
    assert!(
        reply.contains(&format!("\"version\":\"{}\"", secantus_server::VERSION)),
        "{reply}"
    );
    assert!(reply.contains("\"mongo_ok\":true"), "{reply}");

    let (status, reply) = http_get(address, &format!("/?t={token}"));
    assert_eq!(status, 200, "{reply}");
    assert!(reply.contains("<h1>Dashboard</h1>"));
    // The header names the server the console is pointed at.
    let wire = server.address().to_string();
    assert!(reply.contains(&wire.replace('/', "&#x2f;")), "{reply}");
    let (status, reply) = http_get(address, &format!("/db?t={token}"));
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = http_get(address, &format!("/server?t={token}"));
    assert_eq!(status, 200, "{reply}");
    assert!(reply.contains("<td>Access control</td>\n        <td><code>off</code></td>"));

    // The server stops, and the console does not: it says the server
    // cannot be had, on a page of its own and in its health.
    server.stop();
    let (status, reply) = http_get(address, "/healthz");
    assert_eq!(status, 200, "{reply}");
    assert!(reply.contains("\"mongo_ok\":false"), "{reply}");
    let (status, _) = http_get(address, &format!("/db?t={token}"));
    assert!(status >= 500, "{status}");

    // And the console stops by itself.
    console.served.stop();
    assert!(
        TcpStream::connect(address).is_err(),
        "the console did not stop"
    );
}

#[test]
fn a_console_does_not_start_without_its_server() {
    let mut server = start(false);
    let uri = server.uri();
    server.stop();
    let refused = WireBackend::open(Target::parse(&uri).unwrap(), None)
        .err()
        .expect("no server, no console");
    assert!(
        refused
            .to_string()
            .contains("no connection to the server at 127.0.0.1:"),
        "{refused}"
    );
}

const TOKEN_COOKIE: &str = "secantus-admin-token";
const SESSION_COOKIE: &str = "secantus-admin-session";

/// A console on a server with access control and the two users: its
/// address and its token.
fn console_under_auth(server: &RunningServer) -> (Console, SocketAddr, String) {
    create_users(server);
    let console = start_console(server);
    let token = console.url().rsplit("?t=").next().unwrap().to_string();
    let address = console.address();
    (console, address, token)
}

/// Log in through the page's form; the cookies of the session.
fn log_in(address: SocketAddr, token: &str, user: &str, password: &str) -> String {
    let reply = http(
        address,
        "/login",
        &format!("{TOKEN_COOKIE}={token}"),
        Some(&[
            ("admin_token", token),
            ("user", user),
            ("password", password),
            ("db", "admin"),
        ]),
    );
    assert_eq!(reply.status, 303, "{}", reply.body);
    assert_eq!(reply.header("location"), Some("/"));
    let session = reply.cookie(SESSION_COOKIE).expect("a session cookie");
    assert_eq!(session.len(), 43);
    format!("{TOKEN_COOKIE}={token}; {SESSION_COOKIE}={session}")
}

/// What an unauthenticated wire client is refused: what the pages read.
fn assert_a_wire_client_is_refused(server: &RunningServer) {
    let mut wire = Wire::connect(server.address());
    for command in [
        doc! {"serverStatus": 1, "$db": "admin"},
        doc! {"listDatabases": 1, "$db": "admin"},
        doc! {"listCollections": 1, "$db": "shop"},
        doc! {"find": "c", "$db": "shop"},
    ] {
        let reply = wire.command(command.clone());
        assert_eq!(reply.get_i32("code"), Ok(13), "{command}: {reply}");
    }
}

#[test]
fn under_auth_the_token_alone_gets_the_login_page_and_no_data() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    assert_a_wire_client_is_refused(&server);

    // No token: nothing, as on any server.
    assert_eq!(http_get(address, "/db").0, 401);
    assert_eq!(http_get(address, "/login").0, 401);
    // The token: the login page, for every page asked for.
    let token_only = format!("{TOKEN_COOKIE}={token}");
    for page in ["/", "/db", "/db/shop", "/db/shop/c", "/server"] {
        for reply in [
            http(address, &format!("{page}?t={token}"), "", None),
            http(address, page, &token_only, None),
        ] {
            assert_eq!(reply.status, 303, "{page}: {}", reply.body);
            assert_eq!(reply.header("location"), Some("/login"), "{page}");
            assert_eq!(reply.body, "", "{page}");
        }
    }
    let form = http(address, "/login", &token_only, None);
    assert_eq!(form.status, 200);
    assert!(form.body.contains("<h1>Log in</h1>"));
    assert!(form.body.contains(r#"<form method="post" action="/login""#));
    // It names the server, and shows nothing the server holds.
    assert!(!form.body.contains("shop") && !form.body.contains("/db/"));
    // /healthz stays open: the console is up and the server answers ping.
    let (status, health) = http_get(address, "/healthz");
    assert_eq!(status, 200);
    assert!(health.contains("\"mongo_ok\":true"), "{health}");

    // Opening the console gave no one anything on the wire either.
    assert_a_wire_client_is_refused(&server);
    server.stop();
}

#[test]
fn under_auth_a_wrong_password_is_refused_as_an_unknown_user_is() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let token_only = format!("{TOKEN_COOKIE}={token}");
    let try_login = |user: &str, password: &str, db: &str| {
        http(
            address,
            "/login",
            &token_only,
            Some(&[
                ("admin_token", &token),
                ("user", user),
                ("password", password),
                ("db", db),
            ]),
        )
    };
    let wrong = try_login("root", "not-it", "admin");
    let unknown = try_login("nobody", "not-it", "admin");
    // A user of `admin` is not a user of `shop`.
    let other_db = try_login("root", "root-pw", "shop");
    for reply in [&wrong, &unknown, &other_db] {
        assert_eq!(reply.status, 401, "{}", reply.body);
        assert_eq!(reply.cookie(SESSION_COOKIE), None);
        // mongod's words for both (measured 8.2.11).
        assert!(reply
            .body
            .contains(r#"<div class="error">Authentication failed.</div>"#));
        assert!(!reply.body.contains("not-it") && !reply.body.contains("root-pw"));
    }
    assert_eq!(wrong.body, unknown.body.replace("nobody", "root"));

    // The form's fields without its token (another site's form, with the
    // browser's cookies) are refused before any password is looked at.
    let forged = http(
        address,
        "/login",
        &token_only,
        Some(&[("user", "root"), ("password", "root-pw"), ("db", "admin")]),
    );
    assert_eq!(forged.status, 403, "{}", forged.body);
    assert_eq!(forged.cookie(SESSION_COOKIE), None);

    // And none of it left a session: the token still gets the login page.
    assert_eq!(http(address, "/db", &token_only, None).status, 303);
    server.stop();
}

#[test]
fn under_auth_a_root_user_sees_everything_and_logging_out_ends_it() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let cookies = log_in(address, &token, "root", "root-pw");
    for page in [
        "/",
        "/db",
        "/db/hr",
        "/db/hr/c",
        "/db/shop",
        "/db/shop/c",
        "/server",
    ] {
        let reply = http(address, page, &cookies, None);
        assert_eq!(reply.status, 200, "{page}: {}", reply.body);
        assert!(reply.body.contains("root@admin"), "{page}");
        assert!(
            !reply.body.contains("not authorized"),
            "{page}: {}",
            reply.body
        );
    }
    let databases = http(address, "/db", &cookies, None).body;
    assert!(
        databases.contains(r#"<a href="/db/hr">hr</a>"#),
        "{databases}"
    );
    assert!(databases.contains(r#"<a href="/db/shop">shop</a>"#));
    let server_page = http(address, "/server", &cookies, None).body;
    assert!(server_page.contains("<td>Access control</td>\n        <td><code>on</code></td>"));
    assert!(
        server_page.contains("<td>Uptime</td>"),
        "serverStatus was read"
    );

    // The session is the browser's, not the wire's: a client is refused
    // as before.
    assert_a_wire_client_is_refused(&server);

    // Logging out needs the token in the form, like any change...
    let forged = http(address, "/logout", &cookies, Some(&[]));
    assert_eq!(forged.status, 403);
    assert_eq!(http(address, "/db", &cookies, None).status, 200);
    // ...and with it, ends the session: its cookie opens nothing.
    let out = http(
        address,
        "/logout",
        &cookies,
        Some(&[("admin_token", &token)]),
    );
    assert_eq!(out.status, 303);
    assert_eq!(out.header("location"), Some("/login"));
    assert_eq!(out.cookie(SESSION_COOKIE).as_deref(), Some(""));
    let after = http(address, "/db", &cookies, None);
    assert_eq!(after.status, 303);
    assert_eq!(after.header("location"), Some("/login"));
    assert_eq!(after.body, "");
    server.stop();
}

#[test]
fn under_auth_a_user_sees_its_database_and_a_403_on_another() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let cookies = log_in(address, &token, "reader", "reader-pw");

    // Its own database's pages.
    for page in ["/db/shop", "/db/shop/c"] {
        let reply = http(address, page, &cookies, None);
        assert_eq!(reply.status, 200, "{page}: {}", reply.body);
        assert!(reply.body.contains("reader@admin"), "{page}");
    }
    // Another's: the server's refusal, on the page, in the chrome.
    for page in ["/db/hr", "/db/hr/c"] {
        let reply = http(address, page, &cookies, None);
        assert_eq!(reply.status, 403, "{page}: {}", reply.body);
        assert!(
            reply
                .body
                .contains("not authorized on hr to execute command"),
            "{}",
            reply.body
        );
        assert!(reply.body.contains(r#"<aside class="sidebar">"#), "{page}");
        assert!(reply.body.contains("reader@admin"), "{page}");
    }
    // The databases page shows what listDatabases answers this user.
    let databases = http(address, "/db", &cookies, None);
    assert_eq!(databases.status, 200, "{}", databases.body);
    assert!(
        databases.body.contains(r#"<a href="/db/shop">shop</a>"#),
        "{}",
        databases.body
    );
    assert!(!databases.body.contains("/db/hr"), "{}", databases.body);
    // serverStatus is not a reader's to run: the dashboard says so.
    let dashboard = http(address, "/", &cookies, None);
    assert_eq!(dashboard.status, 403, "{}", dashboard.body);
    assert!(dashboard
        .body
        .contains("not authorized on admin to execute command"));

    // A root session beside it is root, and this one is still the reader.
    let root = log_in(address, &token, "root", "root-pw");
    assert_eq!(http(address, "/db/hr", &root, None).status, 200);
    assert_eq!(http(address, "/db/hr", &cookies, None).status, 403);
    server.stop();
}

/// One request of any method, with `headers` (whole lines) and, when there
/// is one, a form as its body. The values these tests send need no escaping.
fn send(
    address: SocketAddr,
    method: &str,
    url: &str,
    headers: &[String],
    form: Option<&[(&str, &str)]>,
) -> Reply {
    let mut sock = TcpStream::connect(address).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let body = form
        .map(|fields| {
            let pairs: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            pairs.join("&")
        })
        .unwrap_or_default();
    let mut request =
        format!("{method} {url} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str(&format!(
        "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    sock.write_all(request.as_bytes()).unwrap();
    let mut reply = Vec::new();
    sock.read_to_end(&mut reply).unwrap();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let (head, body) = reply
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no header end in {reply:?}"));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_else(|| panic!("no status line in {reply:?}"))
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_string(),
    }
}

/// A method, an address and the fields of its form.
type WriteRoute = (&'static str, String, Vec<(&'static str, &'static str)>);

/// Every route of the console that changes something.
fn write_routes() -> Vec<WriteRoute> {
    let doc = format!(
        "/db/shop/c/docs/{}",
        secantus_admin::pagination::encode_id(&Bson::Int32(1)).unwrap()
    );
    vec![
        ("POST", "/maintenance/fsync".to_string(), vec![]),
        ("POST", "/maintenance/prune-oplog".to_string(), vec![]),
        ("POST", "/maintenance/prune-ttl".to_string(), vec![]),
        (
            "POST",
            "/maintenance/validate".to_string(),
            vec![("db", "shop"), ("coll", "c")],
        ),
        (
            "POST",
            "/maintenance/compact".to_string(),
            vec![("db", "shop"), ("coll", "c"), ("force", "true")],
        ),
        ("DELETE", "/maintenance/databases/shop".to_string(), vec![]),
        (
            "DELETE",
            "/maintenance/collections/shop/c".to_string(),
            vec![],
        ),
        (
            "POST",
            "/backup/archive".to_string(),
            vec![("output_path", "forged.tar.gz")],
        ),
        (
            "POST",
            "/backup/restore-archive".to_string(),
            vec![
                ("archive_path", "forged.tar.gz"),
                ("target_dir", "forged-dir"),
                ("allow_existing", "true"),
                ("confirm_target", "forged-dir"),
            ],
        ),
        (
            "POST",
            "/backup/base-snapshot".to_string(),
            vec![("archive_dir", "forged-archive")],
        ),
        ("DELETE", "/connections/1".to_string(), vec![]),
        (
            "POST",
            "/profiler?db=shop".to_string(),
            vec![("level", "1")],
        ),
        (
            "POST",
            "/users?db=shop".to_string(),
            vec![("username", "forged"), ("password", "forged-pw-1")],
        ),
        (
            "POST",
            "/users/admin/reader/password".to_string(),
            vec![("password", "forged-pw-2"), ("confirm", "forged-pw-2")],
        ),
        ("POST", "/users/admin/reader/roles".to_string(), vec![]),
        ("DELETE", "/users/admin/root".to_string(), vec![]),
        (
            "POST",
            "/roles?db=shop".to_string(),
            vec![("name", "forged")],
        ),
        (
            "POST",
            "/roles/shop/forged".to_string(),
            vec![("privileges", "[]"), ("roles", "[]")],
        ),
        ("DELETE", "/roles/shop/forged".to_string(), vec![]),
        (
            "POST",
            "/insert".to_string(),
            vec![("db", "shop"), ("coll", "c"), ("docs", "{\"_id\":1}")],
        ),
        (
            "POST",
            "/db/shop/collections".to_string(),
            vec![("name", "made")],
        ),
        (
            "POST",
            "/db/shop/c/collmod".to_string(),
            vec![("changes", "{\"validationLevel\":\"off\"}")],
        ),
        (
            "POST",
            "/db/shop/c/rename".to_string(),
            vec![("target", "renamed")],
        ),
        (
            "POST",
            "/db/shop/c/indexes".to_string(),
            vec![("key", "{\"a\":1}")],
        ),
        ("DELETE", "/db/shop/c/indexes/a_1".to_string(), vec![]),
        ("POST", doc.clone(), vec![("body", "{\"a\":1}")]),
        ("DELETE", doc, vec![]),
    ]
}

#[test]
fn under_auth_a_write_is_the_sessions_users_and_never_the_consoles() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let token_cookie = format!("Cookie: {TOKEN_COOKIE}={token}");
    let token_header = format!("X-Admin-Token: {token}");

    // The token and no session: the login, whatever the route. The
    // console has no privileges of its own to write with.
    for (method, url, fields) in write_routes() {
        let reply = send(
            address,
            method,
            &url,
            &[token_cookie.clone(), token_header.clone()],
            Some(&fields),
        );
        assert_eq!(reply.status, 303, "{method} {url}: {}", reply.body);
        assert_eq!(reply.header("location"), Some("/login"), "{method} {url}");
        assert_eq!(reply.body, "", "{method} {url}");
        // And without the token, nothing at all.
        let closed = send(address, method, &url, &[], Some(&fields));
        assert_eq!(closed.status, 401, "{method} {url}");
    }

    let reader = format!("Cookie: {}", log_in(address, &token, "reader", "reader-pw"));
    for (method, url, fields) in write_routes() {
        // A session's cookies alone, as another site's form would send
        // them: refused by the console, before the server is asked.
        let forged = send(
            address,
            method,
            &url,
            std::slice::from_ref(&reader),
            Some(&fields),
        );
        assert_eq!(forged.status, 403, "{method} {url}: {}", forged.body);
        assert!(
            forged.body.contains("This request was refused"),
            "{method} {url}: {}",
            forged.body
        );

        // From the console's own page, as `reader`, who may read `shop`:
        // the server's access control refuses the command, and the page
        // says so with a 403.
        let own = send(
            address,
            method,
            &url,
            &[reader.clone(), token_header.clone()],
            Some(&fields),
        );
        if method == "POST" && url.contains("/docs/") {
            // An edit reads the document first, which a reader may do, and
            // this store holds none: nothing to replace, and no upsert.
            assert_eq!(own.status, 409, "{}", own.body);
            assert!(own.body.contains("Document no longer exists."));
            continue;
        }
        assert_eq!(own.status, 403, "{method} {url}: {}", own.body);
        assert!(
            own.body.contains("not authorized on "),
            "{method} {url}: {}",
            own.body
        );
        assert!(!own.body.contains("This request was refused"), "{url}");
        // A password that went with the request is in no reply to it,
        // whatever the server quoted in its refusal.
        assert!(
            !own.body.contains("forged-pw"),
            "{method} {url}: {}",
            own.body
        );
        assert_eq!(own.header("location"), None, "{method} {url}");
        assert_eq!(own.header("hx-trigger"), None, "{method} {url}");
        assert_eq!(own.header("hx-refresh"), None, "{method} {url}");
        assert_eq!(own.header("hx-redirect"), None, "{method} {url}");
    }

    // The same as `root`: the command reaches the storage.
    let root = format!("Cookie: {}", log_in(address, &token, "root", "root-pw"));
    let (method, url, fields) = write_routes().pop().unwrap();
    let deleted = send(address, method, &url, &[root, token_header], Some(&fields));
    assert_eq!(deleted.status, 200, "{}", deleted.body);
    assert_eq!(deleted.header("hx-trigger"), Some("doc-deleted"));
    server.stop();
}

/// The result documents on a query page, as text.
fn results(body: &str) -> Vec<String> {
    body.split("<pre class=\"doc-body\">")
        .skip(1)
        .map(|rest| rest.split("</pre>").next().unwrap().replace("&quot;", "\""))
        .collect()
}

#[test]
fn under_auth_a_query_runs_as_the_sessions_user_and_its_history_is_that_users() {
    let (mut server, storage) = start_keeping(true);
    let (console, address, token) = console_under_auth(&server);
    let token_cookie = format!("Cookie: {TOKEN_COOKIE}={token}");
    let token_header = format!("X-Admin-Token: {token}");
    let queries: [(&str, Vec<(&str, &str)>); 3] = [
        ("/query/find", vec![("db", "shop"), ("coll", "c")]),
        (
            "/query/aggregate",
            vec![("db", "shop"), ("coll", "c"), ("pipeline", "[]")],
        ),
        (
            "/query/runCommand",
            vec![("db", "admin"), ("command", "{\"connectionStatus\":1}")],
        ),
    ];

    // The token and no session: the login. Nothing runs as the console.
    for (url, fields) in &queries {
        let reply = send(
            address,
            "POST",
            url,
            &[token_cookie.clone(), token_header.clone()],
            Some(fields),
        );
        assert_eq!(reply.status, 303, "{url}: {}", reply.body);
        assert_eq!(reply.header("location"), Some("/login"), "{url}");
        assert_eq!(send(address, "POST", url, &[], Some(fields)).status, 401);
    }
    for url in [
        "/query",
        "/query/history/x",
        "/db/shop/c/indexes",
        "/db/shop/c/explain",
    ] {
        let reply = send(
            address,
            "GET",
            url,
            std::slice::from_ref(&token_cookie),
            None,
        );
        assert_eq!(reply.status, 303, "{url}");
    }

    let reader = format!("Cookie: {}", log_in(address, &token, "reader", "reader-pw"));
    let as_reader = [reader.clone(), token_header.clone()];
    for (url, fields) in &queries {
        // A session's cookies alone: refused before the server is asked.
        let forged = send(
            address,
            "POST",
            url,
            std::slice::from_ref(&reader),
            Some(fields),
        );
        assert_eq!(forged.status, 403, "{url}");
        assert!(forged.body.contains("This request was refused"), "{url}");
        // From the console's page: run, as `reader`.
        let own = send(address, "POST", url, &as_reader, Some(fields));
        assert_eq!(own.status, 200, "{url}: {}", own.body);
    }
    // Whose command it was, in the server's own words.
    let (url, fields) = &queries[2];
    let status = send(address, "POST", url, &as_reader, Some(fields));
    let reply = results(&status.body).join("\n");
    assert!(reply.contains("\"user\": \"reader\""), "{reply}");
    assert!(!reply.contains("\"user\": \"root\""), "{reply}");

    // What `reader` may not read or run is the server's refusal, a 403.
    for (url, fields, said) in [
        (
            "/query/find",
            vec![("db", "hr"), ("coll", "c")],
            "not authorized on hr",
        ),
        (
            "/query/aggregate",
            vec![("db", "hr"), ("coll", "c"), ("pipeline", "[]")],
            "not authorized on hr",
        ),
        (
            "/query/runCommand",
            vec![
                ("db", "admin"),
                (
                    "command",
                    "{\"createUser\":\"eve\",\"pwd\":\"eve-pw\",\"roles\":[]}",
                ),
            ],
            "not authorized on admin",
        ),
        (
            "/query/runCommand",
            vec![("db", "admin"), ("command", "{\"shutdown\":1}")],
            "",
        ),
    ] {
        let refused = send(address, "POST", url, &as_reader, Some(&fields));
        assert!(
            refused.status == 403 || (said.is_empty() && refused.status == 400),
            "{url} {fields:?}: {} {}",
            refused.status,
            refused.body
        );
        assert!(refused.body.contains(said), "{url}: {}", refused.body);
        assert!(refused.body.contains("<div class=\"error\">"), "{url}");
    }
    let pages = [
        ("/db/shop/c/indexes", 200),
        ("/db/shop/c/explain", 200),
        ("/db/hr/c/indexes", 403),
        ("/db/hr/c/explain", 403),
    ];
    for (url, status) in pages {
        let page = send(address, "GET", url, std::slice::from_ref(&reader), None);
        assert_eq!(page.status, status, "{url}: {}", page.body);
        if status == 403 {
            assert!(page.body.contains("not authorized on hr"), "{url}");
        }
    }

    // `root` creates a user from the runCommand box.
    let root = format!("Cookie: {}", log_in(address, &token, "root", "root-pw"));
    let as_root = [root.clone(), token_header.clone()];
    let made = send(
        address,
        "POST",
        "/query/runCommand",
        &as_root,
        Some(&[
            ("db", "admin"),
            (
                "command",
                "{\"createUser\":\"ann\",\"pwd\":\"ann-secret-pw\",\"roles\":[]}",
            ),
        ]),
    );
    assert_eq!(made.status, 200, "{}", made.body);
    let mut wire = Wire::connect(server.address());
    wire.log_in("ann", "ann-secret-pw");

    // The history is the console's own, in its files: nothing of it is
    // written to the server, and nothing the server was asked to store
    // holds what a page was sent.
    for (db, coll, doc) in storage.inserted.lock().unwrap().iter() {
        let text = doc.to_string();
        assert!(!text.contains("connectionStatus"), "{db}.{coll}: {text}");
        assert!(!text.contains("ann-secret-pw"), "{db}.{coll}: {text}");
        assert!(!doc.contains_key("payload"), "{db}.{coll}: {text}");
        assert_ne!(coll, "secantus.adminQueryHistory", "{db}: {text}");
    }
    // One folder for the server, one file in it for each user who ran
    // something, and no password or token in any of them.
    let folders: Vec<PathBuf> = std::fs::read_dir(&console.history)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(folders.len(), 1, "{folders:?}");
    assert_eq!(
        folders[0].file_name().unwrap().to_string_lossy(),
        format!("127.0.0.1_{}", server.address().port())
    );
    let mut kept = BTreeMap::new();
    for file in std::fs::read_dir(&folders[0]).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        for secret in [
            "ann-secret-pw",
            "eve-pw",
            token.as_str(),
            "reader-pw",
            "root-pw",
        ] {
            assert!(!text.contains(secret), "{secret} kept in {text}");
        }
        let owner = text
            .split("\"owner\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_else(|| panic!("{text}"))
            .to_string();
        // Newest first in the file; oldest first here.
        let mut kinds: Vec<String> = text
            .split("\"kind\":\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap().to_string())
            .collect();
        kinds.reverse();
        kept.insert(owner, (kinds, text));
    }
    let kinds = |owner: &str| kept.get(owner).map(|(kinds, _)| kinds.clone());
    assert_eq!(
        kept.keys().collect::<Vec<_>>(),
        ["reader@admin", "root@admin"]
    );
    assert_eq!(
        kinds("reader@admin").unwrap(),
        ["find", "aggregate", "runCommand", "runCommand"]
    );
    assert_eq!(kinds("root@admin").unwrap(), ["runCommand"]);
    let created = &kept["root@admin"].1;
    assert!(created.contains("createUser"), "{created}");
    assert!(created.contains("<redacted>"), "{created}");
    server.stop();
}

/// Make the next `dbStats` take `millis` before it is answered: the
/// server's own `failCommand` fail point, set over the wire.
fn slow_the_next_db_stats(wire: &mut Wire, millis: i32) {
    let set = wire.command(doc! {
        "configureFailPoint": "failCommand",
        "mode": {"times": 1},
        "data": {"failCommands": ["dbStats"], "blockConnection": true, "blockTimeMS": millis},
        "$db": "admin",
    });
    assert_eq!(set.get_f64("ok"), Ok(1.0), "{set}");
}

const SLOW_MILLIS: i32 = 3000;

/// A `dbStats` from the runCommand box, on its own thread: the reply and
/// how long it took.
fn slow_command(
    address: SocketAddr,
    headers: Vec<String>,
) -> std::thread::JoinHandle<(Reply, Duration)> {
    let handle = std::thread::spawn(move || {
        let began = std::time::Instant::now();
        let reply = send(
            address,
            "POST",
            "/query/runCommand",
            &headers,
            Some(&[("db", "shop"), ("command", "{\"dbStats\":1}")]),
        );
        (reply, began.elapsed())
    });
    // Time for the request to reach the server and start waiting.
    std::thread::sleep(Duration::from_millis(500));
    handle
}

fn assert_it_was_slow(slow: std::thread::JoinHandle<(Reply, Duration)>) {
    assert!(!slow.is_finished(), "the slow command was not slow");
    let (reply, took) = slow.join().unwrap();
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(results(&reply.body).join("").contains("\"db\": \"shop\""));
    assert!(
        took >= Duration::from_millis(SLOW_MILLIS as u64 - 200),
        "{took:?}"
    );
}

#[test]
fn under_auth_a_command_that_takes_long_holds_up_only_its_own_session() {
    let (mut server, _) = start_configured(true, true);
    let (_console, address, token) = console_under_auth(&server);
    let token_header = format!("X-Admin-Token: {token}");
    let root = format!("Cookie: {}", log_in(address, &token, "root", "root-pw"));
    let reader = format!("Cookie: {}", log_in(address, &token, "reader", "reader-pw"));
    let mut wire = Wire::connect(server.address());
    wire.log_in("root", "root-pw");
    slow_the_next_db_stats(&mut wire, SLOW_MILLIS);

    let slow = slow_command(address, vec![root.clone(), token_header.clone()]);
    // Another session's pages and queries are answered meanwhile ...
    let began = std::time::Instant::now();
    for url in ["/db", "/db/shop", "/query", "/db/shop/c/indexes"] {
        let page = send(address, "GET", url, std::slice::from_ref(&reader), None);
        assert_eq!(page.status, 200, "{url}: {}", page.body);
    }
    let found = send(
        address,
        "POST",
        "/query/find",
        &[reader.clone(), token_header.clone()],
        Some(&[("db", "shop"), ("coll", "c")]),
    );
    assert_eq!(found.status, 200, "{}", found.body);
    // ... and so are the open pages and a wire client.
    assert_eq!(http_get(address, "/healthz").0, 200);
    let pong = wire.command(doc! {"ping": 1, "$db": "admin"});
    assert_eq!(pong.get_f64("ok"), Ok(1.0));
    assert!(
        began.elapsed() < Duration::from_millis(SLOW_MILLIS as u64 - 500),
        "the other session waited: {:?}",
        began.elapsed()
    );
    assert_it_was_slow(slow);
    server.stop();
}

#[test]
fn without_auth_a_command_that_takes_long_does_not_hold_up_the_pages() {
    let (mut server, _) = start_configured(false, true);
    let console = start_console(&server);
    let token = console.url().rsplit("?t=").next().unwrap().to_string();
    let address = console.address();
    let cookie = format!("Cookie: {TOKEN_COOKIE}={token}");
    let token_header = format!("X-Admin-Token: {token}");
    let mut wire = Wire::connect(server.address());
    slow_the_next_db_stats(&mut wire, SLOW_MILLIS);

    let slow = slow_command(address, vec![cookie.clone(), token_header.clone()]);
    // Every page shares one connection here, and the command is not on it.
    let began = std::time::Instant::now();
    for url in [
        "/db",
        "/db/shop",
        "/query",
        "/db/shop/c/indexes",
        "/healthz",
    ] {
        let page = send(address, "GET", url, std::slice::from_ref(&cookie), None);
        assert_eq!(page.status, 200, "{url}: {}", page.body);
    }
    let found = send(
        address,
        "POST",
        "/query/find",
        &[cookie.clone(), token_header.clone()],
        Some(&[("db", "shop"), ("coll", "c")]),
    );
    assert_eq!(found.status, 200, "{}", found.body);
    assert!(
        began.elapsed() < Duration::from_millis(SLOW_MILLIS as u64 - 500),
        "the pages waited: {:?}",
        began.elapsed()
    );
    assert_it_was_slow(slow);
    server.stop();
}

// ------------------------------------------------------------ live feeds --

/// Ask for the feed at `url`; the connection, and what was read so far (the
/// reply's head at least).
fn open_feed(address: SocketAddr, url: &str, cookies: &str) -> (TcpStream, String) {
    let mut sock = TcpStream::connect(address).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let cookie = if cookies.is_empty() {
        String::new()
    } else {
        format!("Cookie: {cookies}\r\n")
    };
    sock.write_all(format!("GET {url} HTTP/1.1\r\nHost: {address}\r\n{cookie}\r\n").as_bytes())
        .unwrap();
    let mut read = String::new();
    assert!(read_on(&mut sock, &mut read, "\r\n\r\n"), "{read:?}");
    (sock, read)
}

/// Read from `sock` into `read` until it holds `needle`; `false` if the
/// server closed the connection first.
fn read_on(sock: &mut TcpStream, read: &mut String, needle: &str) -> bool {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    let mut chunk = [0u8; 4096];
    while !read.contains(needle) {
        assert!(
            std::time::Instant::now() < until,
            "no {needle:?} within 10 s in {read:?}"
        );
        match sock.read(&mut chunk) {
            Ok(0) => return false,
            Ok(n) => read.push_str(&String::from_utf8_lossy(&chunk[..n])),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return false,
        }
    }
    true
}

/// The one event a feed that is refused sends before it closes: its name
/// and its data (JSON, as text).
fn only_event(address: SocketAddr, url: &str, cookies: &str) -> (String, String) {
    let (mut sock, mut read) = open_feed(address, url, cookies);
    assert!(read.starts_with("HTTP/1.1 200 OK\r\n"), "{url}: {read}");
    assert!(
        !read_on(&mut sock, &mut read, "never sent"),
        "{url}: the feed went on"
    );
    let body = read.split_once("\r\n\r\n").unwrap().1;
    let events: Vec<&str> = body
        .split("\n\n")
        .filter(|part| part.starts_with("event: "))
        .collect();
    assert_eq!(events.len(), 1, "{url}: {body:?}");
    let (name, data) = events[0]
        .strip_prefix("event: ")
        .unwrap()
        .split_once("\ndata: ")
        .unwrap();
    (name.to_string(), data.to_string())
}

/// How many cursors the server holds open, asked by `root` over the wire.
fn open_cursors(server: &RunningServer) -> i64 {
    let mut wire = Wire::connect(server.address());
    wire.log_in("root", "root-pw");
    let status = wire.command(doc! {"serverStatus": 1, "$db": "admin"});
    let open = status
        .get_document("metrics")
        .and_then(|metrics| metrics.get_document("cursor"))
        .and_then(|cursor| cursor.get_document("open"))
        .unwrap_or_else(|_| panic!("no metrics.cursor.open in {status}"));
    match open.get("total") {
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Int32(n)) => i64::from(*n),
        other => panic!("metrics.cursor.open.total is {other:?}"),
    }
}

#[test]
fn under_auth_a_feed_needs_a_session_and_shows_what_its_user_may_see() {
    let (mut server, _) = start_named(true, false, Some("secantus"));
    let (_console, address, token) = console_under_auth(&server);
    let token_only = format!("{TOKEN_COOKIE}={token}");
    // No token: nothing. The token alone: the login, and no feed.
    for url in ["/events/metrics", "/events/changes/coll?db=shop&coll=c"] {
        assert_eq!(http(address, url, "", None).status, 401, "{url}");
        let reply = http(address, url, &token_only, None);
        assert_eq!(reply.status, 303, "{url}");
        assert_eq!(reply.header("location"), Some("/login"), "{url}");
        assert_eq!(reply.body, "", "{url}");
    }
    assert_eq!(open_cursors(&server), 0);

    // `reader` may read `shop`, and that is all the server lets its feeds
    // see: the refusals are the server's own access control's, in its words.
    let reader = log_in(address, &token, "reader", "reader-pw");
    for (url, refused) in [
        ("/events/changes/coll?db=hr&coll=c", "not authorized on hr"),
        ("/events/changes/db?db=hr", "not authorized on hr"),
        ("/events/changes/cluster", "not authorized on admin"),
        ("/events/metrics", "not authorized on admin"),
    ] {
        let (name, data) = only_event(address, url, &reader);
        assert_eq!(name, "failed", "{url}: {data}");
        assert!(
            data.starts_with(&format!("{{\"message\":\"{refused}")),
            "{url}: {data}"
        );
    }
    assert_eq!(open_cursors(&server), 0);
    let (mut shop, mut read) = open_feed(address, "/events/changes/coll?db=shop&coll=c", &reader);
    assert!(
        read_on(&mut shop, &mut read, "event: watching\n"),
        "reader's own database: {read}"
    );
    assert_eq!(open_cursors(&server), 1);
    drop(shop);

    // `root` is shown the server's figures, and may watch all of it.
    let root = log_in(address, &token, "root", "root-pw");
    let (mut figures, mut read) = open_feed(address, "/events/metrics", &root);
    assert!(
        read.contains("\r\nContent-Type: text/event-stream\r\n"),
        "{read}"
    );
    assert!(read_on(&mut figures, &mut read, "event: tick\ndata: {"));
    assert!(read_on(&mut figures, &mut read, "}\n\n"));
    let sample = read.split("event: tick\ndata: ").nth(1).unwrap();
    for figure in [
        "\"uptime\":",
        "\"connections\":{\"current\":",
        "\"opcounters\":{\"insert\":",
        "\"delta\":{\"insert\":0,",
        "\"requests\":",
    ] {
        assert!(sample.contains(figure), "no {figure} in {sample}");
    }
    let (mut all, mut read) = open_feed(address, "/events/changes/cluster", &root);
    assert!(read_on(&mut all, &mut read, "event: watching\n"), "{read}");

    // A feed waits on a connection of its own: the session's pages are
    // answered at once while it does.
    let began = std::time::Instant::now();
    for _ in 0..5 {
        assert_eq!(http(address, "/db", &root, None).status, 200);
    }
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );

    // Logged out, the session's feeds end: each says so and is closed, and
    // the server holds no cursor of theirs.
    let out = http(address, "/logout", &root, Some(&[("admin_token", &token)]));
    assert_eq!(out.status, 303);
    let began = std::time::Instant::now();
    for (sock, read) in [(&mut all, &mut read), (&mut figures, &mut String::new())] {
        assert!(
            read_on(
                sock,
                read,
                "event: ended\ndata: {\"reason\":\"The session ended."
            ),
            "{read}"
        );
        assert!(!read_on(sock, read, "never sent"), "the feed went on");
    }
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    // (The reader's stream was left by its client, and its cursor killed.)
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while open_cursors(&server) != 0 {
        assert!(
            std::time::Instant::now() < until,
            "{} cursor(s) left open",
            open_cursors(&server)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The cookie that was logged out opens no feed.
    assert_eq!(http(address, "/events/metrics", &root, None).status, 303);

    // A feed left open does not keep the console from stopping.
    let (mut left, mut read) = open_feed(address, "/events/changes/coll?db=shop&coll=c", &reader);
    assert!(read_on(&mut left, &mut read, "event: watching\n"), "{read}");
    let began = std::time::Instant::now();
    server.stop();
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "stop took {:?}",
        began.elapsed()
    );
    assert!(!read_on(&mut left, &mut read, "never sent"));
}

/// The pages of what the server is doing, and of its users and roles.
const OPERATIONS_AND_USERS: [&str; 7] = [
    "/connections",
    "/cursors",
    "/logs",
    "/oplog",
    "/profiler",
    "/users",
    "/roles",
];

#[test]
fn under_auth_the_operations_and_users_pages_are_their_users_own() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);

    // The token and no session: the login. The console cannot run
    // `currentOp` or `usersInfo` for anyone: it has no privileges.
    for page in OPERATIONS_AND_USERS {
        let reply = http(address, page, &format!("{TOKEN_COOKIE}={token}"), None);
        assert_eq!(reply.status, 303, "{page}: {}", reply.body);
        assert_eq!(reply.header("location"), Some("/login"), "{page}");
        assert_eq!(reply.body, "", "{page}");
    }

    // `reader` reads `shop`: each of these is the server's refusal, on the
    // page, and a page that was refused does not ask again by itself.
    let reader = log_in(address, &token, "reader", "reader-pw");
    for page in OPERATIONS_AND_USERS {
        let reply = http(address, page, &reader, None);
        assert_eq!(reply.status, 403, "{page}: {}", reply.body);
        assert!(
            reply
                .body
                .contains("<div class=\"error\">not authorized on "),
            "{page}: {}",
            reply.body
        );
        assert!(reply.body.contains(r#"<aside class="sidebar">"#), "{page}");
        assert!(reply.body.contains("reader@admin"), "{page}");
        assert!(!reply.body.contains("hx-trigger=\"every"), "{page}");
    }
    // The profiler of the database it reads is not its to see either.
    let profiler = http(address, "/profiler?db=shop", &reader, None);
    assert_eq!(profiler.status, 403, "{}", profiler.body);

    // `root` sees each of them, as root.
    let root = log_in(address, &token, "root", "root-pw");
    for page in OPERATIONS_AND_USERS {
        let reply = http(address, page, &root, None);
        assert_eq!(reply.status, 200, "{page}: {}", reply.body);
        assert!(reply.body.contains("root@admin"), "{page}");
        assert!(
            !reply.body.contains("not authorized"),
            "{page}: {}",
            reply.body
        );
    }
    // What is running includes the command that asked, on one of the
    // console's own connections: it is listed, as its user's, and marked.
    let connections = http(address, "/connections", &root, None).body;
    assert!(
        connections.contains("title=\"One of the admin console's own connections\""),
        "{connections}"
    );
    assert!(
        connections.contains("<code>currentOp</code>"),
        "{connections}"
    );
    assert!(
        connections.contains("<code>root@admin</code>"),
        "{connections}"
    );
    // A wire client's operations are not marked, whatever else they are.
    let mut wire = Wire::connect(server.address());
    wire.log_in("root", "root-pw");
    let inprog = wire.command(doc! {"currentOp": 1, "$all": true, "$db": "admin"});
    let listed: Vec<&Document> = inprog
        .get_array("inprog")
        .unwrap()
        .iter()
        .filter_map(Bson::as_document)
        .collect();
    let own: Vec<&&Document> = listed
        .iter()
        .filter(|row| row.get_bool("active") == Ok(true))
        .collect();
    assert_eq!(own.len(), 1, "{inprog}");
    assert!(own[0].get_str("client").is_ok(), "{inprog}");
    assert_ne!(own[0].get_str("appName"), Ok(secantus_admin::APP_NAME));
    // `$all` lists the connections that are running nothing as well: the
    // console's own are among them, named as the console's, with no
    // operation and no user (mongod's idle row has neither).
    let idle: Vec<&&Document> = listed
        .iter()
        .filter(|row| row.get_bool("active") == Ok(false))
        .collect();
    assert!(
        idle.iter()
            .any(|row| row.get_str("appName") == Ok(secantus_admin::APP_NAME)),
        "{inprog}"
    );
    for row in &idle {
        assert!(row.get("opid").is_none(), "{inprog}");
        assert!(row.get("effectiveUsers").is_none(), "{inprog}");
    }

    // The users, with their roles, as `usersInfo` lists them to root.
    let users = http(address, "/users", &root, None).body;
    for shown in [
        "<code>root</code>",
        "<code>reader</code>",
        "<span class=\"badge\">root@admin</span>",
        "<span class=\"badge\">read@shop</span>",
    ] {
        assert!(users.contains(shown), "{shown}: {users}");
    }
    // Access control is on, and the page does not say it is off.
    assert!(!users.contains("auth-off"), "{users}");
    // The roles of a database, built in, with what each allows.
    let roles = http(address, "/roles?db=shop", &root, None).body;
    assert!(roles.contains("<code>readWrite</code>"), "{roles}");
    assert!(
        roles.contains("<code class=\"action-pill\">find</code>"),
        "{roles}"
    );
    assert_a_wire_client_is_refused(&server);
    server.stop();
}

#[test]
fn under_auth_a_user_who_loses_its_place_gets_the_login_or_a_403() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let token_header = format!("X-Admin-Token: {token}");
    let mut wire = Wire::connect(server.address());
    wire.log_in("root", "root-pw");
    let made = wire.command(doc! {
        "createUser": "boss", "pwd": "boss-pw",
        "roles": [{"role": "root", "db": "admin"}], "$db": "admin",
    });
    assert_eq!(made.get_f64("ok"), Ok(1.0), "{made}");

    // `boss` takes every role from itself: the server does it, and the
    // session's next page is the server's refusal, whole.
    let boss = log_in(address, &token, "boss", "boss-pw");
    assert_eq!(http(address, "/users", &boss, None).status, 200);
    let demoted = send(
        address,
        "POST",
        "/users/admin/boss/roles",
        &[format!("Cookie: {boss}"), token_header.clone()],
        Some(&[]),
    );
    assert_eq!(demoted.status, 200, "{}", demoted.body);
    assert_eq!(demoted.header("hx-redirect"), Some("/users?db=admin"));
    let after = http(address, "/users", &boss, None);
    assert_eq!(after.status, 403, "{}", after.body);
    assert!(
        after
            .body
            .contains("not authorized on admin to execute command"),
        "{}",
        after.body
    );
    assert!(after.body.contains(r#"<aside class="sidebar">"#));
    assert!(after.body.contains("boss@admin"));

    // `reader` is dropped by `root` while logged in: its next page is a
    // refusal too, not a broken page and not another user's data.
    let reader = log_in(address, &token, "reader", "reader-pw");
    assert_eq!(http(address, "/db/shop", &reader, None).status, 200);
    let root = log_in(address, &token, "root", "root-pw");
    let dropped = send(
        address,
        "DELETE",
        "/users/admin/reader",
        &[format!("Cookie: {root}"), token_header.clone()],
        None,
    );
    assert_eq!(dropped.status, 200, "{}", dropped.body);
    assert_eq!(dropped.header("hx-redirect"), Some("/users?db=admin"));
    let after = http(address, "/db/shop", &reader, None);
    assert_eq!(after.status, 403, "{}", after.body);
    assert!(after.body.contains(r#"<aside class="sidebar">"#));
    assert!(
        !after.body.contains("<td><a href=\"/db/shop/c\""),
        "{}",
        after.body
    );

    // `root` drops itself: the server allows it, the session is over, and
    // the browser is sent to the login.
    let own = http(address, "/users/admin/root/drop-confirm", &root, None);
    assert!(
        own.body.contains("the user you are logged in as"),
        "{}",
        own.body
    );
    let dropped = send(
        address,
        "DELETE",
        "/users/admin/root",
        &[format!("Cookie: {root}"), token_header.clone()],
        None,
    );
    assert_eq!(dropped.status, 200, "{}", dropped.body);
    assert_eq!(dropped.header("hx-redirect"), Some("/login"));
    assert_eq!(dropped.cookie(SESSION_COOKIE).as_deref(), Some(""));
    assert_eq!(dropped.body, "");
    for page in ["/", "/users", "/db"] {
        let next = http(address, page, &root, None);
        assert_eq!(next.status, 303, "{page}: {}", next.body);
        assert_eq!(next.header("location"), Some("/login"), "{page}");
    }
    // The user is gone from the server: its password opens nothing.
    let again = http(
        address,
        "/login",
        &format!("{TOKEN_COOKIE}={token}"),
        Some(&[
            ("admin_token", &token),
            ("user", "root"),
            ("password", "root-pw"),
            ("db", "admin"),
        ]),
    );
    assert_eq!(again.status, 401, "{}", again.body);
    server.stop();
}

#[test]
fn under_auth_maintenance_and_backup_are_the_users_own_commands() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let token_cookie = format!("{TOKEN_COOKIE}={token}");
    let token_header = format!("X-Admin-Token: {token}");
    // No session: the login, and nothing about the server.
    for url in ["/maintenance", "/backup"] {
        let reply = http(address, url, &token_cookie, None);
        assert_eq!(reply.status, 303, "{url}");
        assert_eq!(reply.header("location"), Some("/login"), "{url}");
    }
    let reader = log_in(address, &token, "reader", "reader-pw");
    // The pages are shown to anyone logged in: the maintenance page lists
    // the databases the server lists for this user, and the backup page
    // asks the server nothing.
    let page = http(address, "/maintenance", &reader, None);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page
        .body
        .contains("/maintenance/databases/shop/drop-confirm"));
    assert!(!page.body.contains("/maintenance/databases/hr/"));
    let page = http(address, "/backup", &reader, None);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("(<code>reader@admin</code>)"));

    // What `reader` may not run is the server's refusal, on the page, with
    // a 403: the path it quotes is text, and stays in its field.
    let cookie = format!("Cookie: {reader}");
    let refused = send(
        address,
        "POST",
        "/backup/archive",
        &[cookie.clone(), token_header.clone()],
        Some(&[("output_path", "%3Cb%3Ex%3C%2Fb%3E%22%27.tar.gz")]),
    );
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(
        refused.body.contains(
            "<div class=\"error\">not authorized on admin to execute command { \
             secantusAdmin.backupArchive: 1, outputPath: &quot;&lt;b&gt;x&lt;&#x2f;b&gt;"
        ),
        "{}",
        refused.body
    );
    assert!(!refused.body.contains("<b>x"), "{}", refused.body);
    assert!(refused
        .body
        .contains("value=\"&lt;b&gt;x&lt;&#x2f;b&gt;&quot;&#x27;.tar.gz\""));
    let refused = send(
        address,
        "POST",
        "/maintenance/validate",
        &[cookie.clone(), token_header.clone()],
        Some(&[("db", "shop"), ("coll", "c")]),
    );
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(
        refused.body.contains(
            "<div class=\"error\">not authorized on shop to execute command { validate: "
        ),
        "{}",
        refused.body
    );
    // A drop from the modal: the refusal in the modal, and the browser is
    // sent nowhere.
    let refused = send(
        address,
        "DELETE",
        "/maintenance/collections/shop/c",
        &[cookie, token_header.clone(), "HX-Request: true".to_string()],
        None,
    );
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert_eq!(refused.header("hx-retarget"), Some("#modal"));
    assert_eq!(refused.header("hx-redirect"), None);
    assert!(refused
        .body
        .contains("not authorized on shop to execute command { drop: "));

    // `root` may: the command is run, as root.
    let root = format!("Cookie: {}", log_in(address, &token, "root", "root-pw"));
    let dropped = send(
        address,
        "DELETE",
        "/maintenance/collections/shop/c",
        &[
            root.clone(),
            token_header.clone(),
            "HX-Request: true".to_string(),
        ],
        None,
    );
    assert_eq!(dropped.status, 200, "{}", dropped.body);
    assert_eq!(dropped.body, "");
    assert_eq!(dropped.header("hx-refresh"), None);
    let sent_to = dropped.header("hx-redirect").expect("an HX-Redirect");
    assert!(sent_to.starts_with("/maintenance?notice="), "{sent_to}");
    let fsync = send(
        address,
        "POST",
        "/maintenance/fsync",
        &[root, token_header],
        Some(&[("admin_token", &token)]),
    );
    assert_eq!(fsync.status, 303, "{}", fsync.body);
    assert_eq!(
        fsync.header("location"),
        Some("/maintenance?notice=Checkpoint%20taken%3A%20fsync%20answered%20numFiles%201.")
    );
    server.stop();
}

#[test]
fn under_auth_the_schema_and_geo_pages_are_reads_of_the_sessions_user() {
    let mut server = start(true);
    let (_console, address, token) = console_under_auth(&server);
    let pages = [
        "/db/shop/c/schema",
        "/db/shop/c/geo",
        "/db/hr/c/schema",
        "/db/hr/c/geo",
    ];
    // The token and no session: the login. The console samples nothing
    // for anyone: it has no privileges.
    for page in pages {
        let reply = http(address, page, &format!("{TOKEN_COOKIE}={token}"), None);
        assert_eq!(reply.status, 303, "{page}: {}", reply.body);
        assert_eq!(reply.header("location"), Some("/login"), "{page}");
        assert_eq!(reply.body, "", "{page}");
    }
    // `reader` reads `shop`: its pages are served. Not `hr`: the server's
    // refusal of the page's own command, on the page, with a 403.
    let reader = log_in(address, &token, "reader", "reader-pw");
    for page in &pages[..2] {
        let reply = http(address, page, &reader, None);
        assert_eq!(reply.status, 200, "{page}: {}", reply.body);
        assert!(reply.body.contains("reader@admin"), "{page}");
        assert!(!reply.body.contains("<div class=\"error\">"), "{page}");
    }
    for (page, command) in [(pages[2], "aggregate"), (pages[3], "listIndexes")] {
        let reply = http(address, page, &reader, None);
        assert_eq!(reply.status, 403, "{page}: {}", reply.body);
        assert!(
            reply.body.contains(&format!(
                "<div class=\"error\">not authorized on hr to execute command {{ {command}: &quot;c&quot;"
            )),
            "{page}: {}",
            reply.body
        );
        assert!(reply.body.contains(r#"<aside class="sidebar">"#), "{page}");
        assert!(reply.body.contains("reader@admin"), "{page}");
        assert!(!reply.body.contains("<svg") && !reply.body.contains("id=\"schema-paths\""));
    }
    // `root` reads both.
    let root = log_in(address, &token, "root", "root-pw");
    for page in pages {
        let reply = http(address, page, &root, None);
        assert_eq!(reply.status, 200, "{page}: {}", reply.body);
    }
    server.stop();
}
