//! The live feeds: the dashboard's figures and the change stream viewer.
//!
//! The Python console sent these over WebSockets (`routers/metrics.py`,
//! `routers/changestream.py`). Here each is a `GET` answered with
//! Server-Sent Events (`text/event-stream`), which a browser's
//! `EventSource` reads: one way, plain HTTP, and guarded as every `GET` is.
//!
//! A feed is a [`Feed`]: the listener calls [`Feed::step`] until the client
//! goes away, the feed ends or the console stops, and writes what each step
//! gives. A step never waits longer than about [`STEP`], so all three are
//! noticed quickly. A feed runs its commands on a connection of its own
//! (see [`Connection::another`]), as the user who asked for it and no one
//! else: what that user may not see, the server refuses, and the refusal is
//! the feed's one event.
//!
//! The events, by name (`open` and `error` are `EventSource`'s own and are
//! not used):
//!
//! * `tick`: a sample of `serverStatus` (the dashboard), every
//!   [`SAMPLE_EVERY`];
//! * `watching`: a change stream is open, and on what;
//! * `change`: one change event, as canonical Extended JSON;
//! * `failed`: the server refused, or an option could not be read; the
//!   data is `{"message": ...}` and the feed ends;
//! * `ended`: the feed is over for a reason that is no error (the session
//!   was logged out, the server closed the stream); the data is
//!   `{"reason": ...}`.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bson::{doc, Bson, Document, Timestamp};
use serde_json::{json, Value};

use crate::backend::Connection;
use crate::client::{self, ClientError};
use crate::extjson;
use crate::http::{Event, Feed, Request, Step};

/// How often the dashboard's feed reads `serverStatus`: the Python
/// sampler's interval.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// The longest one step of a feed waits. The listener looks at its stop
/// flag and at the client between steps.
pub const STEP: Duration = Duration::from_millis(100);

/// The most events one `getMore` brings: each is rendered for a browser, and
/// without a size a burst of writes would bring up to 16 MB of them.
const BATCH: i32 = 101;

/// What a `getMore` on a change stream is told to wait for an event
/// (`maxTimeMS`, the awaitData wait): one [`STEP`].
const AWAIT_MILLIS: i32 = 100;

const COUNTERS: [&str; 6] = ["insert", "query", "update", "delete", "getmore", "command"];

fn event(name: &'static str, data: &Value) -> Event {
    Event {
        name,
        data: data.to_string(),
    }
}

fn failed(message: &str) -> Event {
    event("failed", &json!({"message": message}))
}

/// What the page is told of a command that did not run, and whether to log
/// it: the server's refusal is its own words and no fault of the console.
fn said(what: &str, error: &ClientError) -> String {
    match error {
        ClientError::Command { message, .. } => message.clone(),
        other => {
            log::error!("admin console: a live feed's {what} failed: {other}");
            other.to_string()
        }
    }
}

// ---- which feed ----------------------------------------------------------

/// What a change stream watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Collection,
    Database,
    Cluster,
}

/// A change stream to open.
#[derive(Debug, Clone, PartialEq)]
pub struct Watch {
    pub scope: Scope,
    pub db: String,
    pub coll: String,
    /// The `$changeStream` stage's own document.
    stage: Document,
    /// The stages after it, as typed.
    stages: Vec<Document>,
    /// The names of the options that were given, for the page to echo.
    options: Vec<&'static str>,
}

/// The feed a request names.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    Metrics,
    Changes(Box<Watch>),
    /// A change stream whose options could not be read: the feed says why
    /// (an `EventSource` cannot read the body of a reply that is not a
    /// stream) and ends.
    Unreadable(String),
}

/// The feed `request` asks for, or the status and words of the reply to a
/// request that names none.
pub fn asked(request: &Request) -> Result<Asked, (u16, &'static str)> {
    let name = request.path.strip_prefix("/events/").unwrap_or_default();
    if name == "metrics" {
        return Ok(Asked::Metrics);
    }
    let scope = match name.strip_prefix("changes/") {
        Some("coll") => Scope::Collection,
        Some("db") => Scope::Database,
        Some("cluster") => Scope::Cluster,
        _ => return Err((404, "there is no such feed")),
    };
    let db = request.query("db").unwrap_or_default();
    let coll = request.query("coll").unwrap_or_default();
    if scope != Scope::Cluster && db.is_empty() {
        return Err((400, "this scope needs a database (db)"));
    }
    if scope == Scope::Collection && coll.is_empty() {
        return Err((400, "this scope needs a collection (coll)"));
    }
    Ok(match watch(scope, db, coll, request) {
        Ok(watch) => Asked::Changes(Box::new(watch)),
        Err(why) => Asked::Unreadable(why),
    })
}

