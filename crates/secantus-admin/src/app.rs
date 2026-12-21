//! The console as a function from a request to a reply: the gate, then the
//! login where the server asks for one, then the route, then the headers
//! every reply carries.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use zeroize::{Zeroize as _, Zeroizing};

use crate::assets;
use crate::backend::{Backend, Connection};
use crate::feeds::{self, Asked, ChangesFeed, MetricsFeed, Says};
use crate::gate::{self, Gate, Verdict};
use crate::http::{Answer, Feed, Request, Response, Step};
use crate::pages::{PageError, Pages, Visit};
use crate::session::{self, Login, LoginError, LoginLimiter, Sessions};

/// The console. [`App::handle`] is the whole of it; the listener in
/// [`crate::http`] only moves bytes.
pub struct App {
    gate: Gate,
    pages: Pages,
    backend: Arc<dyn Backend>,
    /// The console's own connection, on which no one ever logs in: for
    /// `/healthz`, and for every page of a server without access control,
    /// where it may do what any client of that server may.
    anonymous: Arc<dyn Connection>,
    /// Whether the server has access control (`--auth`): fixed for its
    /// life. When it has, a page is served only to a session that logged
    /// in, on that session's connection.
    auth: bool,
    sessions: Arc<Sessions>,
    limiter: LoginLimiter,
    /// How many live feeds are being served.
    streams: Arc<Mutex<usize>>,
}

/// The most live feeds served at once; one over is answered 503. Well
/// under the listener's connections, so feeds left open in forgotten tabs
/// can never be what keeps a page from being served.
pub const MOST_STREAMS: usize = 16;

/// How often a feed looks whether its session is still alive.
const SESSION_CHECK: Duration = Duration::from_millis(500);

/// One feed's place among [`MOST_STREAMS`], given back when it is dropped.
struct StreamPlace(Arc<Mutex<usize>>);

impl StreamPlace {
    fn take(streams: &Arc<Mutex<usize>>) -> Option<StreamPlace> {
        let mut open = streams.lock().unwrap_or_else(|e| e.into_inner());
        if *open >= MOST_STREAMS {
            return None;
        }
        *open += 1;
        Some(StreamPlace(streams.clone()))
    }
}

impl Drop for StreamPlace {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    }
}

/// A feed as the console serves it: in its place among the streams, and
/// for only as long as the session it was opened in is alive. A session
/// that is logged out, has been idle too long or was pushed out by newer
/// ones ends its feeds within [`SESSION_CHECK`] (and one step): the feed
/// says so (`ended`) and is dropped, and with it its connection, which was
/// the user's.
struct Served {
    /// Dropped before the place is given back (fields drop in order): a
    /// feed that is still killing its cursor still counts.
    feed: Box<dyn Feed>,
    session: Option<(Arc<Sessions>, String)>,
    checked: Instant,
    over: bool,
    _place: StreamPlace,
}

impl Feed for Served {
    fn step(&mut self) -> Step {
        if self.over {
            return Step::End;
        }
        if let Some((sessions, id)) = &self.session {
            let now = Instant::now();
            if now.saturating_duration_since(self.checked) >= SESSION_CHECK {
                self.checked = now;
                if !sessions.alive(id, now) {
                    self.over = true;
                    return Step::Events(vec![feeds::session_over()]);
                }
            }
        }
        self.feed.step()
    }
}

impl App {
    /// A console over `backend` that admits `token`.
    pub fn new(token: String, backend: Arc<dyn Backend>) -> Result<App, String> {
        App::with_session_limits(token, backend, session::IDLE, session::CAP)
    }

    /// [`App::new`] with the sessions' idle time and number given: for a
    /// test of either. A server never calls this.
    pub fn with_session_limits(
        token: String,
        backend: Arc<dyn Backend>,
        idle: Duration,
        cap: usize,
    ) -> Result<App, String> {
        Ok(App {
            gate: Gate::new(token.clone())?,
            pages: Pages::new(backend.clone(), token)?,
            anonymous: backend.connect(),
            auth: backend.server_info().auth_enabled,
            backend,
            sessions: Arc::new(Sessions::new(idle, cap)),
            limiter: LoginLimiter::new(),
            streams: Arc::new(Mutex::new(0)),
        })
    }

