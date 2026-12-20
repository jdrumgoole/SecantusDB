//! The admin console as this server serves it (`RunningServer::start_admin`),
//! over a storage that holds users and nothing else, so it runs in the
//! `rust` CI job: that it is off until asked for, that it is behind its
//! token, that it stops with the server, and that on a server with access
//! control it has no privileges of its own. There the token gets the login
//! page; the password is checked by the server's own SCRAM; each session's
//! pages show what its user's roles allow, through the same access control
//! that refuses a wire client; and logging out ends it. The pages
//! themselves are tested in `secantus-admin`, and over a real store in
//! `tests/test_rust_admin_console.py`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bson::{doc, Bson, Document};
use secantus_admin::scram::ScramClient;
use secantus_commands::storage::{RawHint, Storage, StorageError, UpdateOutcome};
use secantus_commands::CursorRegistry;
use secantus_server::{bind, AdminOptions, RunningServer, ServerConfig};
use secantus_wire::{build_op_msg_reply, Header, Op, HEADER_SIZE};

/// A storage of users only: `bind` needs a storage, and a login needs
/// somewhere for `createUser` to have put the user. It names two
/// databases, `hr` and `shop`, each with one empty collection `c`.
#[derive(Default)]
struct UsersOnly {
    users: Mutex<BTreeMap<(String, String), Vec<u8>>>,
}

impl Storage for UsersOnly {
    fn insert(
        &self,
        _db: &str,
        _coll: &str,
        _docs: Vec<Vec<u8>>,
        _ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError> {
        Ok((0, Vec::new()))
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
    let storage: Arc<dyn Storage> = Arc::new(UsersOnly::default());
    let config = ServerConfig {
        replica_set_name: None,
        require_auth,
        db_path: Some("/data/store".to_string()),
        ..ServerConfig::default()
    };
    bind(
        "127.0.0.1:0",
        config,
        storage,
        Arc::new(CursorRegistry::new()),
    )
    .unwrap()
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
fn there_is_no_console_until_one_is_started() {
    let mut server = start(false);
    assert_eq!(server.admin_url(), None);
    assert_eq!(server.admin_address(), None);
    server.stop();
}

#[test]
fn the_console_is_served_behind_its_token_and_stops_with_the_server() {
    let mut server = start(false);
    let url = server.start_admin(&AdminOptions::default()).unwrap();
    let address = server.admin_address().unwrap();
    assert!(address.ip().is_loopback(), "{address}");
    assert_ne!(address, server.address(), "a port of its own");
    assert_eq!(server.admin_url().as_deref(), Some(url.as_str()));
    let token = url
        .strip_prefix(&format!("http://{address}/?t="))
        .unwrap_or_else(|| panic!("{url}"));
    assert_eq!(token.len(), 43, "256 bits from the OS, base64: {token}");

    // A second console is refused, and the first is still the one served.
    assert!(server.start_admin(&AdminOptions::default()).is_err());
    assert_eq!(server.admin_url().as_deref(), Some(url.as_str()));

    let (status, _) = http_get(address, "/");
    assert_eq!(status, 401);
    let (status, _) = http_get(address, "/db");
    assert_eq!(status, 401);
    let (status, reply) = http_get(address, "/healthz");
    assert_eq!(status, 200);
    assert!(
        reply.contains(&format!("\"version\":\"{}\"", secantus_server::VERSION)),
        "{reply}"
    );
    assert!(reply.contains("\"mongo_ok\":true"), "{reply}");

    let (status, reply) = http_get(address, &format!("/?t={token}"));
    assert_eq!(status, 200, "{reply}");
    assert!(reply.contains("<h1>Dashboard</h1>"));
    // The header names the server the console runs in.
    let wire = server.address().to_string();
    assert!(reply.contains(&wire.replace('/', "&#x2f;")), "{reply}");
    let (status, reply) = http_get(address, &format!("/db?t={token}"));
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = http_get(address, &format!("/server?t={token}"));
    assert_eq!(status, 200, "{reply}");
    assert!(reply.contains("&#x2f;data&#x2f;store"), "{reply}");
    assert!(reply.contains("<td>Access control</td>\n        <td><code>off</code></td>"));

    server.stop();
    assert!(
        TcpStream::connect(address).is_err(),
        "the console outlived its server"
    );
    assert_eq!(server.admin_url(), None);
}

const TOKEN_COOKIE: &str = "secantus-admin-token";
const SESSION_COOKIE: &str = "secantus-admin-session";

/// A console on a server with access control and the two users: its
/// address and its token.
fn console_under_auth(server: &mut RunningServer) -> (SocketAddr, String) {
    create_users(server);
    let url = server.start_admin(&AdminOptions::default()).unwrap();
    let token = url.rsplit("?t=").next().unwrap().to_string();
    (server.admin_address().unwrap(), token)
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
    let (address, token) = console_under_auth(&mut server);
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
    let (address, token) = console_under_auth(&mut server);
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
    let (address, token) = console_under_auth(&mut server);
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
    let (address, token) = console_under_auth(&mut server);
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
        ("POST", doc.clone(), vec![("body", "{\"a\":1}")]),
        ("DELETE", doc, vec![]),
    ]
}

#[test]
fn under_auth_a_write_is_the_sessions_users_and_never_the_consoles() {
    let mut server = start(true);
    let (address, token) = console_under_auth(&mut server);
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
        assert_eq!(own.header("location"), None, "{method} {url}");
        assert_eq!(own.header("hx-trigger"), None, "{method} {url}");
    }

    // The same as `root`: the command reaches the storage.
    let root = format!("Cookie: {}", log_in(address, &token, "root", "root-pw"));
    let (method, url, fields) = write_routes().pop().unwrap();
    let deleted = send(address, method, &url, &[root, token_header], Some(&fields));
    assert_eq!(deleted.status, 200, "{}", deleted.body);
    assert_eq!(deleted.header("hx-trigger"), Some("doc-deleted"));
    server.stop();
}
