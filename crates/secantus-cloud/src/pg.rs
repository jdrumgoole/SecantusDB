//! The PostgreSQL wire. The gateway answers the startup packet, runs the
//! SCRAM exchange, wakes the database, starts a session on its worker and
//! relays. A PostgreSQL session's state (settings, prepared statements,
//! `LISTEN`) lives in the server, so it cannot outlast the database's sleep
//! as a MongoDB connection does: an idle client is then told what PostgreSQL
//! tells one when an administrator ends it.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpStream, UnixStream};

use crate::auth;
use crate::catalogue::Engine;
use crate::gateway::{in_time, Shared};
use crate::manager::{Attached, Busy, Instance, Phase, WakeError};
use crate::net::{Client, TLS_HANDSHAKE};

const PROTOCOL_3_0: u32 = 3 << 16;
const SSL_REQUEST: u32 = 80_877_103;
const GSSENC_REQUEST: u32 = 80_877_104;
const CANCEL_REQUEST: u32 = 80_877_102;
/// PostgreSQL's `MAX_STARTUP_PACKET_LENGTH`.
const MAX_STARTUP: usize = 10_000;
/// PostgreSQL's `PG_MAX_SASL_MESSAGE_LENGTH`.
const MAX_SASL: usize = 1024;
/// What each direction of a relay holds.
const BUFFER: usize = 16 * 1024;

fn invalid(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.into())
}

/// An `ErrorResponse` of severity FATAL: the connection ends with it.
#[derive(Debug, Clone)]
struct Fatal {
    code: &'static str,
    message: String,
    hint: Option<String>,
}

impl Fatal {
    fn new(code: &'static str, message: impl Into<String>) -> Fatal {
        Fatal {
            code,
            message: message.into(),
            hint: None,
        }
    }

    fn packet(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (field, value) in [
            (b'S', "FATAL"),
            (b'V', "FATAL"),
            (b'C', self.code),
            (b'M', &self.message),
        ]
        .into_iter()
        .chain(self.hint.as_deref().map(|h| (b'H', h)))
        {
            body.push(field);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        packet(b'E', &body)
    }

    fn asleep() -> Fatal {
        Fatal::new(
            "57P01",
            "terminating connection due to administrator command",
        )
    }
}

impl From<WakeError> for Fatal {
    fn from(e: WakeError) -> Fatal {
        match e {
            WakeError::NoRoom | WakeError::ShuttingDown => Fatal::new("57P03", e.to_string()),
            WakeError::NoSuchDatabase => Fatal::new("3D000", e.to_string()),
            WakeError::Failed(_) => Fatal::new(
                "58000",
                "the database could not be opened; the reason is in the server's log",
            ),
        }
    }
}

/// How a login ends that does not succeed.
enum Refusal {
    Say(Fatal),
    Io(io::Error),
}

impl From<io::Error> for Refusal {
    fn from(e: io::Error) -> Refusal {
        Refusal::Io(e)
    }
}

impl From<Fatal> for Refusal {
    fn from(f: Fatal) -> Refusal {
        Refusal::Say(f)
    }
}

fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(kind);
    out.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// Which session a cancel key stops. A client's key is made here: two
/// workers may give out the same one.
#[derive(Default)]
pub struct Cancels(Mutex<HashMap<(u32, u32), Target>>);

#[derive(Clone)]
struct Target {
    instance: Arc<Instance>,
    pid: u32,
    key: u32,
}

/// A client's key, for as long as its session lasts.
struct Registered<'a> {
    cancels: &'a Cancels,
    of: (u32, u32),
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.cancels.map().remove(&self.of);
    }
}

impl Cancels {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<(u32, u32), Target>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The client keeps the worker's own process number, which
    /// `pg_backend_pid()` also answers, with a key of ours.
    fn register(&self, target: Target) -> Registered<'_> {
        let mut map = self.map();
        loop {
            let of = (target.pid, rand::random());
            if let std::collections::hash_map::Entry::Vacant(free) = map.entry(of) {
                free.insert(target);
                return Registered { cancels: self, of };
            }
        }
    }

    async fn cancel(&self, pid: u32, key: u32) -> io::Result<()> {
        let Some(target) = self.map().get(&(pid, key)).cloned() else {
            // PostgreSQL logs it and says nothing.
            log::info!("a cancel request for a session there is none of");
            return Ok(());
        };
        let Some(mut worker) = target.instance.connect().await? else {
            // Asleep: nothing is running.
            return Ok(());
        };
        let mut request = Vec::with_capacity(16);
        for word in [16, CANCEL_REQUEST, target.pid, target.key] {
            request.extend_from_slice(&word.to_be_bytes());
        }
        worker.write_all(&request).await?;
        // The server closes the connection once it has acted, and the client
        // waits for this one to close for the same reason.
        let mut nothing = [0; 16];
        while worker.read(&mut nothing).await? > 0 {}
        Ok(())
    }
}

