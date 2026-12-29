//! The MongoDB wire. The gateway answers what a driver's monitoring and its
//! handshake ask and authenticates the connection; every other message goes
//! to the database's worker as it came, and its reply comes back as it was
//! sent.
//!
//! It keeps track of where each message ends, so between two of them it can
//! let go of a database that sleeps and keep the client: the client's next
//! request wakes the database and goes to a new worker. Nothing a driver
//! holds is tied to the connection: cursors, transactions and sessions are
//! named in each request, and a database with an open cursor or transaction
//! does not sleep.
//!
//! One task serves a connection, both directions of it.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bson::{doc, spec::BinarySubtype, Binary, Bson, Document};
use secantus_auth::ScramState;
use secantus_commands::{bsondoc, handshake, CommandContext, CommandError, ConnectionAuth};
use secantus_wire as wire;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::watch;

use crate::auth;
use crate::catalogue::{DbId, Engine};
use crate::gateway::Shared;
use crate::manager::{Instance, Phase, Seat, WakeError};
use crate::net::{read_some, Client, TLS_HANDSHAKE};

/// The set name the server advertises, which its change streams need.
const SET_NAME: &str = "secantus";
const MECHANISM: &str = "SCRAM-SHA-256";
/// The longest message taken from a client that has not logged in. A `hello`
/// with the most `client` metadata a driver may send is well under it.
const MAX_BEFORE_LOGIN: usize = 48 * 1024;
/// How much is read at a time of a message known to be long.
const CHUNK: usize = 64 * 1024;
/// How much is read at first, which holds most messages whole.
const FIRST: usize = 8 * 1024;
/// The most an idle connection's buffers keep.
const KEPT: usize = 2 * FIRST;
/// The buffer a connection keeps while its database sleeps.
const SMALL: usize = 512;
/// Everything of an `OP_MSG` before its first section's document.
const MSG_PREFIX: usize = wire::HEADER_SIZE + 4 + 1;
/// `OP_REPLY`'s "the server can hold a `getMore`", which mongod always sets.
const AWAIT_CAPABLE: u32 = 1 << 3;

/// What an owner may not do, because it is the service's to do: stop the
/// server, or keep users, whom the gateway would not know.
const REFUSED: &[&str] = &[
    "shutdown",
    "replSetStepDown",
    "createUser",
    "updateUser",
    "dropUser",
    "dropAllUsersFromDatabase",
    "grantRolesToUser",
    "revokeRolesFromUser",
];

/// Commands answered here whether or not the database is awake.
fn is_local(name: &str) -> bool {
    matches!(
        name,
        "hello"
            | "isMaster"
            | "ismaster"
            | "ping"
            | "buildInfo"
            | "buildinfo"
            | "saslStart"
            | "saslContinue"
            | "authenticate"
            | "logout"
            | "connectionStatus"
    ) || REFUSED.contains(&name)
}

fn is_hello(name: &str) -> bool {
    matches!(name, "hello" | "isMaster" | "ismaster")
}

/// A login that has been proved.
struct Login {
    database: DbId,
    user: String,
    /// The database the driver authenticated against, `admin` by default.
    source: String,
    /// Taken once it is proved.
    seat: Option<Seat>,
}

/// A login under way.
struct Conversation {
    scram: ScramState,
    login: Option<Login>,
    skip_empty_exchange: bool,
    /// The proof held, and the client still owes the empty last message.
    proved: bool,
}

/// The connection to the worker.
struct Link {
    stream: UnixStream,
    instance: Arc<Instance>,
    phase: watch::Receiver<Phase>,
    /// Its first reply after a wake has not been seen.
    fresh: bool,
}

/// What the first bytes of a message say it is.
#[derive(Debug, PartialEq, Eq)]
enum Head<'a> {
    /// This many bytes are needed to tell.
    Need(usize),
    /// `name` is `None` where the whole message must be read to know it.
    Message {
        total: usize,
        op_code: i32,
        flags: u32,
        name: Option<&'a str>,
    },
}

fn invalid(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.into())
}

