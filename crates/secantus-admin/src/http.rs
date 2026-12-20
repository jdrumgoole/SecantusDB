//! The HTTP listener, and the request and response values the console is
//! written against.
//!
//! Synchronous, as the rest of the server is: a thread accepts, and each
//! connection gets a thread that reads one request, answers it and closes.
//! No async runtime, and no HTTP library (see [`AdminServer`] for why).
//!
//! An answer is a whole [`Response`], or a stream of Server-Sent Events
//! (an [`Answer::Stream`], for the live feeds): then the connection's
//! thread writes what the [`Feed`] gives until the client goes away, the
//! feed ends or the console stops.

use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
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

    /// Every value of the query parameter `name`, in order: a form's
    /// checkboxes of one name.
    pub fn query_all(&self, name: &str) -> Vec<&str> {
        self.query
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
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

/// One Server-Sent Event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The event's type: what the page's `EventSource` listens for.
    pub name: &'static str,
    /// Its data: JSON, by this console's convention.
    pub data: String,
}

impl Event {
    /// The event as it is sent: each line of the data is a `data:` field
    /// (a line break inside one would end the field, or the event), and a
    /// blank line ends the event.
    fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"event: ");
        out.extend(
            self.name
                .bytes()
                .filter(|byte| !matches!(byte, b'\r' | b'\n')),
        );
        out.push(b'\n');
        for line in self.data.split('\n') {
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(line.trim_end_matches('\r').replace('\r', " ").as_bytes());
            out.push(b'\n');
        }
        out.push(b'\n');
    }
}

/// What one step of a feed gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Events to send, in order.
    Events(Vec<Event>),
    /// Nothing happened in the time the step waited.
    Idle,
    /// The feed is over: the connection is closed.
    End,
}

/// The source of a stream of events (`crate::feeds`). The listener calls
/// [`Feed::step`] again and again and drops the feed when the stream is
/// over, for whatever reason: what a feed holds on the server (a cursor) it
/// lets go of in its `Drop`.
pub trait Feed: Send {
    /// Wait a moment for something to send: never much longer than
    /// [`crate::feeds::STEP`], so that a client that left and a console
    /// that is stopping are both noticed between two steps.
    fn step(&mut self) -> Step;
}