pub async fn serve(shared: Arc<Shared>, _id: i64, tcp: TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let Some((mut client, startup)) = in_time(open(&shared, tcp)).await? else {
        return Ok(());
    };
    match session(&shared, &mut client, startup).await {
        Ok(()) => Ok(()),
        Err(Refusal::Io(e)) => Err(e),
        Err(Refusal::Say(fatal)) => {
            client.write_all(&fatal.packet()).await?;
            client.shutdown().await
        }
    }
}

/// A startup packet's body, after its length.
async fn read_startup(client: &mut Client) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    if client.read(&mut length[..1]).await? == 0 {
        return Ok(None);
    }
    client.read_exact(&mut length[1..]).await?;
    let length = u32::from_be_bytes(length) as usize;
    if !(8..=MAX_STARTUP).contains(&length) {
        return Err(invalid("invalid length of startup packet"));
    }
    let mut body = vec![0; length - 4];
    client.read_exact(&mut body).await?;
    Ok(Some(body))
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Everything before the startup packet proper: encryption either way it is
/// asked for, and cancel requests, which are a connection's only packet.
async fn open(shared: &Shared, tcp: TcpStream) -> io::Result<Option<(Client, Vec<u8>)>> {
    let mut first = [0];
    if tcp.peek(&mut first).await? == 0 {
        return Ok(None);
    }
    let mut client = match (&shared.tls, first[0]) {
        (Some(tls), TLS_HANDSHAKE) => tls.accept_direct(tcp).await?,
        _ => Client::Plain(tcp),
    };
    loop {
        let Some(body) = read_startup(&mut client).await? else {
            return Ok(None);
        };
        match word(&body) {
            SSL_REQUEST => match (&shared.tls, client) {
                (Some(tls), Client::Plain(mut tcp)) => {
                    tcp.write_all(b"S").await?;
                    client = tls.accept(tcp).await?;
                }
                (_, mut other) => {
                    other.write_all(b"N").await?;
                    other.flush().await?;
                    client = other;
                }
            },
            GSSENC_REQUEST => {
                client.write_all(b"N").await?;
                client.flush().await?;
            }
            // Followed, since PostgreSQL 18, by a key of any length; ours
            // are 4 bytes.
            CANCEL_REQUEST if body.len() == 12 => {
                shared
                    .cancels
                    .cancel(word(&body[4..]), word(&body[8..]))
                    .await?;
                // libpq takes a TLS connection that just ends for a failure.
                client.shutdown().await?;
                return Ok(None);
            }
            CANCEL_REQUEST => return Err(invalid("a cancel request of another length")),
            _ => return Ok(Some((client, body))),
        }
    }
}

/// The startup packet's parameters.
#[derive(Debug, Default, PartialEq, Eq)]
struct Startup {
    user: String,
    database: Option<String>,
    /// `database=<id>` in `options`, taken out of it.
    option: Option<String>,
    /// The rest, to hand on.
    others: Vec<(String, String)>,
    /// Protocol options, none of which are known.
    unknown: Vec<String>,
}

fn parse_startup(mut body: &[u8]) -> Result<Startup, Fatal> {
    let layout = || {
        Fatal::new(
            "08P01",
            "invalid startup packet layout: expected terminator as last byte",
        )
    };
    let mut text = || {
        let end = body.iter().position(|&b| b == 0).ok_or_else(layout)?;
        let s = String::from_utf8_lossy(&body[..end]).into_owned();
        body = &body[end + 1..];
        Ok::<_, Fatal>(s)
    };
    let mut startup = Startup::default();
    loop {
        let name = text()?;
        if name.is_empty() {
            break;
        }
        let value = text()?;
        match name.as_str() {
            "user" => startup.user = value,
            "database" => startup.database = Some(value),
            "options" => {
                let (option, rest) = take_database_option(&value);
                startup.option = option;
                if !rest.is_empty() {
                    startup.others.push((name, rest));
                }
            }
            _ if name.starts_with("_pq_.") => startup.unknown.push(name),
            _ => startup.others.push((name, value)),
        }
    }
    if startup.user.is_empty() {
        return Err(Fatal::new(
            "28000",
            "no PostgreSQL user name specified in startup packet",
        ));
    }
    Ok(startup)
}

