//! The control API: JSON over HTTP/1.1, behind one bearer token.
//!
//! ```text
//! POST   /v1/databases                 {"name"?, "engine": "mongodb" | "postgresql"}
//! GET    /v1/databases?after=&limit=
//! GET    /v1/databases/{id}
//! DELETE /v1/databases/{id}
//! POST   /v1/databases/{id}/branches   {"name"?, "at"?: segment number | RFC 3339 time}
//! POST   /v1/databases/{id}/sleep
//! POST   /v1/databases/{id}/password   a new one, in place of the old
//! GET    /v1/stats
//! ```

use std::io;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::auth::{new_password, Verifier};
use crate::catalogue::{At, CatalogueError, DbId, Engine, Parent, Record};
use crate::config::now_ms;
use crate::gateway::{next_connection, Shared};
use crate::manager::WakeTimes;
use crate::volumes::StoreError;

/// The one user of a new database.
const OWNER: &str = "app";
const MAX_BODY: usize = 64 * 1024;
const MAX_NAME: usize = 200;
const PAGE: usize = 100;
const MAX_PAGE: usize = 1000;

struct Error(StatusCode, String);

impl Error {
    fn bad(m: impl Into<String>) -> Error {
        Error(StatusCode::BAD_REQUEST, m.into())
    }
}