    /// How many sessions are logged in.
    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }

    /// How many live feeds are being served.
    pub fn streams(&self) -> usize {
        *self.streams.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The chrome of a page served to no one in particular: an error
    /// before or outside any session.
    fn nobody(&self) -> Visit<'_> {
        Visit {
            conn: self.anonymous.as_ref(),
            login: None,
            locked: self.auth,
        }
    }

    /// Answer `request` with a whole reply: [`App::answer`], for a caller
    /// that wants no stream. Of a live feed it gets the status and headers
    /// only, and the feed is closed unread.
    pub fn handle(&self, request: &Request) -> Response {
        match self.answer(request) {
            Answer::Whole(response) | Answer::Stream(response, _) => response,
        }
    }

    /// Answer `request`. Always an answer: a handler's error is its error
    /// page and a line in the log, and a handler that panics is a 500, not
    /// a dropped connection.
    pub fn answer(&self, request: &Request) -> Answer {
        let verdict = self.gate.check(request);
        let reads = request.method == "GET" || request.method == "HEAD";
        let (mut response, feed) = match verdict {
            Verdict::Denied => (
                Response::json(401, &json!({"error": "missing or invalid admin token"})),
                None,
            ),
            Verdict::Open | Verdict::Granted { .. } => {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if reads && request.path.starts_with("/events/") {
                        self.feed(request)
                    } else {
                        (self.route(request), None)
                    }
                }))
                .unwrap_or_else(|_| {
                    log::error!(
                        "admin console: the handler for {} {} panicked",
                        request.method,
                        request.path
                    );
                    let page = self.pages.error_page(
                        &self.nobody(),
                        &PageError::internal("the handler panicked".to_string()),
                    );
                    (page, None)
                })
            }
        };
        if verdict == (Verdict::Granted { set_cookie: true }) {
            response
                .headers
                .push(("Set-Cookie".to_string(), self.gate.cookie_header()));
        }
        // No reply is framed by another site, sniffed into another type or
        // names this URL (which may carry the token) to a site it links to.
        for (name, value) in [
            ("X-Content-Type-Options", "nosniff"),
            ("X-Frame-Options", "DENY"),
            ("Referrer-Policy", "no-referrer"),
        ] {
            response.headers.push((name.to_string(), value.to_string()));
        }
        if response.header("Cache-Control").is_none() {
            // A page is the server's state when it was asked for.
            response
                .headers
                .push(("Cache-Control".to_string(), "no-store".to_string()));
        }
        match feed {
            Some(feed) => Answer::Stream(response, feed),
            None => Answer::Whole(response),
        }
    }

    /// `GET /events/...`: a live feed (`crate::feeds`), as Server-Sent
    /// Events. A `GET`, since a browser's `EventSource` can make no other
    /// request and set no header: it is admitted as every `GET` is, by the
    /// token (the cookie, which the browser sends to this console only),
    /// and on a server with access control by the session.
    ///
    /// The feed runs as whoever asked: on a connection of its own that is
    /// the session's user's (or, with no access control, any client's),
    /// never one with privileges of the console's. What that user may not
    /// see, the server refuses, and the feed says so and ends. The feed
    /// lasts only as long as the session (see [`Served`]).
    fn feed(&self, request: &Request) -> (Response, Option<Box<dyn Feed>>) {
        let (conn, session) = if self.auth {
            let id = request.cookie(session::COOKIE_NAME).unwrap_or_default();
            match self.sessions.find(&id, Instant::now()) {
                Some((conn, _)) => (conn.another(), Some((self.sessions.clone(), id))),
                None => return (to_login(request), None),
            }
        } else {
            (self.backend.connect(), None)
        };
        let asked = match feeds::asked(request) {
            Ok(asked) => asked,
            Err((status, words)) => return (Response::text(status, words), None),
        };
        let head = Response::new(200, "text/event-stream", Vec::new());
        if request.method == "HEAD" {
            return (head, None);
        }
        let Some(place) = StreamPlace::take(&self.streams) else {
            log::warn!("admin console: a live feed was refused: {MOST_STREAMS} are being served");
            return (
                Response::text(503, "the admin console is serving too many live feeds")
                    .with_header("Retry-After", "5"),
                None,
            );
        };
        let feed: Box<dyn Feed> = match asked {
            Asked::Metrics => Box::new(MetricsFeed::new(conn)),
            Asked::Changes(watch) => Box::new(ChangesFeed::new(conn, *watch)),
            Asked::Unreadable(why) => Box::new(Says::failed(&why)),
        };
        let served = Served {
            feed,
            session,
            checked: Instant::now(),
            over: false,
            _place: place,
        };
        (head, Some(Box::new(served)))
    }

    fn route(&self, request: &Request) -> Response {
        let reads = request.method == "GET" || request.method == "HEAD";
        if !reads {
            return self.write(request);
        }
        if let Some(name) = request.path.strip_prefix("/static/") {
            return static_file(name, request);
        }
        if request.path == "/healthz" {
            return self.pages.healthz(self.anonymous.as_ref());
        }
        if !self.auth {
            // No access control: no one to log in as, and the console is
            // one more client of a server that asks none who they are.
            if request.path == "/login" {
                return see_other("/");
            }
            return self.page(request, &self.nobody_unlocked());
        }
        let session = request
            .cookie(session::COOKIE_NAME)
            .and_then(|id| self.sessions.find(&id, Instant::now()));
        match session {
            Some(_) if request.path == "/login" => see_other("/"),
            Some((conn, login)) => self.page(
                request,
                &Visit {
                    conn: conn.as_ref(),
                    login: Some(&login),
                    locked: false,
                },
            ),
            None if request.path == "/login" => {
                self.rendered(
                    self.pages
                        .login_page(&self.nobody(), 200, None, "", "admin"),
                )
            }
            None => to_login(request),
        }
    }

    fn nobody_unlocked(&self) -> Visit<'_> {
        Visit {
            locked: false,
            ..self.nobody()
        }
    }

    /// A page of `visit`'s, or its error page.
    fn page(&self, request: &Request, visit: &Visit) -> Response {
        if !method_allowed(request) {
            // An address that only takes a form (`.../rename`), read.
            return self.method_not_allowed(request, visit);
        }
        match self.pages.route(request, visit) {
            Ok(response) => response,
            Err(error) => self.failed(request, visit, &error),
        }
    }

    /// The reply to a request that ended in `error`: logged, then the
    /// error page, or for a request htmx made (a modal's button) the error
    /// as a modal, since htmx would put a whole page inside the element it
    /// was filling, or drop it.
    fn failed(&self, request: &Request, visit: &Visit, error: &PageError) -> Response {
        if let Some(detail) = &error.detail {
            // The path only: the query string can carry the token.
            log::error!(
                "admin console: {} {} failed ({}): {detail}",
                request.method,
                request.path,
                error.status
            );
        }
        if request.header("HX-Request") == Some("true") {
            return self.pages.error_modal(error);
        }
        self.pages.error_page(visit, error)
    }

    /// 405, naming the methods the address does answer to.
    fn method_not_allowed(&self, request: &Request, visit: &Visit) -> Response {
        self.failed(
            request,
            visit,
            &PageError {
                status: 405,
                summary: format!("{} is not supported here.", request.method),
                detail: None,
            },
        )
        .with_header("Allow", Pages::allowed_methods(request))
    }

    /// The largest body read for `request`: a login form's few fields for
    /// anyone, and room for documents (the insert page, the editor) only
    /// for a request that carries the console's token.
    pub fn most_body(&self, request: &Request) -> u64 {
        match self.gate.check(request) {
            Verdict::Granted { .. } => MOST_DOCUMENT_BODY,
            Verdict::Open | Verdict::Denied => MOST_FORM_BODY,
        }
    }

    /// A page that was rendered, or the error page for why it was not.
    fn rendered(&self, page: Result<Response, PageError>) -> Response {
        page.unwrap_or_else(|error| {
            log::error!(
                "admin console: a page did not render: {}",
                error.detail.as_deref().unwrap_or(&error.summary)
            );
            self.pages.error_page(&self.nobody(), &error)
        })
    }

    /// A request that changes something: logging in and out, and the
    /// pages' own writes (`pages/writes.rs`). Every one passes
    /// `Gate::allows_write` first.
    fn write(&self, request: &Request) -> Response {
        let mut form = request.form();
        let response = self.write_with(request, &mut form);
        // The form's values may be a password.
        for (_, value) in &mut form {
            value.zeroize();
        }
        response
    }

    fn write_with(&self, request: &Request, form: &mut [(String, String)]) -> Response {
        let field = |form: &[(String, String)], name: &str| {
            form.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let form_token = Zeroizing::new(field(form, gate::FORM_FIELD));
        if let Err(why) = self.gate.allows_write(request, Some(form_token.as_str())) {
            log::warn!(
                "admin console: {} {} was refused: {why}",
                request.method,
                request.path
            );
            return self.failed(
                request,
                &self.nobody(),
                &PageError {
                    status: 403,
                    summary: format!("This request was refused: {why}."),
                    detail: None,
                },
            );
        }
        if !method_allowed(request) {
            // No such write: an address that is only read, the wrong
            // method for one that is written, or no address at all.
            return self.method_not_allowed(request, &self.nobody());
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/login") => {
                let password = Zeroizing::new(field(form, "password"));
                let user = field(form, "user");
                let db = Some(field(form, "db"))
                    .filter(|db| !db.is_empty())
                    .unwrap_or_else(|| "admin".to_string());
                self.log_in(request, &user, &password, &db)
            }
            ("POST", "/logout") => self.log_out(request),
            _ => self.write_page(request, form),
        }
    }

    /// A write to one of the pages, as whoever is asking: anyone on a
    /// server without access control, the session's user on one with it.
    /// No session, no write: the console has no privileges of its own.
    fn write_page(&self, request: &Request, form: &[(String, String)]) -> Response {
        if !self.auth {
            // A connection of its own, not the one every page shares: a
            // command takes its connection's turn for as long as it runs,
            // and the query page can run one that takes minutes. On the
            // shared connection that would stop every page of the console
            // until it ended. (With access control each session has its
            // own connection already.)
            let conn = self.backend.connect();
            let visit = Visit {
                conn: conn.as_ref(),
                login: None,
                locked: false,
            };
            return self.written(request, &visit, form);
        }
        let session = request
            .cookie(session::COOKIE_NAME)
            .and_then(|id| self.sessions.find(&id, Instant::now()));
        match session {
            Some((conn, login)) => self.written(
                request,
                &Visit {
                    conn: conn.as_ref(),
                    login: Some(&login),
                    locked: false,
                },
                form,
            ),
            None => to_login(request),
        }
    }

    fn written(&self, request: &Request, visit: &Visit, form: &[(String, String)]) -> Response {
        // A user who drops themselves has no session left to come back to:
        // the server would refuse that connection's next command. The
        // session ends here, and the browser is sent to the login.
        let own = visit.login.is_some_and(|login| {
            Pages::user_dropped_by(request)
                .is_some_and(|(db, user)| db == login.db && user == login.user)
        });
        match self.pages.write(request, visit, form) {
            Some(Ok(response)) if own && response.status == 200 => {
                if let Some(id) = request.cookie(session::COOKIE_NAME) {
                    self.sessions.end(&id);
                }
                log::info!("admin console: a user dropped themselves; their session is over");
                // To the script that asked (the modal's button): a reply it
                // reads, not a redirect its request would follow unseen.
                Response::html(200, String::new())
                    .with_header("HX-Redirect", "/login")
                    .with_header(
                        "Set-Cookie",
                        &format!(
                            "{}=; Max-Age=0; HttpOnly; Path=/; SameSite=Strict",
                            session::COOKIE_NAME
                        ),
                    )
            }
            Some(Ok(response)) => response,
            Some(Err(error)) => self.failed(request, visit, &error),
            None => self.method_not_allowed(request, visit),
        }
    }

    /// `POST /login`: check `user`'s `password` with the server's own
    /// SCRAM, on a new connection, and make that connection a session.
    fn log_in(&self, request: &Request, user: &str, password: &str, db: &str) -> Response {
        if !self.auth {
            return see_other("/");
        }
        let nobody = self.nobody();
        let from = request
            .remote
            .map_or_else(|| "an unknown address".to_string(), |ip| ip.to_string());
        let now = Instant::now();
        if let Some(wait) = self.limiter.must_wait(&from, now) {
            let seconds = wait.as_secs().max(1);
            log::warn!(
                "admin console: a login for user {user:?} on database {db:?} from {from} was \
                 not looked at: too many failed logins from that address ({seconds}s to wait)"
            );
            let message = format!(
                "Too many failed logins from this address. Try again in {seconds} second{}.",
                if seconds == 1 { "" } else { "s" }
            );
            return self
                .rendered(
                    self.pages
                        .login_page(&nobody, 429, Some(&message), user, db),
                )
                .with_header("Retry-After", &seconds.to_string());
        }
        if user.is_empty() {
            return self.rendered(self.pages.login_page(
                &nobody,
                400,
                Some("Enter a user name."),
                user,
                db,
            ));
        }
        let conn = self.backend.connect();
        match session::log_in(conn.as_ref(), user, password, db) {
            Ok(()) => {
                self.limiter.succeeded(&from);
                // A browser that logs in again leaves its old session.
                if let Some(old) = request.cookie(session::COOKIE_NAME) {
                    self.sessions.end(&old);
                }
                let login = Login {
                    user: user.to_string(),
                    db: db.to_string(),
                };
                match self.sessions.create(conn, login, now) {
                    Ok(id) => {
                        log::info!("admin console: {user:?} of {db:?} logged in from {from}");
                        see_other("/").with_header("Set-Cookie", &session_cookie(&id))
                    }
                    Err(e) => {
                        log::error!("admin console: no session could be made: {e}");
                        self.pages
                            .error_page(&nobody, &PageError::internal(e.to_string()))
                    }
                }
            }
            Err(LoginError::Refused { shown, detail }) => {
                self.limiter.failed(&from, now);
                log::warn!(
                    "admin console: failed login for user {user:?} on database {db:?} from \
                     {from}: {detail}"
                );
                self.rendered(self.pages.login_page(&nobody, 401, Some(&shown), user, db))
            }
            Err(LoginError::Failed(detail)) => {
                log::error!(
                    "admin console: the login of user {user:?} on database {db:?} from {from} \
                     could not be carried out: {detail}"
                );
                self.pages.error_page(
                    &nobody,
                    &PageError::internal(format!("the login could not be carried out: {detail}")),
                )
            }
        }
    }

    /// `POST /logout`: the session is over, here and in the browser.
    fn log_out(&self, request: &Request) -> Response {
        if let Some(id) = request.cookie(session::COOKIE_NAME) {
            if self.sessions.end(&id) {
                log::info!("admin console: a session was logged out");
            }
        }
        see_other(if self.auth { "/login" } else { "/" }).with_header(
            "Set-Cookie",
            &format!(
                "{}=; Max-Age=0; HttpOnly; Path=/; SameSite=Strict",
                session::COOKIE_NAME
            ),
        )
    }
}