/// Find `database=<id>` in `options`, bare or after `-c` or `--`, and return
/// the rest as it was.
fn take_database_option(options: &str) -> (Option<String>, String) {
    let mut found = None;
    let mut rest: Vec<&str> = Vec::new();
    for word in options.split(' ').filter(|w| !w.is_empty()) {
        let bare = word
            .strip_prefix("-c")
            .or_else(|| word.strip_prefix("--"))
            .unwrap_or(word);
        match bare.strip_prefix("database=") {
            Some(id) => {
                found = Some(id.to_owned());
                // `-c database=x` is two words.
                if bare.len() == word.len() && rest.last() == Some(&"-c") {
                    rest.pop();
                }
            }
            None => rest.push(word),
        }
    }
    match found {
        Some(_) => (found, rest.join(" ")),
        None => (None, options.to_owned()),
    }
}

/// Read one message of a login: its body. Only `PasswordMessage` (`p`),
/// which SASL answers are, is due.
async fn read_sasl(client: &mut Client) -> Result<Vec<u8>, Refusal> {
    let mut head = [0; 5];
    client.read_exact(&mut head).await?;
    let length = word(&head[1..]) as usize;
    if head[0] != b'p' {
        return Err(Fatal::new(
            "08P01",
            format!("expected SASL response, got message type {}", head[0]),
        )
        .into());
    }
    if !(4..=MAX_SASL + 4).contains(&length) {
        return Err(Fatal::new("08P01", "invalid message length").into());
    }
    let mut body = vec![0; length - 4];
    client.read_exact(&mut body).await?;
    Ok(body)
}

async fn say(client: &mut Client, packet: &[u8]) -> io::Result<()> {
    client.write_all(packet).await?;
    client.flush().await
}

fn authentication(code: u32, body: &[u8]) -> Vec<u8> {
    packet(b'R', &[&code.to_be_bytes()[..], body].concat())
}

async fn session(shared: &Shared, client: &mut Client, startup: Vec<u8>) -> Result<(), Refusal> {
    let version = word(&startup);
    if version >> 16 != 3 {
        return Err(Fatal::new(
            "0A000",
            format!(
                "unsupported frontend protocol {}.{}: server supports 3.0 to 3.0",
                version >> 16,
                version & 0xffff
            ),
        )
        .into());
    }
    if shared.config.tls_require && !client.is_tls() {
        return Err(Fatal::new("28000", "this server accepts connections over SSL only").into());
    }
    let startup = parse_startup(&startup[4..])?;
    if version != PROTOCOL_3_0 || !startup.unknown.is_empty() {
        let mut body = PROTOCOL_3_0.to_be_bytes().to_vec();
        body.extend_from_slice(&(startup.unknown.len() as u32).to_be_bytes());
        for name in &startup.unknown {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
        }
        client.write_all(&packet(b'v', &body)).await?;
    }
    let (id, user, verified) = in_time_or(login(shared, client, &startup)).await?;

    let Some(_seat) = shared.manager.seat(&id) else {
        return Err(Fatal::new("53300", "sorry, too many clients already").into());
    };
    let attached = shared
        .manager
        .attach(&id, Engine::Postgresql)
        .await
        .map_err(Fatal::from)?;
    let Attached {
        instance,
        busy,
        mut stream,
    } = attached;
    // libpq names the database after the user when it is told none.
    let database = startup
        .database
        .filter(|d| *d != startup.user && !d.is_empty())
        .unwrap_or_else(|| "postgres".into());
    stream
        .write_all(&startup_packet(&user, &database, &startup.others))
        .await?;

    // The worker's side of the start, up to its first ReadyForQuery, goes to
    // the client in one piece with the end of the login.
    let mut greeting = verified;
    let mut registered = None;
    let mut reader = tokio::io::BufReader::with_capacity(4096, &mut stream);
    loop {
        let mut head = [0; 5];
        reader.read_exact(&mut head).await?;
        let length = (word(&head[1..]) as usize)
            .checked_sub(4)
            .ok_or_else(|| invalid("a message shorter than its length"))?;
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        match head[0] {
            b'R' if body != [0; 4] => {
                return Err(invalid("the worker asked for a password").into());
            }
            b'K' if body.len() == 8 => {
                let session = shared.cancels.register(Target {
                    instance: instance.clone(),
                    pid: word(&body),
                    key: word(&body[4..]),
                });
                body[4..].copy_from_slice(&session.of.1.to_be_bytes());
                registered = Some(session);
            }
            _ => {}
        }
        greeting.extend_from_slice(&packet(head[0], &body));
        match head[0] {
            b'Z' => break,
            // PostgreSQL's own refusal, of a database that does not exist
            // say. It closes after it.
            b'E' => {
                say(client, &greeting).await?;
                client.shutdown().await?;
                return Ok(());
            }
            _ => {}
        }
    }
    if !reader.buffer().is_empty() {
        return Err(invalid("the worker spoke before it was asked anything").into());
    }
    say(client, &greeting).await?;
    drop(greeting);
    shared.manager.replied(&instance);
    let mut relay = Relay::new(client, stream, &instance);
    drop(busy);
    let ended = relay.run().await;
    drop(registered);
    Ok(ended?)
}

