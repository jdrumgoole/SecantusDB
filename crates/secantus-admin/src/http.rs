//! The HTTP listener, and the request and response values the console is
//! written against.
//!
//! Synchronous, as the rest of the server is: `tiny_http` accepts and
//! parses, and a few worker threads of our own take requests from it and
//! answer them. No async runtime.

use std::io::{self, Read as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use percent_encoding::percent_decode_str;
use zeroize::Zeroize as _;

use crate::app::App;
use crate::backend::Backend;
use crate::gate;

/// One request, as the console sees it: nothing of the socket.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// The method, upper case.
    pub method: String,
    /// The request line's path, exactly as sent: not decoded, not
    /// normalised. The gate and the router both read this one string.
    pub path: String,
    /// The query string's pairs, decoded, in order.
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    /// The body, for a method that has one (a form's fields).
    body: Vec<u8>,
    /// The address the request came from, when the listener knows it.
    pub remote: Option<IpAddr>,
}

/// The method and path only: the query string can carry the token, a
/// header the token or a session, and the body a password.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Request {
    /// A request for `url` (a path, with or without a query string).
    pub fn new(method: &str, url: &str) -> Request {
        let (path, query) = match url.split_once('?') {
            Some((path, query)) => (path, query),
            None => (url, ""),
        };
        Request {
            method: method.to_ascii_uppercase(),
            path: path.to_string(),
            query: parse_query(query),
            headers: Vec::new(),
            body: Vec::new(),
            remote: None,
        }
    }

    /// A `POST` of `form`'s fields to `url`, encoded as a browser's form is.
    pub fn post(url: &str, form: &[(&str, &str)]) -> Request {
        let encode = |s: &str| {
            percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
        };
        let body: Vec<String> = form
            .iter()
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect();
        Request::new("POST", url)
            .with_header("Content-Type", "application/x-www-form-urlencoded")
            .with_body(body.join("&").into_bytes())
    }

    /// The same request with `body`.
    pub fn with_body(mut self, body: Vec<u8>) -> Request {
        self.body = body;
        self
    }

    /// The same request, from `remote`.
    pub fn with_remote(mut self, remote: IpAddr) -> Request {
        self.remote = Some(remote);
        self
    }

    /// The body's fields, when it is a form
    /// (`application/x-www-form-urlencoded`): decoded, in order. Empty for
    /// any other body. The values may be secrets (a password): the caller
    /// owns the copies this returns.
    pub fn form(&self) -> Vec<(String, String)> {
        let is_form = self.header("Content-Type").is_some_and(|t| {
            t.split(';').next().is_some_and(|t| {
                t.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        });
        match std::str::from_utf8(&self.body) {
            Ok(body) if is_form => parse_query(body),
            _ => Vec::new(),
        }
    }

    /// A `GET` for `url`.
    pub fn get(url: &str) -> Request {
        Request::new("GET", url)
    }

    /// The same request with one more header.
    pub fn with_header(mut self, name: &str, value: &str) -> Request {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The first value of the query parameter `name`.
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The first value of the header `name` (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The value of the cookie `name`, from any `Cookie` header.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .flat_map(|(_, v)| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.trim_matches('"').to_string())
    }
}

/// A query string's pairs: `+` is a space, `%XX` a byte, and bytes that are
/// not UTF-8 are replaced, never an error (a page then finds nothing by that
/// value, which is the truth).
fn parse_query(query: &str) -> Vec<(String, String)> {
    let decode = |part: &str| {
        percent_decode_str(&part.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned()
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (decode(k), decode(v)),
            None => (decode(pair), String::new()),
        })
        .collect()
}

/// One reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Response {
        Response {
            status,
            content_type: content_type.to_string(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn html(status: u16, body: String) -> Response {
        Response::new(status, "text/html; charset=utf-8", body)
    }

    pub fn json(status: u16, value: &serde_json::Value) -> Response {
        Response::new(status, "application/json", value.to_string())
    }

    pub fn text(status: u16, body: &str) -> Response {
        Response::new(status, "text/plain; charset=utf-8", body)
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The first value of the header `name` (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The body as text (the pages are UTF-8).
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Where the console listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminOptions {
    /// The address to bind. Loopback unless the operator says otherwise:
    /// the console is plain HTTP.
    pub bind: String,
    /// The port; 0 takes one from the operating system.
    pub port: u16,
}

impl Default for AdminOptions {
    fn default() -> Self {
        AdminOptions {
            bind: "127.0.0.1".to_string(),
            port: 0,
        }
    }
}

/// How many requests are answered at once. The pages are an operator's, not
/// a public site's; a later slice's long-lived feeds get threads of their own.
const WORKERS: usize = 4;

/// How long a worker waits for a request before it looks at the stop flag.
const POLL: Duration = Duration::from_millis(100);

/// A listening console. [`AdminServer::stop`] (or drop) closes the listener
/// and waits for the requests in hand, so that when it returns no thread of
/// the console holds the backend.
pub struct AdminServer {
    address: SocketAddr,
    token: String,
    stop: Arc<AtomicBool>,
    server: Option<Arc<tiny_http::Server>>,
    workers: Vec<JoinHandle<()>>,
}

impl AdminServer {
    /// Bind `options` and serve `backend`'s console behind a token made now.
    pub fn start(options: &AdminOptions, backend: Arc<dyn Backend>) -> io::Result<AdminServer> {
        AdminServer::start_with_token(options, backend, gate::generate_token()?)
    }

    /// [`AdminServer::start`] with the token given, for a test that needs
    /// to know it. A server never calls this: its token is generated.
    pub fn start_with_token(
        options: &AdminOptions,
        backend: Arc<dyn Backend>,
        token: String,
    ) -> io::Result<AdminServer> {
        let app = Arc::new(App::new(token.clone(), backend).map_err(io::Error::other)?);
        let server =
            tiny_http::Server::http((options.bind.as_str(), options.port)).map_err(|e| {
                match e.downcast::<io::Error>() {
                    Ok(io) => *io,
                    Err(other) => io::Error::other(other.to_string()),
                }
            })?;
        let address = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| io::Error::other("the admin console's listener has no IP address"))?;
        let server = Arc::new(server);
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(WORKERS);
        for n in 0..WORKERS {
            let (its_server, its_stop, its_app) = (server.clone(), stop.clone(), app.clone());
            let spawned = thread::Builder::new()
                .name(format!("admin-http-{n}"))
                .spawn(move || worker(&its_server, &its_stop, &its_app));
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(e) => {
                    // The ones already started are stopped, not left behind.
                    stop.store(true, Ordering::SeqCst);
                    for handle in workers {
                        let _ = handle.join();
                    }
                    return Err(e);
                }
            }
        }
        Ok(AdminServer {
            address,
            token,
            stop,
            server: Some(server),
            workers,
        })
    }

    /// The bound address (the port the operating system gave, for port 0).
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The token this launch admits.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The URL that opens the console: the address, and the token as `?t=`.
    pub fn url(&self) -> String {
        format!("http://{}/?t={}", self.address, self.token)
    }

    /// Stop listening and wait for the workers: every request in hand is
    /// answered first, and on return nothing of the console holds the
    /// backend. Safe to call twice.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.workers.drain(..) {
            if handle.join().is_err() {
                log::error!("an admin console worker thread panicked");
            }
        }
        // The last reference. tiny_http closes its listener on a thread of
        // its own, which it wakes here and which this cannot join, so wait
        // for the port to stop answering: on return nothing is listening.
        if self.server.take().is_some() {
            wait_until_closed(self.address);
        }
    }
}

/// How long `stop` waits for the listener to close.
const CLOSE_WAIT: Duration = Duration::from_secs(10);

fn wait_until_closed(address: SocketAddr) {
    // A listener on every address is asked for on loopback.
    let mut probe = address;
    if probe.ip().is_unspecified() {
        probe.set_ip(match probe.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let deadline = Instant::now() + CLOSE_WAIT;
    // A closed port on loopback is refused at once on Unix, and on Windows
    // only after its retries: a listening one answers within the timeout.
    while TcpStream::connect_timeout(&probe, Duration::from_millis(200)).is_ok() {
        if Instant::now() >= deadline {
            log::error!(
                "the admin console's listener on {address} was still open {}s after it was stopped",
                CLOSE_WAIT.as_secs()
            );
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for AdminServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn worker(server: &tiny_http::Server, stop: &AtomicBool, app: &App) {
    while !stop.load(Ordering::SeqCst) {
        let request = match server.recv_timeout(POLL) {
            Ok(Some(request)) => request,
            Ok(None) => continue,
            Err(e) => {
                log::error!("the admin console's listener failed: {e}");
                return;
            }
        };
        answer(request, app);
    }
}

fn answer(mut request: tiny_http::Request, app: &App) {
    let mut ours = Request::new(request.method().as_str(), request.url());
    for header in request.headers() {
        ours.headers.push((
            header.field.as_str().as_str().to_string(),
            header.value.as_str().to_string(),
        ));
    }
    ours.remote = request.remote_addr().map(SocketAddr::ip);
    let mut refused = None;
    if ours.method != "GET" && ours.method != "HEAD" {
        // Decided from the headers and the address, before any of the body
        // is read: only a request with the token is read at length.
        let most = app.most_body(&ours);
        // One byte past the limit is read, to tell a body at it from one over.
        match request
            .as_reader()
            .take(most + 1)
            .read_to_end(&mut ours.body)
        {
            Ok(_) if ours.body.len() as u64 > most => {
                refused = Some(Response::text(413, "request body too large"));
            }
            Ok(_) => {}
            Err(e) => {
                log::debug!("admin console: {}: the body was not read: {e}", ours.path);
                refused = Some(Response::text(400, "the request body could not be read"));
            }
        }
    }
    let reply = match refused {
        Some(reply) => reply,
        None => app.handle(&ours),
    };
    // A form may have carried a password: it is not left in this buffer.
    ours.body.zeroize();
    let mut response = tiny_http::Response::from_data(reply.body).with_status_code(reply.status);
    let headers =
        std::iter::once(("Content-Type".to_string(), reply.content_type)).chain(reply.headers);
    for (name, value) in headers {
        match tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            Ok(header) => response.add_header(header),
            // Ours to get right: a header that cannot be sent is a bug in a
            // handler, said so rather than dropped in silence.
            Err(()) => log::error!("admin console: unsendable response header {name:?}"),
        }
    }
    // The path only: the query string can carry the token.
    if let Err(e) = request.respond(response) {
        log::debug!("admin console: {} was not answered: {e}", ours.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_splits_into_path_and_decoded_query() {
        let r = Request::get("/db/a%20b?filter=%7B%22x%22%3A+1%7D&sort=desc&flag&t=");
        assert_eq!(r.path, "/db/a%20b");
        assert_eq!(r.query("filter"), Some("{\"x\": 1}"));
        assert_eq!(r.query("sort"), Some("desc"));
        assert_eq!(r.query("flag"), Some(""));
        assert_eq!(r.query("t"), Some(""));
        assert_eq!(r.query("missing"), None);
    }

    #[test]
    fn a_form_body_is_decoded_and_any_other_body_is_no_form() {
        let r = Request::post(
            "/login",
            &[("user", "a b&c=d"), ("password", "p+%ä"), ("db", "")],
        );
        assert_eq!(r.method, "POST");
        assert_eq!(
            r.form(),
            [
                ("user".to_string(), "a b&c=d".to_string()),
                ("password".to_string(), "p+%ä".to_string()),
                ("db".to_string(), String::new()),
            ]
        );
        // As a browser writes a space.
        let plus = Request::new("POST", "/login")
            .with_header(
                "content-type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .with_body(b"user=a+b".to_vec());
        assert_eq!(plus.form(), [("user".to_string(), "a b".to_string())]);
        let json = Request::new("POST", "/login")
            .with_header("Content-Type", "application/json")
            .with_body(b"user=a".to_vec());
        assert!(json.form().is_empty());
        assert!(Request::new("POST", "/login")
            .with_body(b"user=a".to_vec())
            .form()
            .is_empty());
    }

    #[test]
    fn a_request_printed_for_debugging_shows_no_secret() {
        let r = Request::post("/login?t=the-token", &[("password", "the-password")])
            .with_header("Cookie", "secantus-admin-session=the-session")
            .with_header("X-Admin-Token", "the-token");
        let printed = format!("{r:?}");
        assert!(
            printed.contains("POST") && printed.contains("/login"),
            "{printed}"
        );
        for secret in ["the-token", "the-password", "the-session"] {
            assert!(!printed.contains(secret), "{printed}");
        }
    }

    #[test]
    fn headers_are_found_in_any_case_and_cookies_by_exact_name() {
        let r = Request::get("/")
            .with_header("X-Admin-Token", "abc")
            .with_header("cookie", "other=1; secantus-admin-token=tok; x=y");
        assert_eq!(r.header("x-admin-token"), Some("abc"));
        assert_eq!(r.cookie("secantus-admin-token").as_deref(), Some("tok"));
        assert_eq!(r.cookie("admin-token"), None);
        assert_eq!(r.cookie("x").as_deref(), Some("y"));
    }
}