/// `secs`, `secs,ord` or a `{"$timestamp": ...}`: where a stream starts.
fn operation_time(raw: &str) -> Result<Timestamp, String> {
    if raw.starts_with('{') {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| format!("startAtOperationTime is not valid Extended JSON: {e}"))?;
        return match Bson::try_from(value) {
            Ok(Bson::Timestamp(at)) => Ok(at),
            Ok(_) => Err(
                "startAtOperationTime must be a timestamp ({\"$timestamp\": {\"t\": .., \"i\": ..}})."
                    .to_string(),
            ),
            Err(e) => Err(format!(
                "startAtOperationTime is not valid Extended JSON: {e}"
            )),
        };
    }
    let wrong = || "startAtOperationTime must be 'secs' or 'secs,ord' (integers).".to_string();
    let mut parts = raw.split(',').map(str::trim);
    let time = parts
        .next()
        .and_then(|secs| secs.parse::<u32>().ok())
        .ok_or_else(wrong)?;
    let increment = match parts.next() {
        Some(ord) => ord.parse::<u32>().map_err(|_| wrong())?,
        None => 0,
    };
    if parts.next().is_some() {
        return Err(wrong());
    }
    Ok(Timestamp { time, increment })
}

/// The stream the query string describes. Only what was given is sent, so
/// a control left alone never overrides the server's default; a value the
/// server does not take is the server's to refuse, in its words.
fn watch(scope: Scope, db: &str, coll: &str, request: &Request) -> Result<Watch, String> {
    let given = |name: &str| {
        Some(request.query(name).unwrap_or_default().trim()).filter(|value| !value.is_empty())
    };
    let mut stage = Document::new();
    let mut options = Vec::new();
    if let Some(full) = given("fullDocument").filter(|full| *full != "default") {
        stage.insert("fullDocument", full);
        options.push("fullDocument");
    }
    if let Some(before) = given("fullDocumentBeforeChange").filter(|before| *before != "off") {
        stage.insert("fullDocumentBeforeChange", before);
        options.push("fullDocumentBeforeChange");
    }
    for name in ["resumeAfter", "startAfter"] {
        if let Some(token) = given(name) {
            stage.insert(name, extjson::parse_document(token, name)?);
            options.push(name);
        }
    }
    if let Some(at) = given("startAtOperationTime") {
        stage.insert("startAtOperationTime", operation_time(at)?);
        options.push("startAtOperationTime");
    }
    let stages = match given("pipeline") {
        Some(pipeline) => {
            options.push("pipeline");
            extjson::parse_documents(pipeline, "pipeline", "pipeline stage")?
        }
        None => Vec::new(),
    };
    if scope == Scope::Cluster {
        stage.insert("allChangesForCluster", true);
    }
    Ok(Watch {
        scope,
        db: db.to_string(),
        coll: coll.to_string(),
        stage,
        stages,
        options,
    })
}

impl Watch {
    /// The database the `aggregate` runs on and the command itself.
    fn command(&self) -> (&str, Document) {
        let mut pipeline = vec![doc! {"$changeStream": self.stage.clone()}];
        pipeline.extend(self.stages.iter().cloned());
        let (db, target) = match self.scope {
            Scope::Collection => (self.db.as_str(), Bson::String(self.coll.clone())),
            Scope::Database => (self.db.as_str(), Bson::Int32(1)),
            Scope::Cluster => ("admin", Bson::Int32(1)),
        };
        let mut command = doc! {"aggregate": target};
        command.insert("pipeline", pipeline);
        command.insert("cursor", doc! {});
        // The feed says what it is, as any client may of a command: the
        // cursors page marks its cursor by this.
        command.insert("comment", FEED_COMMENT);
        (db, command)
    }