async fn in_time_or<T>(what: impl Future<Output = Result<T, Refusal>>) -> Result<T, Refusal> {
    let mut outcome = None;
    in_time(async {
        outcome = Some(what.await);
        Ok(())
    })
    .await?;
    outcome.expect("in time")
}

fn startup_packet(user: &str, database: &str, others: &[(String, String)]) -> Vec<u8> {
    let mut body = PROTOCOL_3_0.to_be_bytes().to_vec();
    for (name, value) in [("user", user), ("database", database)]
        .into_iter()
        .chain(others.iter().map(|(n, v)| (n.as_str(), v.as_str())))
    {
        for s in [name, value] {
            body.extend_from_slice(s.as_bytes());
            body.push(0);
        }
    }
    body.push(0);
    [&(body.len() as u32 + 4).to_be_bytes()[..], &body].concat()
}

/// The SCRAM exchange. Returns the database, the user there, and the last
/// message of the exchange, which is still to be sent.
async fn login(
    shared: &Shared,
    client: &mut Client,
    startup: &Startup,
) -> Result<(crate::catalogue::DbId, String, Vec<u8>), Refusal> {
    let found = shared
        .look_up(
            Engine::Postgresql,
            client.server_name(),
            &startup.user,
            startup.option.as_deref(),
        )
        .await;
    let failed = || {
        let mut fatal = Fatal::new(
            "28P01",
            format!(
                "password authentication failed for user \"{}\"",
                startup.user
            ),
        );
        if !found.named {
            // Says nothing about which databases exist.
            fatal.hint = Some(
                "The connection names no database of this server. Use <user>.<database id> as \
                 the user name."
                    .into(),
            );
        }
        fatal
    };
    say(client, &authentication(10, b"SCRAM-SHA-256\0\0")).await?;

    let first = read_sasl(client).await?;
    let malformed = || Fatal::new("08P01", "malformed SCRAM message");
    let end = first.iter().position(|&b| b == 0).ok_or_else(malformed)?;
    if &first[..end] != b"SCRAM-SHA-256" {
        return Err(Fatal::new(
            "08P01",
            "client selected an invalid SASL authentication mechanism",
        )
        .into());
    }
    let message = first
        .get(end + 1..end + 5)
        .and_then(|length| first.get(end + 5..end + 5 + word(length) as usize))
        .ok_or_else(malformed)?;
    let (challenge, mut scram) =
        secantus_auth::begin_scram_pg(message, Some(found.credentials.clone()))
            .map_err(|_| malformed())?;
    auth::settle(&mut scram, found.database.is_some());
    say(client, &authentication(11, &challenge)).await?;

    let proof = read_sasl(client).await?;
    let last = secantus_auth::continue_scram(&mut scram, &proof).map_err(|_| failed())?;
    let database = found.database.clone().ok_or_else(failed)?;
    Ok((database, found.user, authentication(12, &last)))
}