impl From<CatalogueError> for Error {
    fn from(e: CatalogueError) -> Error {
        log::error!("{e}");
        Error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Error {
        let status = match e {
            StoreError::Invalid(_) => StatusCode::BAD_REQUEST,
            StoreError::Failed(_) => {
                log::error!("the store: {e}");
                StatusCode::BAD_GATEWAY
            }
        };
        Error(status, e.to_string())
    }
}

type Answer = Result<(StatusCode, Value), Error>;

/// What a login for a database that does not exist reads instead of its
/// record, so that both take as long.
pub fn sample_record() -> Vec<u8> {
    let id = DbId::random();
    let record = Record {
        name: None,
        engine: Engine::Mongodb,
        volume: id.to_string(),
        parent: None,
        created_ms: 0,
        user: OWNER.into(),
        verifier: Verifier::derive(&new_password()).expect("ASCII passes SASLprep"),
        deleting: false,
        id,
    };
    serde_json::to_vec(&record).expect("a record has only string keys")
}

pub async fn listen(shared: Arc<Shared>, listener: TcpListener) {
    loop {
        let stream = next_connection(&listener).await;
        let shared = shared.clone();
        tokio::spawn(async move {
            let service = service_fn(|request| {
                let shared = shared.clone();
                async move { Ok::<_, std::convert::Infallible>(finish(shared, request).await) }
            });
            let served = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .serve_connection(TokioIo::new(stream), service)
                .await;
            if let Err(e) = served {
                log::debug!("an API connection: {e}");
            }
        });
    }
}

/// Answer a request in a task of its own: what it began is finished even if
/// whoever asked has stopped waiting.
async fn finish(shared: Arc<Shared>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let answered = tokio::spawn(async move { respond(&shared, request).await });
    answered.await.unwrap_or_else(|e| {
        log::error!("an API request: {e}");
        let mut response = Response::new(Full::new(Bytes::from("{\"error\": \"it failed\"}\n")));
        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        response
    })
}

async fn respond(shared: &Shared, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let (status, body) = if authorized(shared, &request) {
        route(shared, request)
            .await
            .unwrap_or_else(|Error(status, message)| (status, json!({"error": message})))
    } else {
        (
            StatusCode::UNAUTHORIZED,
            json!({"error": "a bearer token is required"}),
        )
    };
    let mut body = body.to_string();
    body.push('\n');
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json");
    if status == StatusCode::UNAUTHORIZED {
        response = response.header(WWW_AUTHENTICATE, "Bearer");
    }
    response
        .body(Full::new(Bytes::from(body)))
        .expect("both headers are constants")
}

fn authorized(shared: &Shared, request: &Request<Incoming>) -> bool {
    use subtle::ConstantTimeEq as _;
    request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        .is_some_and(|token| token.ct_eq(shared.config.api_token.as_bytes()).into())
}

async fn read<T: for<'de> Deserialize<'de>>(request: Request<Incoming>) -> Result<T, Error> {
    let body = Limited::new(request.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|e| Error::bad(format!("the body: {e}")))?
        .to_bytes();
    let body = if body.is_empty() { &b"{}"[..] } else { &body };
    serde_json::from_slice(body).map_err(|e| Error::bad(format!("the body: {e}")))
}

async fn route(shared: &Shared, request: Request<Incoming>) -> Answer {
    let path = request.uri().path().trim_end_matches('/').to_owned();
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    let method = request.method().clone();
    let wrong_method = || Error(StatusCode::METHOD_NOT_ALLOWED, format!("not {method} here"));
    match parts[..] {
        ["v1", "stats"] => match method {
            Method::GET => stats(shared),
            _ => Err(wrong_method()),
        },
        ["v1", "databases"] => match method {
            Method::GET => list(shared, request.uri().query().unwrap_or_default()),
            Method::POST => create(shared, read(request).await?).await,
            _ => Err(wrong_method()),
        },
        ["v1", "databases", id] => {
            let record = find(shared, id).await?;
            match method {
                Method::GET => Ok((StatusCode::OK, describe(shared, &record)?)),
                Method::DELETE => delete(shared, record).await,
                _ => Err(wrong_method()),
            }
        }
        ["v1", "databases", id, action] => {
            let record = find(shared, id).await?;
            match (action, method == Method::POST) {
                ("branches", true) => branch(shared, record, read(request).await?).await,
                ("sleep", true) => match shared.manager.sleep(&record.id).await {
                    Ok(()) => Ok((StatusCode::OK, describe(shared, &record)?)),
                    Err(why) => Err(Error(StatusCode::CONFLICT, format!("it is in use: {why}"))),
                },
                ("password", true) => change_password(shared, &record.id).await,
                ("branches" | "sleep" | "password", false) => Err(wrong_method()),
                _ => Err(Error(StatusCode::NOT_FOUND, "no such path".into())),
            }
        }
        _ => Err(Error(StatusCode::NOT_FOUND, "no such path".into())),
    }
}

async fn find(shared: &Shared, id: &str) -> Result<Record, Error> {
    let found = match DbId::parse(id) {
        Some(id) => shared.manager.record(&id).await?,
        None => None,
    };
    found.ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no database {id:?}")))
}

fn time(ms: i64) -> Value {
    bson::DateTime::from_millis(ms)
        .try_to_rfc3339_string()
        .map_or(Value::Null, Value::String)
}

fn describe(shared: &Shared, record: &Record) -> Result<Value, Error> {
    let manager = &shared.manager;
    let mut out = json!({
        "id": record.id,
        "name": record.name,
        "engine": record.engine,
        "state": manager.state(&record.id),
        "connections": manager.seated(&record.id),
        "created": time(record.created_ms),
        "last_wake_ms": manager.catalogue.last_wake_us(&record.id)?.map(|us| us as f64 / 1e3),
    });
    if let Some(parent) = &record.parent {
        out["parent"] = json!({
            "database": parent.database,
            "at": match parent.at {
                None => Value::Null,
                Some(At::Segment(n)) => json!(n),
                Some(At::TimeMs(ms)) => time(ms),
            },
        });
    }
    if record.deleting {
        out["state"] = json!("deleting");
    }
    if let Some(trouble) = manager.last_trouble(&record.id) {
        out["last_error"] = json!({"at": time(trouble.at_ms), "error": trouble.error});
    }
    Ok(out)
}

fn list(shared: &Shared, query: &str) -> Answer {
    let (mut after, mut limit) = (None, PAGE);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=').unwrap_or((pair, "")) {
            ("after", id) => {
                after =
                    Some(DbId::parse(id).ok_or_else(|| Error::bad("`after` is a database's id"))?);
            }
            ("limit", n) => {
                limit = n
                    .parse()
                    .ok()
                    .filter(|n| (1..=MAX_PAGE).contains(n))
                    .ok_or_else(|| Error::bad(format!("`limit` is from 1 to {MAX_PAGE}")))?;
            }
            (name, _) => return Err(Error::bad(format!("no parameter {name:?}"))),
        }
    }
    let complete = shared.manager.catalogue.is_complete();
    let records = shared.manager.catalogue.list(after.as_ref(), limit)?;
    let next = (records.len() == limit).then(|| records.last().map(|r| &r.id));
    let databases = records
        .iter()
        .map(|r| describe(shared, r))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((
        StatusCode::OK,
        json!({
            "databases": databases,
            "next": next.flatten(),
            // Not until a server that took over from another knows them all.
            "complete": complete,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: Option<String>,
    engine: Engine,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Branch {
    name: Option<String>,
    at: Option<Value>,
}

fn checked(name: Option<String>) -> Result<Option<String>, Error> {
    match &name {
        Some(n) if n.is_empty() || n.len() > MAX_NAME || n.chars().any(char::is_control) => {
            Err(Error::bad(format!(
                "a name is 1 to {MAX_NAME} bytes with no control characters"
            )))
        }
        _ => Ok(name),
    }
}

fn new_record(
    name: Option<String>,
    engine: Engine,
    parent: Option<Parent>,
) -> Result<(Record, String), Error> {
    let id = DbId::random();
    let password = new_password();
    let verifier = Verifier::derive(&password)
        .map_err(|e| Error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let record = Record {
        volume: id.to_string(),
        id,
        name,
        engine,
        parent,
        created_ms: now_ms(),
        user: OWNER.into(),
        verifier,
        deleting: false,
    };
    Ok((record, password))
}

/// A connection string for a database, with the password only its making ever
/// shows.
fn connection_string(shared: &Shared, record: &Record, password: &str) -> String {
    let config = &shared.config;
    let address = match record.engine {
        Engine::Mongodb => shared.addresses.mongodb,
        Engine::Postgresql => shared.addresses.postgresql,
    };
    let (user, host) = match &config.domain {
        Some(domain) => (record.user.clone(), format!("{}.{domain}", record.id)),
        None => (
            format!("{}.{}", record.user, record.id),
            config
                .public_host
                .clone()
                .unwrap_or_else(|| match address.ip() {
                    ip if ip.is_unspecified() => "127.0.0.1".into(),
                    std::net::IpAddr::V6(ip) => format!("[{ip}]"),
                    ip => ip.to_string(),
                }),
        ),
    };
    let port = address.port();
    let tls = config.tls.is_some();
    match record.engine {
        Engine::Mongodb => format!(
            "mongodb://{user}:{password}@{host}:{port}/{}",
            if tls { "?tls=true" } else { "" }
        ),
        Engine::Postgresql => format!(
            "postgresql://{user}:{password}@{host}:{port}/postgres{}",
            if tls { "?sslmode=require" } else { "" }
        ),
    }
}

/// Who is connected stays so; a login from now on needs the new password.
async fn change_password(shared: &Shared, id: &DbId) -> Answer {
    let password = new_password();
    let verifier = Verifier::derive(&password)
        .map_err(|e| Error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let _changing = shared.manager.changing(id).await;
    let mut record = find(shared, id.as_str()).await?;
    if record.deleting {
        return Err(Error(StatusCode::CONFLICT, "it is being deleted".into()));
    }
    record.verifier = verifier;
    shared.manager.volumes.put(&record).await?;
    shared.manager.catalogue.put(&record).await?;
    let (_, out) = created(shared, &record, &password)?;
    Ok((StatusCode::OK, out))
}

fn created(shared: &Shared, record: &Record, password: &str) -> Answer {
    let mut out = describe(shared, record)?;
    out["user"] = json!(record.user);
    out["password"] = json!(password);
    out["connection_string"] = json!(connection_string(shared, record, password));
    Ok((StatusCode::CREATED, out))
}

async fn create(shared: &Shared, asked: Create) -> Answer {
    let (record, password) = new_record(checked(asked.name)?, asked.engine, None)?;
    shared.manager.volumes.create(&record.volume).await?;
    shared.manager.volumes.put(&record).await?;
    shared.manager.catalogue.put(&record).await?;
    created(shared, &record, &password)
}

fn parse_at(at: &Value) -> Result<At, Error> {
    match at {
        Value::Number(n) => n.as_u64().map(At::Segment),
        Value::String(s) => bson::DateTime::parse_rfc3339_str(s)
            .ok()
            .map(|t| At::TimeMs(t.timestamp_millis())),
        _ => None,
    }
    .ok_or_else(|| Error::bad("`at` is a segment number or an RFC 3339 time"))
}

async fn branch(shared: &Shared, parent: Record, asked: Branch) -> Answer {
    if parent.deleting {
        return Err(Error(StatusCode::CONFLICT, "it is being deleted".into()));
    }
    let at = asked
        .at
        .as_ref()
        .filter(|at| !at.is_null())
        .map(parse_at)
        .transpose()?;
    if matches!(at, Some(At::TimeMs(ms)) if ms > now_ms()) {
        return Err(Error::bad("`at` is in the future"));
    }
    let lineage = Parent {
        database: parent.id.clone(),
        at,
    };
    let (mut record, password) = new_record(checked(asked.name)?, parent.engine, Some(lineage))?;
    let segment = shared
        .manager
        .volumes
        .branch(&parent.volume, &record.volume, at)
        .await?;
    // Where exactly, for what was asked for as `now` or as a time.
    if let Some(parent) = &mut record.parent {
        parent.at = Some(At::Segment(segment));
    }
    shared.manager.volumes.put(&record).await?;
    shared.manager.catalogue.put(&record).await?;
    created(shared, &record, &password)
}

async fn delete(shared: &Shared, record: Record) -> Answer {
    let catalogue = &shared.manager.catalogue;
    let changing = shared.manager.changing(&record.id).await;
    let mut record = find(shared, record.id.as_str()).await?;
    // A branch reads the segments it shares with its parent.
    if !catalogue.is_complete() {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "this server is still learning which databases exist, and so whether this one has \
             branches; try again soon"
                .into(),
        ));
    }
    if let Some(child) = catalogue.a_branch_of(&record.id)? {
        return Err(Error(
            StatusCode::CONFLICT,
            format!("database {child} is a branch of it; delete its branches first"),
        ));
    }
    record.deleting = true;
    shared.manager.volumes.put(&record).await?;
    catalogue.put(&record).await?;
    drop(changing);
    // From here nobody logs in and nothing wakes it.
    shared.manager.kill(&record.id).await;
    shared.manager.cleaned(&record.id).await;
    shared.manager.volumes.delete(&record).await?;
    let cache = shared.config.cache_dir.join(&record.volume);
    match tokio::fs::remove_dir_all(&cache).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(Error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("its cached files: {e}"),
            ))
        }
        _ => {}
    }
    catalogue.remove(&record).await?;
    Ok((StatusCode::OK, json!({"id": record.id, "deleted": true})))
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    Some(sorted[(last as f64 * p).round() as usize])
}

fn stats(shared: &Shared) -> Answer {
    let manager = &shared.manager;
    let (awake, waking) = manager.awake_and_waking();
    let wakes = manager.recent_wakes();
    let spread = |of: fn(&WakeTimes) -> f64| {
        let mut all: Vec<f64> = wakes.iter().map(of).collect();
        all.sort_by(f64::total_cmp);
        json!({"p50": percentile(&all, 0.5), "p99": percentile(&all, 0.99), "max": all.last()})
    };
    let count = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
    let c = &manager.counters;
    let pools: serde_json::Map<String, Value> = Engine::ALL
        .iter()
        .map(|e| {
            let pool = manager.pool(*e);
            (
                e.name().to_owned(),
                json!({"idle": pool.idle(), "cold_starts": pool.cold_starts()}),
            )
        })
        .collect();
    let mut out = json!({
            "databases": manager.catalogue.len()?,
            "complete": manager.catalogue.is_complete(),
            "awake": awake,
            "waking": waking,
            "max_awake": manager.config.max_awake,
            "connections": {
                "mongodb": count(&c.mongodb_connections),
                "postgresql": count(&c.postgresql_connections),
            },
            "wakes": count(&c.wakes),
            "failed_wakes": count(&c.failed_wakes),
            "refused_wakes": count(&c.refused_wakes),
            "sleeps": count(&c.sleeps),
            "evictions": count(&c.evictions),
            "crashes": count(&c.crashes),
            "workers": pools,
            "recent_wakes": {
                "count": wakes.len(),
                "handoff_ms": spread(|w| w.handoff_ms),
                "open_ms": spread(|w| w.open_ms),
                "first_reply_ms": spread(|w| w.first_reply_ms),
            },
    });
    if let Some(log) = manager.volumes.log() {
        out["log"] = json!(log.stats());
    }
    if let Some(counts) = manager.volumes.counts() {
        out["store"] = json!(counts);
    }
    Ok((StatusCode::OK, out))
}