    /// What the page calls the thing watched.
    fn namespace(&self) -> String {
        match self.scope {
            Scope::Collection => format!("{}.{}", self.db, self.coll),
            Scope::Database => self.db.clone(),
            Scope::Cluster => "<cluster>".to_string(),
        }
    }

    fn scope_name(&self) -> &'static str {
        match self.scope {
            Scope::Collection => "coll",
            Scope::Database => "db",
            Scope::Cluster => "cluster",
        }
    }
}

// ---- the dashboard -------------------------------------------------------

/// The change of each counter between two `serverStatus` replies. Zeros
/// for the first (nothing to compare with), and never negative: a counter
/// that went back is a server that restarted, not a negative rate.
pub fn delta(previous: Option<&Document>, current: &Document) -> Value {
    let counter = |status: &Document, section: &str, name: &str| {
        client::as_i64(
            status
                .get_document(section)
                .ok()
                .and_then(|section| section.get(name)),
        )
    };
    let moved = |section: &str, name: &str| match previous {
        Some(previous) => {
            (counter(current, section, name) - counter(previous, section, name)).max(0)
        }
        None => 0,
    };
    let mut out = serde_json::Map::new();
    for name in COUNTERS {
        out.insert(name.to_string(), json!(moved("opcounters", name)));
    }
    out.insert(
        "requests".to_string(),
        json!(moved("network", "numRequests")),
    );
    Value::Object(out)
}

/// One sample of the dashboard's feed: the figures the Python sampler
/// sent (`sampler.py::build_sample`), all of them read from `serverStatus`.
pub fn sample(seconds: f64, status: &Document, delta: Value) -> Value {
    let section = |name: &str| status.get_document(name).cloned().unwrap_or_default();
    let (connections, opcounters, network) = (
        section("connections"),
        section("opcounters"),
        section("network"),
    );
    let opcounters: serde_json::Map<String, Value> = COUNTERS
        .iter()
        .map(|name| {
            (
                name.to_string(),
                json!(client::as_i64(opcounters.get(*name))),
            )
        })
        .collect();
    json!({
        "ts": seconds,
        "uptime": client::as_i64(status.get("uptime")),
        "connections": {
            "current": client::as_i64(connections.get("current")),
            "totalCreated": client::as_i64(connections.get("totalCreated")),
        },
        "opcounters": opcounters,
        "delta": delta,
        "requests": client::as_i64(network.get("numRequests")),
    })
}

/// The dashboard's feed: `serverStatus` every [`SAMPLE_EVERY`], as the
/// user whose feed it is. The first sample goes at once.
pub struct MetricsFeed {
    conn: Arc<dyn Connection>,
    previous: Option<Document>,
    due: Instant,
    over: bool,
}

impl MetricsFeed {
    pub fn new(conn: Arc<dyn Connection>) -> MetricsFeed {
        MetricsFeed {
            conn,
            previous: None,
            due: Instant::now(),
            over: false,
        }
    }
}

impl Feed for MetricsFeed {
    fn step(&mut self) -> Step {
        if self.over {
            return Step::End;
        }
        let now = Instant::now();
        if now < self.due {
            thread::sleep(STEP.min(self.due - now));
            return Step::Idle;
        }
        // From when this one was due, not from now: the samples do not
        // drift apart by the time each takes. A feed that fell behind (a
        // slow client) does not hurry to catch up.
        self.due = (self.due + SAMPLE_EVERY).max(now + SAMPLE_EVERY / 2);
        match client::server_status(self.conn.as_ref()) {
            Ok(status) => {
                let seconds = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |since| since.as_secs_f64());
                let moved = delta(self.previous.as_ref(), &status);
                let tick = event("tick", &sample(seconds, &status, moved));
                self.previous = Some(status);
                Step::Events(vec![tick])
            }
            Err(error) => {
                self.over = true;
                Step::Events(vec![failed(&said("serverStatus", &error))])
            }
        }
    }
}

// ---- change streams ------------------------------------------------------

/// A change stream's cursor on the server.
struct Cursor {
    id: i64,
    db: String,
    /// What `getMore` and `killCursors` are told the cursor is on.
    collection: String,
}