/// Walks a byte stream message by message, holding none of it.
#[derive(Default)]
struct Walker {
    head: [u8; 5],
    have: usize,
    /// Bytes of the current message's body still to come.
    body: usize,
    /// Its first body byte is still to come, and is wanted.
    status_due: bool,
}

impl Walker {
    fn at_boundary(&self) -> bool {
        self.have == 0 && self.body == 0
    }

    /// Call `on` with each message's type, and with the first byte of the
    /// body of a ReadyForQuery.
    fn feed(&mut self, mut bytes: &[u8], mut on: impl FnMut(u8, Option<u8>)) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.body > 0 {
                if self.status_due {
                    self.status_due = false;
                    on(b'Z', Some(bytes[0]));
                }
                let n = self.body.min(bytes.len());
                self.body -= n;
                bytes = &bytes[n..];
                continue;
            }
            let n = (self.head.len() - self.have).min(bytes.len());
            self.head[self.have..self.have + n].copy_from_slice(&bytes[..n]);
            self.have += n;
            bytes = &bytes[n..];
            if self.have == self.head.len() {
                self.have = 0;
                self.body = (word(&self.head[1..]) as usize)
                    .checked_sub(4)
                    .ok_or_else(|| invalid("a message shorter than its length"))?;
                if self.head[0] == b'Z' && self.body > 0 {
                    self.status_due = true;
                } else {
                    on(self.head[0], None);
                }
            }
        }
        Ok(())
    }
}

/// Whether a session has work in progress, from the messages that pass.
#[derive(Default, Debug)]
struct Activity {
    /// Requests the server will each answer with a ReadyForQuery, oldest
    /// first: `Q` for a simple query or a function call, `S` for a Sync.
    owed: VecDeque<u8>,
    /// Extended-protocol messages since the last Sync.
    unsynced: bool,
    /// The last ReadyForQuery was inside a transaction block.
    in_transaction: bool,
}

impl Activity {
    fn sent(&mut self, kind: u8) {
        match kind {
            b'Q' | b'F' => self.owed.push_back(b'Q'),
            b'S' => {
                self.owed.push_back(b'S');
                self.unsynced = false;
            }
            b'P' | b'B' | b'E' | b'D' | b'C' => self.unsynced = true,
            // CopyData, CopyDone and CopyFail belong to a request that is
            // already counted. Terminate asks for nothing, and so does Flush,
            // which libpq also sends after its last Sync.
            _ => {}
        }
    }

    fn received(&mut self, kind: u8, status: Option<u8>) {
        match (kind, status) {
            (b'Z', Some(status)) => {
                self.owed.pop_front();
                self.in_transaction = status != b'I';
            }
            // CopyInResponse and CopyBothResponse to an Execute: the server
            // now ignores a Sync that was sent with it, and the client sends
            // another when it is done copying.
            (b'G' | b'W', _) if self.owed.front() == Some(&b'S') => {
                self.owed.pop_front();
                self.unsynced = true;
            }
            _ => {}
        }
    }

    fn is_idle(&self) -> bool {
        self.owed.is_empty() && !self.unsynced && !self.in_transaction
    }
}

/// One direction's bytes: `from..to` of the buffer are still to be written.
struct Pipe {
    buffer: Box<[u8]>,
    from: usize,
    to: usize,
    unflushed: bool,
}

impl Pipe {
    fn new() -> Pipe {
        Pipe {
            buffer: vec![0; BUFFER].into(),
            from: 0,
            to: 0,
            unflushed: false,
        }
    }

    /// Nothing is left to write or to flush.
    fn is_done(&self) -> bool {
        self.from == self.to && !self.unflushed
    }

    fn discard(&mut self) {
        self.from = self.to;
        self.unflushed = false;
    }

    /// Read into the empty buffer: how many bytes, 0 at the end.
    fn poll_fill(
        &mut self,
        cx: &mut Context<'_>,
        from: Pin<&mut impl AsyncRead>,
    ) -> Poll<io::Result<usize>> {
        let mut buf = ReadBuf::new(&mut self.buffer);
        ready!(from.poll_read(cx, &mut buf))?;
        self.from = 0;
        self.to = buf.filled().len();
        Poll::Ready(Ok(self.to))
    }