/// The answer to a request.
pub enum Answer {
    Whole(Response),
    /// A stream of events: the reply's status and headers (its body is not
    /// sent), then what the feed gives.
    Stream(Response, Box<dyn Feed>),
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

/// How many connections are served at once; one over is answered 503.
/// The pages are an operator's, not a public site's.
const MOST_CONNECTIONS: usize = 64;

/// The request line and headers may be this long; one over is a 431.
const MOST_HEAD: usize = 64 * 1024;

/// A client has this long to send its request line and headers, and a body
/// this long between two reads, before the connection is dropped. A browser
/// opens connections it does not use at once; each holds a thread only
/// this long.
const READ_PATIENCE: Duration = Duration::from_secs(15);

/// How long a thread blocks in one read or accept before it looks at the
/// stop flag.
const POLL: Duration = Duration::from_millis(100);

/// How long `stop` waits for the connections in hand.
const STOP_WAIT: Duration = Duration::from_secs(30);

/// A stream with nothing to send for this long sends a comment line: a
/// client that is gone without a word (a cable, a sleeping laptop) is found
/// out by the write that fails.
const HEARTBEAT: Duration = Duration::from_secs(5);

/// A client of a stream has this long to take what one write sends. One
/// that does not is dropped: nothing is kept for it, so a slow reader
/// costs the console one thread for this long and no memory.
const STREAM_WRITE_PATIENCE: Duration = Duration::from_secs(5);

/// A client of a stream has nothing more to say; one that sends this much
/// anyway is dropped.
const MOST_STREAM_CHATTER: usize = 64 * 1024;

/// The connections being served: a count, and the condition `stop` waits on.
#[derive(Default)]
struct Connections {
    open: Mutex<usize>,
    closed: Condvar,
}

impl Connections {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One connection's place in the count, given back when its thread ends,
/// however it ends.
struct Place(Arc<Connections>);

impl Drop for Place {
    fn drop(&mut self) {
        *self.0.count() -= 1;
        self.0.closed.notify_all();
    }
}

/// A listening console. [`AdminServer::stop`] (or drop) closes the listener
/// and waits for the requests in hand, so that when it returns no thread of
/// the console holds the backend.
///
/// The listener is this crate's own: a thread accepts, and every connection
/// gets a thread that reads one request, answers it and closes
/// (`Connection: close`). It was `tiny_http` 0.12 until 2026-12-20, whose
/// connection pool hands a connection to an idle thread by `notify_one`
/// and counts the thread idle until it wakes: two connections arriving
/// together were both given to one thread, and the second waited until
/// some other connection closed. A browser opens six at once and keeps
/// them open, so a page's script or stylesheet stalled (measured: eight
/// connections held for 3 s, one answer took 3.011 s; a page load timed
/// out in CI's Chromium).
pub struct AdminServer {
    address: SocketAddr,
    token: String,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    connections: Arc<Connections>,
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
        let listener = TcpListener::bind((options.bind.as_str(), options.port))?;
        let address = listener.local_addr()?;
        // Accepting never blocks for long: the stop flag is looked at.
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Connections::default());
        let (its_stop, its_connections) = (stop.clone(), connections.clone());
        let accept = thread::Builder::new()
            .name("admin-accept".to_string())
            .spawn(move || accept_loop(&listener, &its_stop, &its_connections, &app))?;
        Ok(AdminServer {
            address,
            token,
            stop,
            accept: Some(accept),
            connections,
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

    /// Stop listening and wait for the connections in hand: every request
    /// already read is answered first, and on return the port is closed and
    /// nothing of the console holds the backend. Safe to call twice.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The accept thread owns the listener: joined, the port is closed.
        if let Some(accept) = self.accept.take() {
            if accept.join().is_err() {
                log::error!("the admin console's accept thread panicked");
            }
        }
        let deadline = Instant::now() + STOP_WAIT;
        let mut open = self.connections.count();
        while *open > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::error!(
                    "{} admin console connection(s) were still being served {}s after the \
                     console was stopped",
                    *open,
                    STOP_WAIT.as_secs()
                );
                return;
            }
            open = self
                .connections
                .closed
                .wait_timeout(open, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for AdminServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(
    listener: &TcpListener,
    stop: &Arc<AtomicBool>,
    connections: &Arc<Connections>,
    app: &Arc<App>,
) {
    while !stop.load(Ordering::SeqCst) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            // A connection that failed before it was accepted (reset, or
            // out of descriptors for a moment): the listener itself is fine.
            Err(e) => {
                log::debug!("admin console: a connection was not accepted: {e}");
                thread::sleep(Duration::from_millis(5));
                continue;
            }
        };
        let place = {
            let mut open = connections.count();
            if *open >= MOST_CONNECTIONS {
                None
            } else {
                *open += 1;
                Some(Place(connections.clone()))
            }
        };
        let (its_stop, its_app) = (stop.clone(), app.clone());
        let spawned = thread::Builder::new()
            .name("admin-http".to_string())
            .spawn(move || {
                let outcome = match place {
                    Some(_place) => serve(&stream, &its_stop, &its_app),
                    None => send(
                        &stream,
                        &Response::text(503, "the admin console is serving too many connections"),
                        false,
                    ),
                };
                if let Err(e) = outcome {
                    log::debug!("admin console: a connection ended early: {e}");
                }
            });
        if let Err(e) = spawned {
            // The connection is dropped (closed); its place went with the
            // closure that was not run.
            log::error!("admin console: no thread for a connection: {e}");
        }
    }
}

/// A request that could not be read: the status and the words to answer
/// with, or nothing when the client is gone or said nothing.
enum Unread {
    Answer(u16, &'static str),
    Gone,
}

/// Read one request from `stream`, answer it, and close.
fn serve(stream: &TcpStream, stop: &AtomicBool, app: &App) -> io::Result<()> {
    // The listener is non-blocking, and on some systems an accepted socket
    // inherits that.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(POLL))?;
    stream.set_write_timeout(Some(READ_PATIENCE))?;
    let mut ours = match read_request(stream, stop, app) {
        Ok(request) => request,
        Err(Unread::Gone) => return Ok(()),
        Err(Unread::Answer(status, words)) => {
            return send(stream, &Response::text(status, words), false);
        }
    };
    let answer = app.answer(&ours);
    // A form may have carried a password: it is not left in this buffer.
    ours.body.zeroize();
    match answer {
        Answer::Whole(reply) => send(stream, &reply, ours.method == "HEAD"),
        Answer::Stream(head, feed) => stream_out(stream, stop, &head, feed),
    }
}

/// Whether the client of a stream has gone: it closed its side, the
/// connection broke, or it keeps talking when it has nothing to say.
/// Never waits.
fn client_gone(mut stream: &TcpStream, heard: &mut usize) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut sink = [0u8; 4096];
    let gone = loop {
        match stream.read(&mut sink) {
            Ok(0) => break true,
            Ok(n) => {
                *heard += n;
                if *heard > MOST_STREAM_CHATTER {
                    break true;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break false
            }
            Err(_) => break true,
        }
    };
    stream.set_nonblocking(false).is_err() || gone
}

/// Send `head`, then `feed`'s events as it gives them, until the client is
/// gone, the feed ends or the console stops. Nothing is queued: an event
/// is written when it is had, and a client that does not take it within
/// [`STREAM_WRITE_PATIENCE`] is dropped. The feed is dropped on every way
/// out, which is where it lets go of what it holds on the server.
fn stream_out(
    mut stream: &TcpStream,
    stop: &AtomicBool,
    head: &Response,
    mut feed: Box<dyn Feed>,
) -> io::Result<()> {
    stream.set_write_timeout(Some(STREAM_WRITE_PATIENCE))?;
    let mut out = head_of(head, None);
    // How long a browser waits before it asks again after the stream
    // breaks. Sent with the head, so the client has its first bytes at once.
    out.extend_from_slice(b"retry: 2000\n\n");
    stream.write_all(&out)?;
    stream.flush()?;
    let mut wrote = Instant::now();
    let mut heard = 0usize;
    while !stop.load(Ordering::SeqCst) && !client_gone(stream, &mut heard) {
        match feed.step() {
            Step::End => break,
            Step::Idle => {
                if wrote.elapsed() >= HEARTBEAT {
                    stream.write_all(b": still here\n\n")?;
                    stream.flush()?;
                    wrote = Instant::now();
                }
            }
            Step::Events(events) => {
                out.clear();
                for event in &events {
                    event.write_to(&mut out);
                }
                stream.write_all(&out)?;
                stream.flush()?;
                wrote = Instant::now();
            }
        }
    }
    // Before the socket is closed: the server's side of the feed first.
    drop(feed);
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

/// Fill `buffer` from `stream` until `done` says so. `Ok(false)`: the client
/// closed, or said nothing for [`READ_PATIENCE`], or the console is stopping.
fn read_until(
    mut stream: &TcpStream,
    stop: &AtomicBool,
    buffer: &mut Vec<u8>,
    mut done: impl FnMut(&[u8]) -> bool,
) -> io::Result<bool> {
    let mut chunk = [0u8; 16 * 1024];
    let mut heard = Instant::now();
    while !done(buffer) {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                heard = Instant::now();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if stop.load(Ordering::SeqCst) || heard.elapsed() >= READ_PATIENCE {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A header field name: HTTP's `token`.
fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn read_request(stream: &TcpStream, stop: &AtomicBool, app: &App) -> Result<Request, Unread> {
    let mut buffer = Vec::new();
    let whole = read_until(stream, stop, &mut buffer, |b| {
        find(b, b"\r\n\r\n").is_some() || b.len() > MOST_HEAD
    })
    .map_err(|_| Unread::Gone)?;
    if !whole {
        return Err(Unread::Gone);
    }
    // A head that ends, but past the limit, is as much too large as one
    // that does not end within it.
    let Some(end) = find(&buffer, b"\r\n\r\n").filter(|end| *end <= MOST_HEAD) else {
        return Err(Unread::Answer(431, "the request's headers are too large"));
    };
    let bad = Unread::Answer(400, "the request could not be read");
    let Ok(head) = std::str::from_utf8(&buffer[..end]) else {
        return Err(bad);
    };
    let mut lines = head.split("\r\n");
    let mut line = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (line.next(), line.next(), line.next(), line.next())
    else {
        return Err(bad);
    };
    if !is_token(method) || !target.starts_with('/') {
        return Err(bad);
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(Unread::Answer(505, "HTTP version not supported"));
    }
    let mut ours = Request::new(method, target);
    for line in lines {
        // No folded lines, and no space before the colon: either is how
        // two readers of one request come to disagree about it.
        let Some((name, value)) = line.split_once(':') else {
            return Err(bad);
        };
        if !is_token(name) || value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return Err(bad);
        }
        ours.headers.push((
            name.to_string(),
            value.trim_matches([' ', '\t']).to_string(),
        ));
    }
    ours.remote = stream.peer_addr().ok().map(|a| a.ip());

    // The body: by Content-Length, and only that. No browser sends a form
    // chunked; a request that asks for it is refused, not guessed at.
    if ours.header("Transfer-Encoding").is_some() {
        return Err(Unread::Answer(
            501,
            "a chunked request body is not supported",
        ));
    }
    let mut lengths = ours
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
        .map(|(_, value)| value.as_str());
    let length: u64 = match (lengths.next(), lengths.next()) {
        (None, _) => 0,
        (Some(one), None) if !one.is_empty() && one.bytes().all(|b| b.is_ascii_digit()) => one
            .parse()
            .map_err(|_| Unread::Answer(413, "request body too large"))?,
        _ => return Err(bad),
    };
    if length == 0 {
        return Ok(ours);
    }
    // Decided from the headers and the address, before any of the body is
    // waited for: only a request with the token is read at length.
    if length > app.most_body(&ours) {
        return Err(Unread::Answer(413, "request body too large"));
    }
    if ours
        .header("Expect")
        .is_some_and(|e| e.eq_ignore_ascii_case("100-continue"))
    {
        let mut out = stream;
        out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|_| Unread::Gone)?;
    }
    let length =
        usize::try_from(length).map_err(|_| Unread::Answer(413, "request body too large"))?;
    let mut body = buffer.split_off(end + 4);
    // Bytes after the body are another request on the same connection: this
    // listener answers one, and says so (`Connection: close`).
    body.truncate(length);
    let whole = read_until(stream, stop, &mut body, |b| b.len() >= length);
    match whole {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            log::debug!("admin console: {}: the body was not read", ours.path);
            body.zeroize();
            return Err(Unread::Gone);
        }
    }
    body.truncate(length);
    ours.body = body;
    Ok(ours)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        303 => "See Other",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => match status / 100 {
            2 => "OK",
            3 => "Redirect",
            4 => "Client Error",
            _ => "Server Error",
        },
    }
}

/// The status line and headers of `reply`, with `length` as its
/// `Content-Length` when it has one to state.
fn head_of(reply: &Response, length: Option<usize>) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {} {}\r\n", reply.status, reason(reply.status)).into_bytes();
    let headers = std::iter::once(("Content-Type", reply.content_type.as_str()))
        .chain(reply.headers.iter().map(|(n, v)| (n.as_str(), v.as_str())));
    for (name, value) in headers {
        // Ours to get right: a header that cannot be sent is a bug in a
        // handler, said so rather than dropped in silence (or sent, and
        // read as two headers).
        if !is_token(name) || value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            log::error!("admin console: unsendable response header {name:?}");
            continue;
        }
        if name.eq_ignore_ascii_case("Content-Length") || name.eq_ignore_ascii_case("Connection") {
            continue;
        }
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if let Some(length) = length {
        out.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
}

/// Write `reply` and close. `head_only`: the answer to a HEAD, which says
/// how long the body is and does not send it.
fn send(mut stream: &TcpStream, reply: &Response, head_only: bool) -> io::Result<()> {
    let bodiless = matches!(reply.status, 204 | 304);
    let mut out = head_of(reply, (!bodiless).then_some(reply.body.len()));
    if !bodiless && !head_only {
        out.extend_from_slice(&reply.body);
    }
    stream.write_all(&out)?;
    stream.flush()?;
    // Closed for writing, then what the client is still sending is read
    // and dropped for a moment: closing with unread bytes resets the
    // connection, and the client would lose the answer it was just sent.
    stream.shutdown(Shutdown::Write)?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut sink = [0u8; 16 * 1024];
    let mut dropped = 0usize;
    let until = Instant::now() + Duration::from_secs(2);
    while dropped < 4 * 1024 * 1024 && Instant::now() < until {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => dropped += n,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_written_so_that_no_data_can_end_it_early() {
        let written = |name: &'static str, data: &str| {
            let mut out = Vec::new();
            Event {
                name,
                data: data.to_string(),
            }
            .write_to(&mut out);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            written("tick", "{\"a\":1}"),
            "event: tick\ndata: {\"a\":1}\n\n"
        );
        // A line break in the data is a second `data:` line of the same
        // event, never the end of it or the start of another.
        assert_eq!(
            written("change", "one\n\nevent: failed\r\ndata: x\rmore"),
            "event: change\ndata: one\ndata: \ndata: event: failed\ndata: data: x more\n\n"
        );
        assert_eq!(written("a\nb", ""), "event: ab\ndata: \n\n");
    }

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