/// Read a message's head without waiting for the rest of it.
fn head(buf: &[u8]) -> io::Result<Head<'_>> {
    if buf.len() < wire::HEADER_SIZE {
        return Ok(Head::Need(wire::HEADER_SIZE));
    }
    let header = wire::Header::unpack(buf).map_err(|e| invalid(format!("{e:?}")))?;
    let body = header.body_len().map_err(|e| invalid(format!("{e:?}")))?;
    let total = wire::HEADER_SIZE + body;
    let whole = |flags| Head::Message {
        total,
        op_code: header.op_code,
        flags,
        name: None,
    };
    if header.op_code != wire::OP_MSG {
        return Ok(whole(0));
    }
    // The flags, the kind of the first section, its document's length, the
    // type of that document's first field: then its name.
    let name_at = MSG_PREFIX + 4 + 1;
    if total <= name_at {
        return Err(invalid("an OP_MSG with no command in it"));
    }
    if buf.len() <= name_at {
        return Ok(Head::Need(name_at + 1));
    }
    let flags = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
    if buf[MSG_PREFIX - 1] != 0 {
        // A document sequence first, which is legal and which no driver does.
        return Ok(whole(flags));
    }
    let seen = &buf[name_at..buf.len().min(total)];
    match seen.iter().position(|&b| b == 0) {
        Some(end) => Ok(Head::Message {
            total,
            op_code: header.op_code,
            flags,
            name: std::str::from_utf8(&seen[..end]).ok(),
        }),
        None if buf.len() >= total => Ok(whole(flags)),
        None => Ok(Head::Need(buf.len() + 1)),
    }
}

struct Connection {
    shared: Arc<Shared>,
    client: Client,
    /// Bytes from the client that no message has consumed yet.
    buf: Vec<u8>,
    /// Bytes from the worker, reused from reply to reply.
    replies: Vec<u8>,
    id: i64,
    next_id: i32,
    /// The address `hello` gives as this server's: the one the client used,
    /// or a driver following it would go somewhere else.
    address: (String, u16),
    handshake: Arc<Mutex<ConnectionAuth>>,
    conversation: Option<Conversation>,
    /// Whether any login was begun, which decides one error's wording.
    conversed: bool,
    login: Option<Login>,
    link: Option<Link>,
}

pub async fn serve(shared: Arc<Shared>, id: i64, tcp: TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let local = tcp.local_addr()?;
    let Some(client) = open(&shared, tcp).await? else {
        return Ok(());
    };
    let host = client
        .server_name()
        .map(str::to_owned)
        .or_else(|| shared.config.public_host.clone())
        .unwrap_or_else(|| match local.ip().to_canonical() {
            std::net::IpAddr::V4(ip) => ip.to_string(),
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        });
    let mut connection = Connection {
        client,
        buf: Vec::new(),
        replies: Vec::new(),
        id,
        next_id: 0,
        address: (host, local.port()),
        handshake: Arc::default(),
        conversation: None,
        conversed: false,
        login: None,
        link: None,
        shared,
    };
    let served = connection.run().await;
    // A TLS client is told that this is the end, and no accident, if it is
    // still there to be told.
    let _ = connection.client.shutdown().await;
    served
}