    /// Write until nothing is left, then flush.
    fn poll_drain(
        &mut self,
        cx: &mut Context<'_>,
        mut to: Pin<&mut impl AsyncWrite>,
    ) -> Poll<io::Result<()>> {
        while self.from < self.to {
            let n = ready!(to.as_mut().poll_write(cx, &self.buffer[self.from..self.to]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.from += n;
            self.unflushed = true;
        }
        if self.unflushed {
            ready!(to.poll_flush(cx))?;
            self.unflushed = false;
        }
        Poll::Ready(Ok(()))
    }
}

/// A session under way: both directions in one task, so neither waits on the
/// other and nothing is handed between tasks.
struct Relay<'a> {
    client: &'a mut Client,
    worker: UnixStream,
    instance: &'a Arc<Instance>,
    up: Pipe,
    down: Pipe,
    up_walker: Walker,
    down_walker: Walker,
    activity: Activity,
    /// Held while the session has work in progress.
    busy: Option<Busy>,
}

/// How a relay ends.
enum End {
    /// One side closed, or the client asked for something as the database
    /// closed.
    Closed,
    Asleep,
}

impl<'a> Relay<'a> {
    fn new(client: &'a mut Client, worker: UnixStream, instance: &'a Arc<Instance>) -> Self {
        Relay {
            client,
            worker,
            instance,
            up: Pipe::new(),
            down: Pipe::new(),
            up_walker: Walker::default(),
            down_walker: Walker::default(),
            activity: Activity::default(),
            busy: None,
        }
    }

    async fn run(&mut self) -> io::Result<()> {
        let mut phase = self.instance.phase();
        let end = {
            let mut closing = pin!(phase.wait_for(|p| !matches!(p, Phase::Awake)));
            std::future::poll_fn(|cx| {
                if let Poll::Ready(end) = self.poll_relay(cx) {
                    return Poll::Ready(end);
                }
                // Looked at last, so that what the worker said before it
                // closed has gone to the client.
                closing.as_mut().poll(cx).map(|_| Ok(End::Asleep))
            })
            .await?
        };
        let asleep = match &*self.instance.phase().borrow() {
            Phase::Awake => matches!(end, End::Asleep),
            // The worker's closing its connections can be seen before this.
            Phase::Sleeping => true,
            // It may have died with this session's request in progress, and
            // then the connection just breaks, as when a backend dies.
            _ => self.busy.is_none(),
        };
        if asleep && self.down.is_done() && self.down_walker.at_boundary() {
            self.client.write_all(&Fatal::asleep().packet()).await?;
        }
        self.client.shutdown().await
    }