/// The session cookie: `HttpOnly` so no script reads it, `SameSite=Strict`
/// so no other site's request carries it, and no `Max-Age`, so the browser
/// drops it when it closes.
/// The largest body read from a request that does not carry the token: a
/// login form.
pub const MOST_FORM_BODY: u64 = 64 * 1024;

/// The largest body read from a request that carries the token: a form
/// with documents in it. A document is at most 16 MiB of BSON; as Extended
/// JSON in a form it is longer, so the largest documents cannot be edited
/// or inserted from the console and are refused with 413.
pub const MOST_DOCUMENT_BODY: u64 = 32 * 1024 * 1024;

/// Whether `request`'s address answers to its method.
fn method_allowed(request: &Request) -> bool {
    Pages::allowed_methods(request)
        .split(", ")
        .any(|method| method == request.method)
}

fn session_cookie(id: &str) -> String {
    format!(
        "{}={id}; HttpOnly; Path=/; SameSite=Strict",
        session::COOKIE_NAME
    )
}

fn see_other(location: &str) -> Response {
    Response::text(303, "").with_header("Location", location)
}

/// Send a request with no session to the login page. A browser follows the
/// redirect; htmx, which would put the login page inside the element it
/// was filling, is told to load it as the page.
fn to_login(request: &Request) -> Response {
    if request.header("HX-Request") == Some("true") {
        return Response::text(401, "").with_header("HX-Redirect", "/login");
    }
    see_other("/login")
}

fn static_file(name: &str, request: &Request) -> Response {
    let Some(asset) = assets::find(name) else {
        return Response::text(404, "not found");
    };
    let etag = assets::etag(asset.body);
    // The browser may keep the file but asks before each use, so a new
    // build's files replace the old at once.
    let cached = |r: Response| {
        r.with_header("ETag", &etag)
            .with_header("Cache-Control", "no-cache")
    };
    if request.header("If-None-Match") == Some(etag.as_str()) {
        return cached(Response::new(304, asset.content_type, Vec::new()));
    }
    cached(Response::new(200, asset.content_type, asset.body))
}