/// Tell a TLS client from a plain one by its first bytes, and accept it.
async fn open(shared: &Shared, tcp: TcpStream) -> io::Result<Option<Client>> {
    // A TLS record is a type, 22, and a version, 3.x. As a message's length
    // those three bytes say 66,326 or more, and the first message is a
    // `hello`.
    let mut first = [0; 3];
    loop {
        match tcp.peek(&mut first).await? {
            0 => return Ok(None),
            3 => break,
            // `peek` returns at once with what there is.
            _ => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
    let is_tls = first[0] == TLS_HANDSHAKE && first[1] == 3;
    match (&shared.tls, is_tls) {
        (Some(tls), true) => crate::gateway::in_time(tls.accept(tcp)).await.map(Some),
        (None, true) => Err(invalid("a TLS client, and TLS is not configured")),
        (Some(_), false) if shared.config.tls_require => {
            Err(invalid("a client without TLS, which is required"))
        }
        (_, false) => Ok(Some(Client::Plain(tcp))),
    }
}

impl Connection {
    async fn run(&mut self) -> io::Result<()> {
        while self.wait_for_message().await? {
            let (total, op_code, flags, name) = loop {
                let need = match head(&self.buf)? {
                    Head::Need(need) => need,
                    Head::Message {
                        total,
                        op_code,
                        flags,
                        name,
                    } => {
                        // `None` from here on: the gateway answers it.
                        let relayed = name.is_some_and(|n| {
                            self.login.is_some()
                                && !is_local(n)
                                && (n != "endSessions" || self.link.is_some())
                        });
                        break (total, op_code, flags, relayed);
                    }
                };
                self.fill(need).await?;
            };
            if name {
                if !self.relay(total, flags).await? {
                    return Ok(());
                }
                continue;
            }
            if self.login.is_none() && total > MAX_BEFORE_LOGIN {
                return Err(invalid(format!(
                    "a message of {total} bytes before a login"
                )));
            }
            self.fill(total).await?;
            let message: Vec<u8> = self.buf.drain(..total).collect();
            if !self.answer(op_code, &message).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Wait for a message's first byte. False: the client is gone.
    async fn wait_for_message(&mut self) -> io::Result<bool> {
        if !self.buf.is_empty() {
            return Ok(true);
        }
        if let Some(link) = &mut self.link {
            if self.buf.capacity() > KEPT {
                self.buf = Vec::new();
            }
            if self.replies.capacity() > KEPT {
                self.replies = Vec::new();
            }
            tokio::select! {
                biased;
                n = read_some(&mut self.client, &mut self.buf, FIRST) => return Ok(n? > 0),
                // The database is going to sleep, or its worker died. Neither
                // is this client's business until it asks for something.
                _ = link.phase.wait_for(|p| !matches!(p, Phase::Awake)) => {}
            }
            self.link = None;
        }
        // Its database may sleep for days: hold next to nothing.
        self.buf = Vec::new();
        self.replies = Vec::new();
        Ok(read_some(&mut self.client, &mut self.buf, SMALL).await? > 0)
    }

    /// Read until `need` bytes are buffered.
    async fn fill(&mut self, need: usize) -> io::Result<()> {
        while self.buf.len() < need {
            let most = (need - self.buf.len()).max(SMALL);
            if read_some(&mut self.client, &mut self.buf, most).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(())
    }

    /// Pass the message at the front of the buffer to the database, and its
    /// reply back. False: the connection is over.
    async fn relay(&mut self, total: usize, flags: u32) -> io::Result<bool> {
        // An unacknowledged write has no reply.
        let replied = flags & wire::OP_MSG_FLAG_MORE_TO_COME == 0;
        let busy = match self.link.as_ref().and_then(|l| l.instance.begin()) {
            Some(busy) => busy,
            None => {
                self.link = None;
                let login = self.login.as_ref().expect("only a login is relayed for");
                match self
                    .shared
                    .manager
                    .attach(&login.database, Engine::Mongodb)
                    .await
                {
                    Ok(attached) => {
                        self.link = Some(Link {
                            stream: attached.stream,
                            phase: attached.instance.phase(),
                            instance: attached.instance,
                            fresh: true,
                        });
                        attached.busy
                    }
                    Err(error) => return self.not_woken(total, replied, error).await,
                }
            }
        };
        self.forward(total).await?;
        let alive = if replied { self.reply().await? } else { true };
        drop(busy);
        Ok(alive)
    }

    /// Answer for a database that could not be woken.
    async fn not_woken(
        &mut self,
        total: usize,
        replied: bool,
        error: WakeError,
    ) -> io::Result<bool> {
        let request_id = i32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
        let mut left = total;
        loop {
            let have = self.buf.len().min(left);
            self.buf.drain(..have);
            left -= have;
            if left == 0 {
                break;
            }
            self.fill(1).await?;
        }
        let error = match error {
            WakeError::NoRoom => {
                CommandError::new(365, "TemporarilyUnavailable", WakeError::NoRoom.to_string())
            }
            WakeError::ShuttingDown => CommandError::new(
                91,
                "ShutdownInProgress",
                WakeError::ShuttingDown.to_string(),
            ),
            // The login is worth nothing now, so this ends the connection.
            WakeError::NoSuchDatabase => {
                if replied {
                    let gone = CommandError::new(
                        13,
                        "Unauthorized",
                        WakeError::NoSuchDatabase.to_string(),
                    );
                    self.send(request_id, &gone.into_reply(), 0).await?;
                }
                return Ok(false);
            }
            // The reason is the operator's to read, in the log and the API.
            WakeError::Failed(_) => CommandError::new(
                1,
                "InternalError",
                "the database could not be opened; the reason is in the server's log",
            ),
        };
        if replied {
            self.send(request_id, &error.into_reply(), 0).await?;
        }
        Ok(true)
    }

    async fn forward(&mut self, total: usize) -> io::Result<()> {
        let link = self.link.as_mut().expect("attached");
        let mut left = total;
        loop {
            let have = self.buf.len().min(left);
            link.stream.write_all(&self.buf[..have]).await?;
            left -= have;
            // Almost always all of it, which moves nothing.
            self.buf.drain(..have);
            if left == 0 {
                return Ok(());
            }
            if read_some(&mut self.client, &mut self.buf, CHUNK).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }

    /// Pass one reply back, or a stream of them. False: the client left.
    async fn reply(&mut self) -> io::Result<bool> {
        let link = self.link.as_mut().expect("attached");
        self.replies.clear();
        // Bytes of `replies` already sent, bytes still to come of the frame
        // being sent, and whether that frame is the last.
        let (mut left, mut last) = (0, false);
        let mut most = FIRST;
        loop {
            // Watching the client too: one that leaves ends its operation,
            // which the worker sees by its own connection closing.
            let room = self.buf.len() < CHUNK;
            tokio::select! {
                biased;
                n = read_some(&mut link.stream, &mut self.replies, most) => {
                    if n? == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "the database's worker closed the connection with a request in flight",
                        ));
                    }
                }
                n = read_some(&mut self.client, &mut self.buf, SMALL), if room => {
                    if n? == 0 {
                        return Ok(false);
                    }
                    continue;
                }
            }
            if link.fresh {
                link.fresh = false;
                self.shared.manager.replied(&link.instance);
            }
            let mut sent = 0;
            while !(last && left == 0) {
                if left == 0 {
                    let frame = &self.replies[sent..];
                    if frame.len() < MSG_PREFIX {
                        break;
                    }
                    let header =
                        wire::Header::unpack(frame).map_err(|e| invalid(format!("{e:?}")))?;
                    header
                        .body_len()
                        .map_err(|e| invalid(format!("a reply: {e:?}")))?;
                    left = header.message_length as usize;
                    let flags = u32::from_le_bytes([frame[16], frame[17], frame[18], frame[19]]);
                    last = header.op_code != wire::OP_MSG
                        || flags & wire::OP_MSG_FLAG_MORE_TO_COME == 0;
                }
                let have = (self.replies.len() - sent).min(left);
                if have == 0 {
                    break;
                }
                sent += have;
                left -= have;
            }
            self.client.write_all(&self.replies[..sent]).await?;
            self.client.flush().await?;
            if last && left == 0 {
                if sent != self.replies.len() {
                    return Err(invalid("a reply nobody asked for"));
                }
                return Ok(true);
            }
            self.replies.drain(..sent);
            most = CHUNK;
        }
    }

    fn reply_id(&mut self) -> i32 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    async fn send(&mut self, to: i32, reply: &Document, flags: u32) -> io::Result<()> {
        let body = bsondoc::to_vec(reply).map_err(|e| invalid(e.to_string()))?;
        let frame = wire::build_op_msg_reply(to, self.reply_id(), &body, flags);
        self.client.write_all(&frame).await?;
        self.client.flush().await
    }

    async fn send_op_reply(&mut self, to: i32, reply: &Document, flags: u32) -> io::Result<()> {
        let body = bsondoc::to_vec(reply).map_err(|e| invalid(e.to_string()))?;
        let frame = wire::build_op_reply(to, self.reply_id(), &[&body], 0, 0, flags);
        self.client.write_all(&frame).await?;
        self.client.flush().await
    }

    /// Answer a whole message here. False: the connection is over.
    async fn answer(&mut self, op_code: i32, message: &[u8]) -> io::Result<bool> {
        let request_id = i32::from_le_bytes([message[4], message[5], message[6], message[7]]);
        let op = match wire::parse_body(op_code, &message[wire::HEADER_SIZE..]) {
            Ok(op) => op,
            Err(e) if e.is_recoverable() => {
                let reply = CommandError::new(2, "BadValue", format!("invalid BSON: {e:?}"));
                self.send(request_id, &reply.into_reply(), 0).await?;
                return Ok(true);
            }
            Err(e) => return Err(invalid(format!("{e:?}"))),
        };
        let decode = |body: &[u8]| bsondoc::from_bytes(body);
        match op {
            wire::Op::Msg(msg) => {
                let replied = msg.flags & wire::OP_MSG_FLAG_MORE_TO_COME == 0;
                let request = match decode(msg.body) {
                    Ok(request) => request,
                    Err(e) => {
                        let reply = CommandError::new(2, "BadValue", format!("invalid BSON: {e}"));
                        if replied {
                            self.send(request_id, &reply.into_reply(), 0).await?;
                        }
                        return Ok(true);
                    }
                };
                let name = request.keys().next().cloned().unwrap_or_default();
                if self.login.is_some() && !is_local(&name) && name != "endSessions" {
                    // Its name could not be read from its first bytes, so it
                    // was read whole. Put it back and pass it on.
                    let rest = std::mem::replace(&mut self.buf, message.to_vec());
                    self.buf.extend_from_slice(&rest);
                    return self.relay(message.len(), msg.flags).await;
                }
                let reply = self.command(&name, &request).await;
                if is_hello(&name) && reply.get_f64("ok") == Ok(1.0) {
                    return self
                        .answer_hello(request_id, msg.flags, &request, reply)
                        .await;
                }
                if replied {
                    self.send(request_id, &reply, 0).await?;
                }
                Ok(true)
            }
            wire::Op::Query(query) => {
                let request = decode(query.query).map_err(|e| invalid(e.to_string()))?;
                let name = request.keys().next().cloned().unwrap_or_default();
                let reply = if is_hello(&name) {
                    self.command(&name, &request).await
                } else {
                    // mongod 8.2.11's words (measured 2026-12-28).
                    CommandError::new(
                        352,
                        "UnsupportedOpQueryCommand",
                        format!(
                            "Unsupported OP_QUERY command: {name}. The client driver may require \
                             an upgrade. For more details see \
                             https://dochub.mongodb.org/core/legacy-opcode-removal"
                        ),
                    )
                    .into_reply()
                };
                self.send_op_reply(request_id, &reply, AWAIT_CAPABLE)
                    .await?;
                Ok(true)
            }
            wire::Op::LegacyGetMore => {
                let refusal = doc! {
                    "$err": wire::OP_GET_MORE_REMOVED_ERRMSG,
                    "code": wire::OP_GET_MORE_REMOVED_CODE,
                    "ok": 0.0,
                };
                self.send_op_reply(request_id, &refusal, wire::OP_REPLY_FLAG_QUERY_FAILURE)
                    .await?;
                Ok(true)
            }
            wire::Op::Ignored(wire::OP_COMPRESSED) => Err(invalid(
                "a compressed message, and this server's hello offers no compression",
            )),
            wire::Op::Ignored(_) => Ok(true),
        }
    }

    /// The reply to a command that is answered here.
    async fn command(&mut self, name: &str, request: &Document) -> Document {
        let db = request.get_str("$db").unwrap_or("admin");
        let reply = match name {
            "hello" | "isMaster" | "ismaster" => self.hello(request).await,
            "saslStart" => self.sasl_start(request, db).await,
            "saslContinue" => self.sasl_continue(request),
            _ => match &self.login {
                None => {
                    let mut reply = secantus_commands::dispatch(request, &mut self.context(db));
                    // Cluster times are the database's to give out: a driver
                    // sends back the latest it has seen.
                    reply.remove("$clusterTime");
                    reply.remove("operationTime");
                    return reply;
                }
                Some(login) => match name {
                    "ping" | "endSessions" => Ok(doc! {"ok": 1.0}),
                    "buildInfo" | "buildinfo" => {
                        let mut info = handshake::build_info_document();
                        info.insert("ok", 1.0);
                        Ok(info)
                    }
                    "connectionStatus" => Ok(doc! {
                        "authInfo": {
                            "authenticatedUsers": [{"user": &login.user, "db": &login.source}],
                            "authenticatedUserRoles": [{"role": "root", "db": "admin"}],
                        },
                        "ok": 1.0,
                    }),
                    "logout" => {
                        self.login = None;
                        self.link = None;
                        Ok(doc! {"ok": 1.0})
                    }
                    "authenticate" => Err(authentication_failed()),
                    _ => Err(CommandError::new(
                        13,
                        "Unauthorized",
                        format!("not authorized on {db} to execute command {name}"),
                    )),
                },
            },
        };
        reply.unwrap_or_else(CommandError::into_reply)
    }

    /// The state the server's own handshake code answers from.
    fn context(&self, db: &str) -> CommandContext {
        let mut ctx = CommandContext::new(self.id);
        ctx.db_name = db.to_owned();
        ctx.server_address = Some(self.address.clone());
        ctx.replica_set_name = Some(SET_NAME.into());
        ctx.require_auth = true;
        ctx.cluster_time = bson::Timestamp {
            time: (crate::config::now_ms() / 1000) as u32,
            increment: 1,
        };
        ctx.conn_auth = Some(self.handshake.clone());
        ctx
    }

    async fn hello(&mut self, request: &Document) -> Result<Document, CommandError> {
        let mut asked = request.clone();
        // Not offered: a compressed request would have to be decompressed
        // here to see where it goes. mongod answers as much when started with
        // `--networkMessageCompressors disabled`.
        if let Some(Bson::Array(_)) = asked.get("compression") {
            asked.remove("compression");
        }
        let mut reply = handshake::hello(&asked, &mut self.context("admin"))?;
        // `client` is checked and not used, so it is not kept.
        self.handshake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client_metadata = None;
        let ok = reply.remove("ok").unwrap_or(Bson::Double(1.0));
        if let Some(Bson::String(_)) = request.get("saslSupportedMechs") {
            // mongod omits the field for a user it does not have. That would
            // say which databases exist, so every name gets this answer.
            reply.insert("saslSupportedMechs", vec![MECHANISM]);
        }
        if let Ok(start) = request.get_document("speculativeAuthenticate") {
            // Refused or malformed, it is left out and the driver starts
            // again with `saslStart`, as with mongod.
            if start.contains_key("saslStart") {
                let db = start.get_str("db").unwrap_or("admin").to_owned();
                if let Ok(mut begun) = self.sasl_start(start, &db).await {
                    begun.remove("ok");
                    reply.insert("speculativeAuthenticate", begun);
                }
            }
        }
        reply.insert("ok", ok);
        Ok(reply)
    }

    /// Send a `hello`'s reply, when it is due: at once, or as the driver's
    /// streaming monitor asks, held for `maxAwaitTimeMS` and repeated. The
    /// topology is this one process and never changes, so nothing cuts a wait
    /// short but the gateway's shutdown.
    async fn answer_hello(
        &mut self,
        request_id: i32,
        flags: u32,
        request: &Document,
        mut reply: Document,
    ) -> io::Result<bool> {
        let wait = handshake::max_await_time_ms(request)
            .filter(|_| request.contains_key("topologyVersion"))
            .map(|ms| Duration::from_millis(ms.clamp(0, 600_000) as u64));
        let Some(wait) = wait else {
            self.send(request_id, &reply, 0).await?;
            return Ok(true);
        };
        let streamed = flags & wire::OP_MSG_FLAG_EXHAUST_ALLOWED != 0;
        // A client that last saw another process is out of date and gets the
        // first answer at once.
        let mut hold = handshake::awaitable_topology_is_current(request, 0);
        loop {
            if hold {
                match self.hold(wait).await? {
                    Held::Elapsed => {}
                    Held::ClientLeft => return Ok(false),
                    // mongod answers a held `hello` before it reads on. A
                    // streamed one is only ever ended by closing.
                    Held::ClientSpoke if streamed => return Ok(false),
                    Held::ClientSpoke => {}
                    Held::Stopping => {
                        self.send(request_id, &reply, 0).await?;
                        return Ok(false);
                    }
                }
                if let Ok(fresh) = self.hello(&doc! {"hello": 1}).await {
                    for key in ["lastWrite", "localTime"] {
                        if let (Some(old), Some(new)) = (reply.get_mut(key), fresh.get(key)) {
                            *old = new.clone();
                        }
                    }
                }
            }
            if !streamed {
                self.send(request_id, &reply, 0).await?;
                return Ok(true);
            }
            self.send(request_id, &reply, wire::OP_MSG_FLAG_MORE_TO_COME)
                .await?;
            hold = true;
        }
    }

    async fn hold(&mut self, wait: Duration) -> io::Result<Held> {
        let mut stop = self.shared.stopping.clone();
        tokio::select! {
            () = tokio::time::sleep(wait) => Ok(Held::Elapsed),
            n = read_some(&mut self.client, &mut self.buf, SMALL) => {
                Ok(if n? == 0 { Held::ClientLeft } else { Held::ClientSpoke })
            }
            _ = stop.wait_for(|stop| *stop) => Ok(Held::Stopping),
        }
    }

    /// Begin a login: `saslStart`, or `hello`'s `speculativeAuthenticate`.
    /// The answers are mongod 8.2.11's (measured 2026-12-28), but that a user
    /// who does not exist fails at the second step, with everybody else.
    async fn sasl_start(
        &mut self,
        request: &Document,
        source: &str,
    ) -> Result<Document, CommandError> {
        self.conversation = None;
        self.conversed = true;
        let missing = |field: &str| {
            CommandError::new(
                40414,
                "IDLFailedToParse",
                format!("BSON field 'saslStart.{field}' is missing but a required field"),
            )
        };
        let mechanism = request
            .get_str("mechanism")
            .map_err(|_| missing("mechanism"))?;
        let sent = Payload::of(request.get("payload")).ok_or_else(|| missing("payload"))?;
        if mechanism != MECHANISM {
            return Err(CommandError::new(
                334,
                "MechanismUnavailable",
                format!("Received authentication for mechanism {mechanism} which is not enabled"),
            ));
        }
        let name = secantus_auth::peek_username(&sent.bytes).ok_or_else(authentication_failed)?;
        let found = self
            .shared
            .look_up(Engine::Mongodb, self.client.server_name(), &name, None)
            .await;
        let (first, mut scram) =
            secantus_auth::begin_scram(1, source, &sent.bytes, Some(found.credentials))
                .map_err(|_| authentication_failed())?;
        auth::settle(&mut scram, found.database.is_some());
        self.conversation = Some(Conversation {
            scram,
            login: found.database.map(|database| Login {
                database,
                user: name,
                source: source.to_owned(),
                seat: None,
            }),
            skip_empty_exchange: request
                .get_document("options")
                .is_ok_and(|o| o.get_bool("skipEmptyExchange") == Ok(true)),
            proved: false,
        });
        Ok(doc! {
            "conversationId": 1,
            "done": false,
            "payload": sent.reply(first),
            "ok": 1.0,
        })
    }

    fn sasl_continue(&mut self, request: &Document) -> Result<Document, CommandError> {
        let protocol = |m: &str| CommandError::new(17, "ProtocolError", m);
        let Some(mut conversation) = self.conversation.take() else {
            return Err(protocol(if self.conversed {
                "No SASL session state found"
            } else {
                "saslContinue must follow saslStart"
            }));
        };
        let id = request.get("conversationId").and_then(|id| match id {
            Bson::Int32(n) => Some(i64::from(*n)),
            Bson::Int64(n) => Some(*n),
            Bson::Double(n) => Some(*n as i64),
            _ => None,
        });
        if id != Some(1) {
            return Err(protocol("sasl: Mismatched conversation id"));
        }
        let sent = Payload::of(request.get("payload")).ok_or_else(authentication_failed)?;
        let (answer, done) = if conversation.proved {
            (Vec::new(), true)
        } else {
            let last = secantus_auth::continue_scram(&mut conversation.scram, &sent.bytes)
                .map_err(|_| authentication_failed())?;
            conversation.proved = true;
            (last, conversation.skip_empty_exchange)
        };
        if done {
            let mut login = conversation.login.ok_or_else(authentication_failed)?;
            login.seat = match self.login.take() {
                Some(before) if before.database == login.database => before.seat,
                before => {
                    drop(before);
                    self.link = None;
                    let seat = self.shared.manager.seat(&login.database);
                    Some(seat.ok_or_else(|| {
                        CommandError::new(
                            462,
                            "IngressRequestRateLimitExceeded",
                            format!(
                                "this database has as many connections as it may, {}",
                                self.shared.config.max_connections
                            ),
                        )
                    })?)
                }
            };
            self.login = Some(login);
        } else {
            self.conversation = Some(conversation);
        }
        Ok(doc! {
            "conversationId": 1,
            "done": done,
            "payload": sent.reply(answer),
            "ok": 1.0,
        })
    }
}

enum Held {
    Elapsed,
    ClientSpoke,
    ClientLeft,
    Stopping,
}

fn authentication_failed() -> CommandError {
    CommandError::new(18, "AuthenticationFailed", "Authentication failed.")
}

/// A SASL payload: binary, or the base64 string mongod also takes, and then
/// also answers with.
struct Payload {
    bytes: Vec<u8>,
    text: bool,
}

impl Payload {
    fn of(value: Option<&Bson>) -> Option<Payload> {
        use base64::Engine as _;
        match value? {
            Bson::Binary(b) => Some(Payload {
                bytes: b.bytes.clone(),
                text: false,
            }),
            Bson::String(s) => Some(Payload {
                bytes: base64::engine::general_purpose::STANDARD.decode(s).ok()?,
                text: true,
            }),
            _ => None,
        }
    }

    fn reply(&self, bytes: Vec<u8>) -> Bson {
        use base64::Engine as _;
        if self.text {
            Bson::String(base64::engine::general_purpose::STANDARD.encode(bytes))
        } else {
            Bson::Binary(Binary {
                subtype: BinarySubtype::Generic,
                bytes,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(doc: &Document, flags: u32) -> Vec<u8> {
        wire::build_op_msg_reply(0, 7, &bsondoc::to_vec(doc).unwrap(), flags)
    }

    #[test]
    fn a_message_is_named_from_its_first_bytes() {
        let whole = message(&doc! {"insert": "c", "documents": ["x".repeat(500)]}, 2);
        let mut have = 0;
        loop {
            match head(&whole[..have]).unwrap() {
                Head::Need(need) => {
                    assert!(need > have && need <= whole.len());
                    have = need;
                }
                got => {
                    assert_eq!(
                        got,
                        Head::Message {
                            total: whole.len(),
                            op_code: wire::OP_MSG,
                            flags: 2,
                            name: Some("insert"),
                        }
                    );
                    break;
                }
            }
        }
        assert!(have < 64, "{have} bytes to name it");
    }

    #[test]
    fn a_length_no_message_has_is_refused() {
        let mut m = message(&doc! {"ping": 1}, 0);
        for length in [0_i32, 15, -1, wire::MAX_MESSAGE_SIZE + 1, 25] {
            m[..4].copy_from_slice(&length.to_le_bytes());
            assert!(head(&m).is_err(), "{length}");
        }
        // One whose name runs past its own end is read whole, and refused by
        // the parser.
        m[..4].copy_from_slice(&28_i32.to_le_bytes());
        assert!(matches!(
            head(&m).unwrap(),
            Head::Message {
                name: None,
                total: 28,
                ..
            }
        ));
    }
}