    /// Move what can be moved. Pending only when every step waits on a socket
    /// that will wake this task: a step that finishes makes room for the one
    /// before it, so all are tried again until none does anything.
    fn poll_relay(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<End>> {
        loop {
            let mut moved = false;
            if self.up.is_done() {
                if let Poll::Ready(n) = self.up.poll_fill(cx, Pin::new(&mut *self.client)) {
                    let n = n?;
                    if n == 0 {
                        return Poll::Ready(Ok(End::Closed));
                    }
                    moved = true;
                    let activity = &mut self.activity;
                    self.up_walker
                        .feed(&self.up.buffer[..n], |kind, _| activity.sent(kind))?;
                    if self.busy.is_none() && !self.activity.is_idle() {
                        self.busy = self.instance.begin();
                        if self.busy.is_none() {
                            return Poll::Ready(Ok(End::Asleep));
                        }
                    }
                }
            }
            if !self.up.is_done() {
                if let Poll::Ready(done) = self.up.poll_drain(cx, Pin::new(&mut self.worker)) {
                    if done.is_err() {
                        // A worker that has closed may have said why: drop
                        // what it will not take, and read on.
                        self.up.discard();
                    }
                    moved = true;
                }
            }
            if self.down.is_done() {
                if let Poll::Ready(n) = self.down.poll_fill(cx, Pin::new(&mut self.worker)) {
                    // A reset is an end like another.
                    let n = n.unwrap_or(0);
                    if n == 0 {
                        return Poll::Ready(Ok(End::Closed));
                    }
                    moved = true;
                    let activity = &mut self.activity;
                    self.down_walker
                        .feed(&self.down.buffer[..n], |kind, status| {
                            activity.received(kind, status)
                        })?;
                }
            }
            if !self.down.is_done() {
                if let Poll::Ready(done) = self.down.poll_drain(cx, Pin::new(&mut *self.client)) {
                    done?;
                    moved = true;
                }
            }
            if self.busy.is_some() && self.down.is_done() && self.activity.is_idle() {
                self.busy = None;
            }
            if !moved {
                return Poll::Pending;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup(pairs: &[(&str, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (n, v) in pairs {
            body.extend_from_slice(format!("{n}\0{v}\0").as_bytes());
        }
        body.push(0);
        body
    }

    #[test]
    fn the_database_option_is_taken_out_of_the_options() {
        for (options, found, rest) in [
            ("database=x", Some("x"), ""),
            ("-c database=x", Some("x"), ""),
            ("-cdatabase=x", Some("x"), ""),
            ("--database=x -c geqo=off", Some("x"), "-c geqo=off"),
            ("-c geqo=off -c database=x", Some("x"), "-c geqo=off"),
            ("-c geqo=off", None, "-c geqo=off"),
            ("-c a=b\\ c", None, "-c a=b\\ c"),
        ] {
            assert_eq!(
                take_database_option(options),
                (found.map(String::from), rest.into()),
                "{options}"
            );
        }
        let s = parse_startup(&startup(&[
            ("user", "app"),
            ("options", "database=x"),
            ("application_name", "t"),
            ("_pq_.new", "1"),
        ]))
        .unwrap();
        assert_eq!(s.option.as_deref(), Some("x"));
        assert_eq!(s.others, [("application_name".into(), "t".into())]);
        assert_eq!(s.unknown, ["_pq_.new"]);
        assert_eq!(parse_startup(&startup(&[])).unwrap_err().code, "28000");
        assert_eq!(parse_startup(b"user\0app\0").unwrap_err().code, "08P01");
    }

    #[test]
    fn a_stream_is_walked_however_it_is_cut() {
        let stream = [
            packet(b'T', b"abc"),
            packet(b'1', b""),
            packet(b'Z', b"T"),
            packet(b'D', &[b'Z'; 40]),
            packet(b'Z', b"I"),
        ]
        .concat();
        let want = [
            (b'T', None),
            (b'1', None),
            (b'Z', Some(b'T')),
            (b'D', None),
            (b'Z', Some(b'I')),
        ];
        for cut in 1..stream.len() {
            let mut walker = Walker::default();
            let mut seen = Vec::new();
            for piece in stream.chunks(cut) {
                walker.feed(piece, |k, s| seen.push((k, s))).unwrap();
            }
            assert_eq!(seen, want, "in pieces of {cut}");
            assert!(walker.at_boundary());
        }
    }

    /// Lower case is the client's side, `Z`s and `G`s the server's.
    fn idle_after(steps: &[(&str, &[u8])]) -> bool {
        let mut activity = Activity::default();
        for (side, kinds) in steps {
            for kind in *kinds {
                match *side {
                    "client" => activity.sent(*kind),
                    "ready" => activity.received(b'Z', Some(*kind)),
                    _ => activity.received(*kind, None),
                }
            }
        }
        activity.is_idle()
    }

    #[test]
    fn a_session_is_idle_only_when_everything_is_answered() {
        assert!(idle_after(&[]));
        assert!(!idle_after(&[("client", b"Q")]));
        assert!(idle_after(&[("client", b"Q"), ("ready", b"I")]));
        assert!(!idle_after(&[("client", b"Q"), ("ready", b"T")]));
        assert!(!idle_after(&[("client", b"Q"), ("ready", b"E")]));
        assert!(!idle_after(&[("client", b"QQ"), ("ready", b"I")]));
        assert!(!idle_after(&[("client", b"PBEH")]));
        assert!(idle_after(&[("client", b"PBESH"), ("ready", b"I")]));
        assert!(!idle_after(&[("client", b"PBESPBE"), ("ready", b"I")]));
        assert!(idle_after(&[("client", b"PBESPBES"), ("ready", b"II")]));
        // COPY FROM STDIN, simple and extended.
        assert!(idle_after(&[
            ("client", b"Q"),
            ("server", b"G"),
            ("client", b"ddc"),
            ("ready", b"I")
        ]));
        assert!(!idle_after(&[("client", b"PBES"), ("server", b"G")]));
        assert!(idle_after(&[
            ("client", b"PBES"),
            ("server", b"G"),
            ("client", b"ddcS"),
            ("ready", b"I")
        ]));
        assert!(idle_after(&[("client", b"X")]));
    }
}