/// The `comment` of a change stream feed's `aggregate`: what the server's
/// list of cursors (`$currentOp`'s `originatingCommand`), its profiler and
/// its log show the feed's cursor as.
pub const FEED_COMMENT: &str = "SecantusDB admin console: change stream viewer";

/// The change stream viewer's feed: `aggregate` with `$changeStream`, then
/// `getMore` for as long as anyone listens. The cursor is the feed's own
/// and is killed when the feed is dropped, however it ends.
pub struct ChangesFeed {
    conn: Arc<dyn Connection>,
    watch: Watch,
    cursor: Option<Cursor>,
    opened: bool,
    over: bool,
}

impl ChangesFeed {
    pub fn new(conn: Arc<dyn Connection>, watch: Watch) -> ChangesFeed {
        ChangesFeed {
            conn,
            watch,
            cursor: None,
            opened: false,
            over: false,
        }
    }

    /// `batch` as events. A document that cannot be written as JSON ends
    /// the feed with the reason: an event is never dropped unsaid.
    fn changes(&mut self, batch: &[Document], events: &mut Vec<Event>) {
        for change in batch {
            // Indented, as the page shows it: the page colours this text and
            // does not write the event out again.
            match extjson::canonical_pretty(change) {
                Ok(data) => events.push(Event {
                    name: "change",
                    data,
                }),
                Err(why) => {
                    log::error!("admin console: a change event could not be sent: {why}");
                    events.push(failed(&why));
                    self.over = true;
                    return;
                }
            }
        }
    }

    /// The reply to the `aggregate` or a `getMore`, as events.
    fn took(&mut self, db: &str, reply: &Document, field: &str, events: &mut Vec<Event>) {
        match client::cursor_batch(reply, field) {
            Ok((id, collection, batch)) => {
                self.cursor = (id != 0).then(|| Cursor {
                    id,
                    db: db.to_string(),
                    collection,
                });
                self.changes(&batch, events);
                if id == 0 && !self.over {
                    // After an `invalidate`, say: the collection was dropped.
                    self.over = true;
                    events.push(event(
                        "ended",
                        &json!({"reason": "The server closed the change stream."}),
                    ));
                }
            }
            Err(error) => {
                self.over = true;
                events.push(failed(&said("change stream", &error)));
            }
        }
    }

    fn open(&mut self) -> Step {
        self.opened = true;
        let (db, command) = self.watch.command();
        let db = db.to_string();
        let mut events = Vec::new();
        match client::run(self.conn.as_ref(), &db, command) {
            Ok(reply) => {
                // Said once the cursor exists: from here on a write is seen.
                events.push(event(
                    "watching",
                    &json!({
                        "scope": self.watch.scope_name(),
                        "namespace": self.watch.namespace(),
                        "options": self.watch.options,
                    }),
                ));
                self.took(&db, &reply, "firstBatch", &mut events);
            }
            Err(error) => {
                self.over = true;
                events.push(failed(&said("change stream", &error)));
            }
        }
        Step::Events(events)
    }

    fn more(&mut self) -> Step {
        let Some(cursor) = &self.cursor else {
            return Step::End;
        };
        let db = cursor.db.clone();
        let more = doc! {
            "getMore": cursor.id,
            "collection": cursor.collection.as_str(),
            "batchSize": BATCH,
            "maxTimeMS": AWAIT_MILLIS,
        };
        let mut events = Vec::new();
        match client::run(self.conn.as_ref(), &db, more) {
            Ok(reply) => self.took(&db, &reply, "nextBatch", &mut events),
            Err(error) => {
                // The server has the cursor still, unless that is what it
                // said: `Drop` asks for it to be killed either way.
                self.over = true;
                events.push(failed(&said("change stream", &error)));
            }
        }
        if events.is_empty() {
            Step::Idle
        } else {
            Step::Events(events)
        }
    }
}

impl Feed for ChangesFeed {
    fn step(&mut self) -> Step {
        if self.over {
            return Step::End;
        }
        if self.opened {
            self.more()
        } else {
            self.open()
        }
    }
}

impl Drop for ChangesFeed {
    fn drop(&mut self) {
        let Some(cursor) = self.cursor.take() else {
            return;
        };
        let kill = doc! {"killCursors": cursor.collection.as_str(), "cursors": [cursor.id]};
        match client::run(self.conn.as_ref(), &cursor.db, kill) {
            Ok(reply) => {
                let listed = |field: &str| {
                    reply
                        .get_array(field)
                        .is_ok_and(|ids| ids.iter().any(|id| client::as_i64(Some(id)) == cursor.id))
                };
                if !listed("cursorsKilled") && !listed("cursorsNotFound") {
                    log::error!("admin console: a change stream's cursor was not closed: {reply}");
                }
            }
            Err(error) => {
                log::error!("admin console: a change stream's cursor could not be killed: {error}")
            }
        }
    }
}

/// A feed that says one thing and ends.
pub struct Says(Option<Event>);

impl Says {
    pub fn failed(message: &str) -> Says {
        Says(Some(failed(message)))
    }
}

impl Feed for Says {
    fn step(&mut self) -> Step {
        match self.0.take() {
            Some(event) => Step::Events(vec![event]),
            None => Step::End,
        }
    }
}

/// The `ended` event of a feed whose session is over.
pub fn session_over() -> Event {
    event(
        "ended",
        &json!({"reason": "The session ended. Log in again to go on."}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(insert: i64, requests: i64) -> Document {
        doc! {
            "uptime": 12.0,
            "connections": {"current": 2, "totalCreated": 9_i64},
            "opcounters": {"insert": insert, "query": 3_i64, "update": 0, "delete": 0,
                           "getmore": 0, "command": 40_i64},
            "network": {"numRequests": requests},
            "ok": 1.0,
        }
    }

    #[test]
    fn the_first_sample_has_no_rates_and_a_later_one_the_difference() {
        let first = status(5, 100);
        assert_eq!(
            delta(None, &first),
            json!({"insert": 0, "query": 0, "update": 0, "delete": 0, "getmore": 0,
                   "command": 0, "requests": 0})
        );
        let second = status(12, 130);
        let moved = delta(Some(&first), &second);
        assert_eq!(moved["insert"], 7);
        assert_eq!(moved["requests"], 30);
        assert_eq!(moved["query"], 0);
        // A server that restarted counts from nothing: no negative rate.
        assert_eq!(delta(Some(&second), &first)["insert"], 0);
    }

    #[test]
    fn a_sample_is_the_figures_of_server_status_and_nothing_made_up() {
        let s = sample(1.5, &status(5, 100), delta(None, &status(5, 100)));
        assert_eq!(s["ts"], 1.5);
        assert_eq!(s["uptime"], 12);
        assert_eq!(s["connections"], json!({"current": 2, "totalCreated": 9}));
        assert_eq!(s["opcounters"]["insert"], 5);
        assert_eq!(s["opcounters"]["command"], 40);
        assert_eq!(s["requests"], 100);
        // A section the server does not report reads as nothing, not a guess.
        let bare = sample(0.0, &doc! {"ok": 1.0}, delta(None, &doc! {}));
        assert_eq!(
            bare["connections"],
            json!({"current": 0, "totalCreated": 0})
        );
        assert_eq!(bare["requests"], 0);
    }

    fn the_watch(url: &str) -> Watch {
        match asked(&Request::get(url)) {
            Ok(Asked::Changes(watch)) => *watch,
            other => panic!("{url}: {other:?}"),
        }
    }

    #[test]
    fn a_feed_is_named_by_its_address() {
        assert_eq!(asked(&Request::get("/events/metrics")), Ok(Asked::Metrics));
        for (url, status) in [
            ("/events/", 404),
            ("/events/metrics/x", 404),
            ("/events/changes", 404),
            ("/events/changes/", 404),
            ("/events/changes/everything", 404),
            ("/events/changes/coll/x", 404),
            ("/events/changes/db", 400),
            ("/events/changes/coll?db=shop", 400),
            ("/events/changes/coll?coll=orders", 400),
        ] {
            assert_eq!(
                asked(&Request::get(url)).map_err(|e| e.0),
                Err(status),
                "{url}"
            );
        }
    }

    #[test]
    fn each_scope_is_its_own_aggregate() {
        let coll = the_watch("/events/changes/coll?db=shop&coll=orders");
        assert_eq!(
            coll.command(),
            (
                "shop",
                doc! {"aggregate": "orders", "pipeline": [{"$changeStream": {}}], "cursor": {},
                "comment": FEED_COMMENT}
            )
        );
        assert_eq!(coll.namespace(), "shop.orders");
        let db = the_watch("/events/changes/db?db=shop&coll=ignored");
        assert_eq!(
            db.command(),
            (
                "shop",
                doc! {"aggregate": 1, "pipeline": [{"$changeStream": {}}], "cursor": {},
                "comment": FEED_COMMENT}
            )
        );
        assert_eq!(db.namespace(), "shop");
        let cluster = the_watch("/events/changes/cluster");
        assert_eq!(
            cluster.command(),
            (
                "admin",
                doc! {"aggregate": 1,
                "pipeline": [{"$changeStream": {"allChangesForCluster": true}}], "cursor": {},
                "comment": FEED_COMMENT}
            )
        );
        assert_eq!(cluster.namespace(), "<cluster>");
    }

    #[test]
    fn only_the_options_that_were_given_are_sent_and_as_given() {
        // The controls' resting values are no option at all.
        let plain = the_watch(
            "/events/changes/db?db=shop&fullDocument=default&fullDocumentBeforeChange=off\
             &resumeAfter=&startAfter=+&pipeline=",
        );
        assert_eq!(plain.stage, doc! {});
        assert!(plain.options.is_empty() && plain.stages.is_empty());

        let all = the_watch(
            "/events/changes/coll?db=shop&coll=orders&fullDocument=updateLookup\
             &fullDocumentBeforeChange=whenAvailable&resumeAfter=%7B%22_data%22%3A%22AB%22%7D\
             &startAtOperationTime=1700000000,3\
             &pipeline=%5B%7B%22%24match%22%3A%7B%22operationType%22%3A%22insert%22%7D%7D%5D",
        );
        assert_eq!(
            all.stage,
            doc! {
                "fullDocument": "updateLookup",
                "fullDocumentBeforeChange": "whenAvailable",
                "resumeAfter": {"_data": "AB"},
                "startAtOperationTime": Timestamp { time: 1_700_000_000, increment: 3 },
            }
        );
        assert_eq!(all.stages, [doc! {"$match": {"operationType": "insert"}}]);
        assert_eq!(
            all.options,
            [
                "fullDocument",
                "fullDocumentBeforeChange",
                "resumeAfter",
                "startAtOperationTime",
                "pipeline"
            ]
        );
        // A value the page does not offer goes to the server, which refuses
        // it in its own words.
        let odd = the_watch("/events/changes/db?db=shop&fullDocument=sometimes");
        assert_eq!(odd.stage, doc! {"fullDocument": "sometimes"});
    }

    #[test]
    fn an_operation_time_is_seconds_or_a_timestamp() {
        let at = |time, increment| Ok(Timestamp { time, increment });
        assert_eq!(operation_time("1700000000"), at(1_700_000_000, 0));
        assert_eq!(operation_time("17, 4"), at(17, 4));
        assert_eq!(
            operation_time(r#"{"$timestamp": {"t": 9, "i": 2}}"#),
            at(9, 2)
        );
        for wrong in ["", "soon", "1,2,3", "-1", "1,x", "{\"t\": 1}", "{nope"] {
            assert!(operation_time(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn an_option_that_cannot_be_read_is_a_feed_that_says_so() {
        for (url, why) in [
            (
                "/events/changes/db?db=shop&resumeAfter=nope",
                "resumeAfter is not valid Extended JSON",
            ),
            (
                "/events/changes/db?db=shop&startAfter=%5B1%5D",
                "startAfter must be a JSON object.",
            ),
            (
                "/events/changes/db?db=shop&startAtOperationTime=soon",
                "startAtOperationTime must be 'secs' or 'secs,ord' (integers).",
            ),
            (
                "/events/changes/db?db=shop&pipeline=%7B%7D",
                "pipeline must be a JSON array.",
            ),
            (
                "/events/changes/db?db=shop&pipeline=%5B1%5D",
                "pipeline stage 0 must be a JSON object.",
            ),
        ] {
            match asked(&Request::get(url)) {
                Ok(Asked::Unreadable(said)) => assert!(said.starts_with(why), "{url}: {said}"),
                other => panic!("{url}: {other:?}"),
            }
        }
    }
}
